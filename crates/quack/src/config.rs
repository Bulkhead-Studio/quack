// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! The configuration file (TOML, versioned). Unknown keys are errors, so typos are caught.
//! Relative paths are resolved against the directory of the file; empty paths mean "find it"
//! (see [`Config::resolve`]).

use std::path::{Path, PathBuf};
use std::time::Duration;

use quack_agent::state::FocusMode;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

/// The format version written by this program.
pub const VERSION: u32 = 1;

/// Where the device install keeps its data (characters, locales).
pub const SHARE_DIR: &str = "/usr/share/quack";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub version: u32,
    pub satellite: Satellite,
    pub character: CharacterCfg,
    pub wake_word: WakeWordCfg,
    pub audio: AudioCfg,
    pub ui: UiCfg,
    pub screen: ScreenCfg,
    pub timers: TimersCfg,
    /// Declarative multi-provider smart-home configuration (`[[home.providers]]`: `homekit`,
    /// `keel`, `home_assistant`). When empty, legacy `[home_assistant]` is synthesized automatically.
    #[serde(default)]
    pub home: quack_agent::HomeConfig,
    pub home_assistant: HomeAssistantCfg,
    pub weather: WeatherCfg,
    /// "Casa": Home Assistant's frontend through the web helper (crates/quack/src/ui/webview).
    pub web: crate::ui::webview::WebCfg,
    // Accepted from existing installations; the retired services have no runtime options.
    #[serde(rename = "reflexes", skip_serializing)]
    _legacy_reflexes: Option<IgnoredAny>,
    #[serde(rename = "brain", skip_serializing)]
    _legacy_brain: Option<IgnoredAny>,
    /// The retired shopping-list card (`[lists] shopping`).
    #[serde(rename = "lists", skip_serializing)]
    _legacy_lists: Option<IgnoredAny>,
    /// The retired cloud-cost estimate (`[usage]` prices).
    #[serde(rename = "usage", skip_serializing)]
    _legacy_usage: Option<IgnoredAny>,
    /// The retired GitHub self-updater (`[update] repo`, `prerelease`): it followed the upstream
    /// fork's releases as root. Upgrades come only from a release bundle (packaging/install.sh).
    #[serde(rename = "update", skip_serializing)]
    _legacy_update: Option<IgnoredAny>,
    /// AirPlay receiver (crates/quack/src/airplay.rs).
    pub airplay: crate::airplay::AirplayCfg,
    pub paths: Paths,
    pub log: LogCfg,
    /// Project Quack pure-Rust direct-voice agent, unified Tool Registry, and inbound MCP server.
    #[serde(default)]
    pub quack: QuackCfg,
}

/// Runtime language and locale settings (`[quack.locale]`).
///
/// OSS default is English-only; households configure additional spoken languages
/// (e.g. `spoken_languages = ["en", "he", "ru"]`) in `home-companion.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LocaleConfig {
    pub ui_language: String,
    pub spoken_languages: Vec<String>,
    pub follow_spoken_language: bool,
}

impl Default for LocaleConfig {
    fn default() -> Self {
        Self {
            ui_language: "en".into(),
            spoken_languages: vec!["en".into()],
            follow_spoken_language: true,
        }
    }
}

impl LocaleConfig {
    /// Convert into `quack_agent::state::LocaleConfig` for runtime prompt and tool localization.
    pub fn to_agent_locale(&self) -> quack_agent::state::LocaleConfig {
        quack_agent::state::LocaleConfig {
            ui_language: self.ui_language.clone(),
            spoken_languages: self.spoken_languages.clone(),
            follow_spoken_language: self.follow_spoken_language,
        }
        .normalized()
    }
}

/// Project Quack direct-voice agent, Tool Registry, Pack storage, and inbound MCP configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct QuackCfg {
    /// Accepted for compatibility with existing configuration. Quack always runs.
    #[serde(rename = "enabled", skip_serializing)]
    _legacy_enabled: Option<bool>,
    /// Gemini Live (or realtime voice) model identifier.
    pub model: String,
    /// Environment variable holding the voice API key.
    pub api_key_env: String,
    /// Inbound Streamable HTTP MCP server bind address (`127.0.0.1:8765` by default).
    pub mcp_bind: String,
    /// Optional allowlist of client IP addresses permitted to connect to inbound MCP HTTP.
    pub mcp_allow_ips: Vec<String>,
    /// Optional environment variable holding a bearer token required for inbound MCP HTTP.
    pub mcp_bearer_token_env: String,
    /// Directory containing installed Character Packs ("" -> parent of `character.dir` or `characters/`).
    pub characters_dir: String,
    /// Directory holding local Sound Packs ("" -> `<state_dir>/packs`).
    pub packs_dir: String,
    /// Optional cold archive directory for LRU-evicted Packs ("" -> disabled).
    pub archive_dir: String,
    /// Optional private read-only iCal `.ics` feed URL ("" -> hidden).
    pub calendar_ics_url: String,
    /// Allowlisted Home Assistant entity IDs exposed via optional `home.*` tools.
    pub ha_allowed_entities: Vec<String>,
    /// Optional household presence aliases, roles and Home Assistant helpers.
    pub presence: crate::presence::PresenceConfig,
    /// Optional Home Assistant Focus sync (`[quack.focus]`).
    pub focus: FocusCfg,
    /// Runtime UI and spoken language configuration (`[quack.locale]`).
    pub locale: LocaleConfig,
    /// YouTube viewer backend: `native_gstreamer` (default) | `wpe_tv` (legacy alias) | `cattube` | `mpv_ytdlp`.
    pub youtube_viewer: String,
    /// DIAL HTTP port. Zero disables LAN discovery.
    pub dial_port: u16,
    /// Declarative multi-source cameras (`[quack.cameras]` + `[[quack.cameras.sources]]`,
    /// also accepts legacy `[[quack.cameras]]`).
    pub cameras: quack_agent::cameras::CamerasConfig,
    pub go2rtc: Option<quack_agent::cameras::Go2RtcConfig>,
    /// Declarative multi-source music providers, default player & default account (`[quack.music]`).
    pub music: quack_agent::music::MusicConfig,
    /// Declarative multi-source Photo Screen Saver (`[quack.screensaver]`).
    #[serde(default)]
    pub screensaver: quack_agent::screensaver::ScreensaverConfig,
    /// Optional advisory decision sources (`[quack.decisions]`).
    pub decisions: quack_agent::decisions::DecisionsConfig,
    /// Declarative System-2 reasoning and Canvas providers (`[quack.system2]`).
    #[serde(default)]
    pub system2: quack_agent::system2::System2Config,
    /// Declarative board orientation & accelerometer profile (`[quack.orientation]`).
    pub orientation: crate::ui::orientation::BoardOrientationProfile,
    /// Declarative pluggable multi-slot wake-word configuration (`[quack.wake]` + `[[quack.wake.models]]`).
    pub wake: QuackWakeCfg,
    /// Enable the embedded Local Web Companion HTTP server (`Phone Companion`).
    pub companion_enabled: bool,
    /// Local Web Companion HTTP bind address (`"0.0.0.0:8080"` by default; empty disables).
    pub companion_bind: String,
    /// Friendly display name advertised by Local Web Companion (`""` -> system hostname or `"Quack"`).
    pub companion_name: String,
    /// Declarative multi-source Weather providers (`[quack.weather]` + `[[quack.weather.sources]]`).
    #[serde(default)]
    pub weather: quack_agent::WeatherConfig,
    /// Declarative Gemini grounded Web Search settings (`[quack.web_search]`).
    #[serde(default)]
    pub web_search: quack_agent::WebSearchConfig,
    /// Optional room / Home Assistant area name for this unit (`""` = local device volume/brightness/focus
    /// mutations still chime-only ack; non-empty also enables chime-only ack for same-room
    /// lights/switches/fans/media_players).
    #[serde(default)]
    pub room: String,
    /// Multi-provider live voice routing (`[quack.voice]`): Gemini Live + Sign in with ChatGPT
    /// (`gpt-live-1.2-codex`) with automatic quota/auth fallback.
    #[serde(default)]
    pub voice: QuackVoiceCfg,
}

/// Multi-provider live voice settings (`[quack.voice]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct QuackVoiceCfg {
    /// Use `"auto"` for automatic failover or pin `"local_realtime"`, `"local_modular"`,
    /// `"xai_grok"`, `"openai_codex"` or `"gemini"`.
    pub provider: String,
    /// ChatGPT Live model ID (default `"gpt-live-1.2-codex"`).
    pub codex_model: String,
    /// Delegated Codex `/responses` brain model ID for tool execution (default `"gpt-6.2-sol"`).
    pub codex_brain_model: String,
    /// Default ChatGPT Live voice name (`sol`, `arbor`, `breeze`, `cove`, `ember`, `juniper`, `maple`, `spruce`, `vale`).
    pub codex_voice: String,
    /// Optional override for the Codex backend base URL (empty = canonical `chatgpt.com/backend-api/codex`).
    pub codex_base_url: String,
    /// xAI Grok Voice model ID (default `"grok-voice-latest"`).
    pub xai_model: String,
    /// Default xAI Grok Voice name (`ara`, `eve`, `rex`, `sal`, `leo`).
    pub xai_voice: String,
    /// Optional override for the xAI API base URL (empty = canonical `https://api.x.ai/v1`).
    pub xai_api_base_url: String,
    /// OpenAI-standard Local / Custom Realtime WebSocket (`[quack.voice.local_realtime]`).
    #[serde(default)]
    pub local_realtime: quack_agent::LocalRealtimeVoiceConfig,
    /// OpenAI-standard Modular Voice Pipeline (`[quack.voice.local_modular]`).
    #[serde(default)]
    pub local_modular: quack_agent::LocalModularVoiceConfig,
}

impl Default for QuackVoiceCfg {
    fn default() -> Self {
        Self {
            provider: "auto".into(),
            codex_model: quack_agent::voice_openai_codex::DEFAULT_CODEX_LIVE_MODEL.into(),
            codex_brain_model: quack_agent::voice_openai_codex::DEFAULT_CODEX_BRAIN_MODEL.into(),
            codex_voice: quack_agent::voice_openai_codex::DEFAULT_CODEX_LIVE_VOICE.into(),
            codex_base_url: String::new(),
            xai_model: quack_agent::DEFAULT_XAI_LIVE_MODEL.into(),
            xai_voice: quack_agent::DEFAULT_XAI_LIVE_VOICE.into(),
            xai_api_base_url: String::new(),
            local_realtime: quack_agent::LocalRealtimeVoiceConfig::default(),
            local_modular: quack_agent::LocalModularVoiceConfig::default(),
        }
    }
}

/// Declarative pluggable wake-word settings (`[quack.wake]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct QuackWakeCfg {
    /// Maximum concurrent active wake-word slots (1..=4, default 4).
    pub max_active: usize,
    /// Default active wake-word IDs when no runtime preference is persisted yet.
    pub active: Vec<String>,
    /// Default wake sensitivity: `"less"` | `"normal"` | `"more"`.
    pub sensitivity: String,
    /// Play a soft audible chime on hands-free wake-word detection (`true` by default;
    /// suppressed automatically in Do Not Disturb and Sleep Focus, and toggleable at runtime
    /// in device and iOS companion settings).
    pub wake_chime: bool,
    /// Optional per-model declarative sources/overrides (`[[quack.wake.models]]`).
    pub models: Vec<QuackWakeModelCfg>,
}

impl Default for QuackWakeCfg {
    fn default() -> Self {
        Self {
            max_active: wakeword::MAX_ACTIVE_WAKE_WORDS,
            active: Vec::new(),
            sensitivity: "normal".into(),
            wake_chime: true,
            models: Vec::new(),
        }
    }
}

/// One declarative wake-word source or metadata override (`[[quack.wake.models]]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct QuackWakeModelCfg {
    pub id: String,
    /// `"whisper_wake"` | `"micro_wake_word"` | `""` (inferred from file extension).
    pub engine: String,
    /// Optional path to a `.qwake` probe or `.json` manifest (relative to config file if relative).
    pub path: String,
    /// Optional display phrase override.
    pub phrase: String,
    /// Optional ISO-639-1 spoken language hint (e.g. `"en"`, `"he"`, `"ru"`).
    pub language: String,
    /// Optional explicit enable/disable flag.
    pub enabled: Option<bool>,
    /// Optional probability/similarity cutoff override (`0.0..=1.0`).
    pub cutoff: Option<f32>,
}

impl Default for QuackCfg {
    fn default() -> Self {
        QuackCfg {
            _legacy_enabled: None,
            model: quack_agent::voice::DEFAULT_GEMINI_LIVE_MODEL.into(),
            api_key_env: "GEMINI_API_KEY".into(),
            mcp_bind: "127.0.0.1:8765".into(),
            mcp_allow_ips: Vec::new(),
            mcp_bearer_token_env: String::new(),
            characters_dir: String::new(),
            packs_dir: String::new(),
            archive_dir: String::new(),
            calendar_ics_url: String::new(),
            ha_allowed_entities: Vec::new(),
            presence: crate::presence::PresenceConfig::default(),
            focus: FocusCfg::default(),
            locale: LocaleConfig::default(),
            youtube_viewer: "native_gstreamer".into(),
            dial_port: crate::dial::DEFAULT_DIAL_PORT,
            cameras: quack_agent::cameras::CamerasConfig::default(),
            go2rtc: None,
            music: quack_agent::music::MusicConfig::default(),
            screensaver: quack_agent::screensaver::ScreensaverConfig::default(),
            decisions: quack_agent::decisions::DecisionsConfig::default(),
            system2: quack_agent::system2::System2Config::default(),
            orientation: crate::ui::orientation::BoardOrientationProfile::default(),
            wake: QuackWakeCfg::default(),
            companion_enabled: true,
            companion_bind: "0.0.0.0:8080".into(),
            companion_name: String::new(),
            weather: quack_agent::WeatherConfig::default(),
            web_search: quack_agent::WebSearchConfig::default(),
            room: String::new(),
            voice: QuackVoiceCfg::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct FocusCfg {
    /// An input_select, input_boolean, or other state entity. Empty disables sync.
    pub ha_entity: String,
    pub sleep_states: Vec<String>,
    pub dnd_states: Vec<String>,
    pub off_states: Vec<String>,
}

impl Default for FocusCfg {
    fn default() -> Self {
        Self {
            ha_entity: String::new(),
            sleep_states: ["sleep", "night", "bedtime", "on"].map(String::from).into(),
            dnd_states: ["do_not_disturb", "do not disturb", "dnd", "personal", "work"]
                .map(String::from).into(),
            off_states: ["off", "none", "normal", "day"].map(String::from).into(),
        }
    }
}

impl FocusCfg {
    pub fn map_ha_state(&self, raw: &str) -> Option<FocusMode> {
        let state = raw.trim().to_lowercase();
        [
            (&self.sleep_states, FocusMode::Sleep),
            (&self.dnd_states, FocusMode::DoNotDisturb),
            (&self.off_states, FocusMode::Off),
        ]
        .into_iter()
        .find(|(states, _)| states.iter().any(|entry| entry.trim().to_lowercase() == state))
        .map(|(_, mode)| mode)
    }
}

/// Home Assistant connection and link settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct HomeAssistantCfg {
    /// "http://homeassistant.example.home:8123"; "" = found on the screen at the first start
    /// (mDNS, saved in <state_dir>/settings.toml as `ha_url`); until then no connection.
    pub url: String,
    /// A file holding a long-lived access token, readable only by the body's user; relative to
    /// the configuration file's directory. Used while the body is not linked by QR code
    /// (Settings → Home Assistant: the tokens go to `<state_dir>/ha-auth.json` and win).
    pub token_file: String,
    /// The TCP port Home Assistant sends the phone back to while the link page is shown
    /// (crates/quack/src/ha/link.rs); nothing listens on it otherwise. The firewall must let the
    /// LAN reach it.
    pub link_port: u16,
    /// home-companion-brain's MCP server, as the setup tells Home Assistant (`http://<body>:<port>/mcp`).
    pub mcp_port: u16,
}

/// The weather on the home screen.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct WeatherCfg {
    /// A `weather.*` entity of Home Assistant; "" = no weather.
    pub entity: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Satellite {
    /// Display name used during Home Assistant setup and for AirPlay.
    pub name: String,
    /// Suggested area ("" = none).
    pub area: String,
    pub bind: String,
    /// Legacy allowlist, still validated when present in an existing configuration.
    pub allowed: Vec<String>,
    /// Accepted from older configurations.
    pub ping: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CharacterCfg {
    /// "" = optional installed character pack path (unused in Bento/Quack-managed mode).
    pub dir: String,
    /// Used unless the user picked one on screen (<state_dir>/settings.toml); "" = chosen on
    /// the screen at the first start (English until then).
    pub language: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct WakeWordCfg {
    /// Empty selects an installed or enrolled wake word. A path selects a specific model.
    pub model: String,
    /// Local offline `microWakeWord` stop words (`stop` and any `<state_dir>/stopwords/`
    /// `.json` manifests), heard only while a timer/alarm rings or media plays: `""` = auto-discover;
    /// `"off"` = none; else manifest paths separated by commas.
    pub stop_model: String,
    /// 0.0 = the manifest's.
    pub cutoff: f32,
    pub refractory_seconds: f32,
    pub cooloff_seconds: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AudioCfg {
    /// alsa | cpal | null | file
    pub backend: String,
    pub playback_device: String,
    pub capture_device: String,
    pub capture_channels: u16,
    /// left | right | average
    pub capture_channel: String,
    pub period_ms: u32,
    pub keep_open: bool,
    pub agc: bool,
    /// Playback-gated 16 kHz WebRTC AEC3-only (requires `webrtc` or `webrtc-system`).
    pub aec: bool,
    pub realtime: bool,
    pub volume: f32,
    /// The speaker volume (src/volume.rs): the card's mixer control it goes on ("" = the
    /// software gain of the mix, 100 % = `volume`).
    pub volume_control: String,
    /// The mixer device of that control.
    pub volume_card: String,
    /// The control's value at 100 %: the ceiling, never exceeded.
    pub volume_max_amp: i64,
    /// The control's value at the lowest step (`volume_step` %); linear in between.
    pub volume_min_amp: i64,
    /// One press of a volume key, in percent (also the lowest volume).
    pub volume_step: u8,
    /// Independent Alarm & Timer rail volume in percent (`30..=100`, default `65`).
    pub alarm_volume_pct: u8,
    /// Maximum voice TTS loudness percent while Night Mode is active (`5..=100`, default `35`).
    pub night_voice_cap_pct: u8,
    /// backend = file only.
    pub capture_file: String,
    /// backend = file only.
    pub playback_file: String,
    /// backend = file only: pace like a card (false = as fast as there is something to play).
    pub file_realtime: bool,
    pub record: RecordCfg,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RecordCfg {
    /// Dev-only local wake-sample capture (off by default, never uploaded to any server).
    pub enabled: bool,
    /// Local storage directory (`0700`); defaults to `/run/quack/dev-wake` (tmpfs RAM, zero eMMC wear).
    pub dir: String,
    pub keep: usize,
    pub pre_roll_ms: u32,
    /// Pre-wake audio buffered in RAM before a wake trigger (`ms`, default `3000`).
    pub wake_context_ms: u32,
    /// When `true` (default), confirmed conversations are dropped in RAM without writing to disk;
    /// only false/aborted wakes (`rejected_fp`, `dead_air`, `stopped`) are saved.
    pub false_wake_only: bool,
    /// Hard cap on post-wake audio buffered per clip (`ms`, default `2500`).
    pub max_post_wake_ms: u32,
    /// Hard total byte budget across `dir` (default `4 MiB`; `0` = unlimited).
    pub max_total_bytes: u64,
    /// Optional Unix epoch seconds expiry TTL; capture auto-disables once passed.
    pub enabled_until_unix: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct UiCfg {
    /// auto | gpu | software | window | headless
    pub renderer: String,
    pub framebuffer: String,
    /// Appliance installation orientation. "auto" follows the accelerometer;
    /// 0, 90, 180 or 270 (clockwise) fixes the mount.
    pub rotation: String,
    /// Touch screen: "auto" (the first /dev/input/event* with multi-touch axes), "" (none) or
    /// a device path. Not used in the simulator (the mouse is the touch there).
    pub touch: String,
    /// Wave refresh while a conversation is on screen.
    pub fps: u32,
    /// "" = <state_dir>/screenshots
    pub screenshot_dir: String,
}

/// Backlight, awake period, animations (crates/quack/src/ui/backlight.rs).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ScreenCfg {
    /// "auto" (the first /sys/class/backlight/*), "" (none: levels are only logged) or the
    /// backlight's directory.
    pub backlight: String,
    /// The home screen while nobody is around (0 = dark; the panel stays on).
    pub idle_brightness: u32,
    /// Every other screen, and the home screen while awake.
    pub active_brightness: u32,
    /// Night mode (its hours are in Settings → Screen): the levels never go above these.
    pub night_brightness: u32,
    pub night_active_brightness: u32,
    /// The levels follow the ambient light sensor (VCNL4200; ui/light.rs) on a curve through
    /// three points: `[lux, idle, active]` in the dark, in a lit room, in daylight. Without a
    /// sensor (or false) `idle_brightness` and `active_brightness` are used.
    pub auto_brightness: bool,
    pub auto_dark: [f32; 3],
    pub auto_room: [f32; 3],
    pub auto_bright: [f32; 3],
    /// How long a touch, a volume key, a movement or the end of a conversation keeps the home
    /// screen bright and the character moving.
    pub awake_seconds: f32,
    /// The volume keys (change the volume and wake the screen).
    pub keys: bool,
    /// "auto" (the first IIO device with in_accel_x_raw), "" (none) or the IIO device's directory.
    pub accelerometer: String,
    /// Movement between two readings (every 0.5 s) that wakes the screen, m/s² (0 = off).
    pub motion_threshold: f32,
    /// Bench option for lower IR pulse energy. Recheck approach range on the installed bezel.
    pub proximity_low_power: bool,
    /// The character's animations (false: still poses only).
    pub animations: bool,
    /// The loading animation plays from start-up until Home Assistant connects, at most this long.
    pub loading_seconds: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TimersCfg {
    pub bell_repeats: u32,
    pub bell_gap_seconds: f32,
    /// A timer found due by more than this at start is dropped silently.
    pub overdue_limit_seconds: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Paths {
    /// "" = /var/lib/home-companion (simulator: $XDG_STATE_HOME/home-companion).
    pub state_dir: String,
    /// "" = the repository's locales/ when run from the build tree, else
    /// /usr/share/home-companion/locales.
    pub locales_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LogCfg {
    /// error | warn | info | debug | trace (RUST_LOG overrides)
    pub level: String,
    /// auto | journal | text | json
    pub format: String,
    /// "" = stderr; else a file the lines are appended to.
    pub file: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            version: VERSION,
            satellite: Satellite::default(),
            character: CharacterCfg::default(),
            wake_word: WakeWordCfg::default(),
            audio: AudioCfg::default(),
            ui: UiCfg::default(),
            screen: ScreenCfg::default(),
            timers: TimersCfg::default(),
            home: quack_agent::HomeConfig::default(),
            home_assistant: HomeAssistantCfg::default(),
            weather: WeatherCfg::default(),
            web: Default::default(),
            _legacy_reflexes: None,
            _legacy_brain: None,
            _legacy_lists: None,
            _legacy_usage: None,
            _legacy_update: None,
            airplay: Default::default(),
            paths: Paths::default(),
            log: LogCfg::default(),
            quack: QuackCfg::default(),
        }
    }
}

impl Default for Satellite {
    fn default() -> Self {
        Satellite {
            name: "ThinkSmart View".into(),
            area: String::new(),
            bind: "0.0.0.0:10700".into(),
            allowed: Vec::new(),
            ping: true,
        }
    }
}

impl Default for WakeWordCfg {
    fn default() -> Self {
        WakeWordCfg {
            model: String::new(),
            cutoff: 0.0,
            stop_model: String::new(),
            refractory_seconds: 2.0,
            cooloff_seconds: 1.0,
        }
    }
}

impl Default for AudioCfg {
    fn default() -> Self {
        AudioCfg {
            backend: if cfg!(target_os = "linux") {
                "alsa"
            } else {
                "cpal"
            }
            .into(),
            playback_device: "hw:0,0".into(),
            capture_device: "hw:0,1".into(),
            capture_channels: 2,
            capture_channel: "beamform".into(),
            period_ms: 20,
            keep_open: true,
            agc: cfg!(any(feature = "webrtc", feature = "webrtc-system")),
            aec: false,
            realtime: true,
            volume: 1.0,
            volume_control: "Speaker Amp Master".into(),
            volume_card: "hw:0".into(),
            volume_max_amp: 85,
            volume_min_amp: 47,
            volume_step: 5,
            alarm_volume_pct: 65,
            night_voice_cap_pct: 35,
            capture_file: String::new(),
            playback_file: String::new(),
            file_realtime: true,
            record: RecordCfg::default(),
        }
    }
}

impl Default for RecordCfg {
    fn default() -> Self {
        RecordCfg {
            enabled: false,
            dir: "/run/quack/dev-wake".into(),
            keep: 20,
            pre_roll_ms: 0,
            wake_context_ms: 3000,
            false_wake_only: true,
            max_post_wake_ms: 2500,
            max_total_bytes: audio::DEFAULT_RECORDER_MAX_TOTAL_BYTES,
            enabled_until_unix: None,
        }
    }
}

impl Default for UiCfg {
    fn default() -> Self {
        UiCfg {
            renderer: "auto".into(),
            framebuffer: "/dev/fb0".into(),
            rotation: "auto".into(),
            touch: "auto".into(),
            fps: 15,
            screenshot_dir: String::new(),
        }
    }
}

impl Default for ScreenCfg {
    fn default() -> Self {
        ScreenCfg {
            backlight: "auto".into(),
            idle_brightness: 600,
            active_brightness: 4095,
            night_brightness: 40,
            night_active_brightness: 400,
            auto_brightness: true,
            // In the sensor's own lux: behind the dark bezel glass the VCNL4200 reads about ten
            // times less than the room (measured on the device, 2026-11-05: ~1.5 for a room lit
            // in the evening, ~300 for a phone torch held close).
            auto_dark: [0.2, 40.0, 400.0],
            auto_room: [20.0, 600.0, 2200.0],
            auto_bright: [100.0, 1200.0, 4095.0],
            awake_seconds: 60.0,
            keys: true,
            accelerometer: "auto".into(),
            motion_threshold: 1.5,
            proximity_low_power: false,
            animations: true,
            loading_seconds: 30.0,
        }
    }
}

impl Default for TimersCfg {
    fn default() -> Self {
        TimersCfg {
            bell_repeats: 6,
            bell_gap_seconds: 1.0,
            overdue_limit_seconds: 600,
        }
    }
}

impl Default for HomeAssistantCfg {
    fn default() -> Self {
        HomeAssistantCfg {
            url: String::new(),
            token_file: "ha-token".into(),
            link_port: 8124,
            mcp_port: 10701,
        }
    }
}

impl Default for WeatherCfg {
    fn default() -> Self {
        WeatherCfg {
            entity: "weather.home".into(),
        }
    }
}

impl Default for LogCfg {
    fn default() -> Self {
        LogCfg {
            level: "info".into(),
            format: "auto".into(),
            file: String::new(),
        }
    }
}

/// The default configuration file: `/etc/quack/quack.toml` on the device,
/// `$XDG_CONFIG_HOME/quack/quack.toml` (else `~/.config/…`) for the simulator.
/// Falls back to legacy `home-companion.toml` if present when the new path is absent.
pub fn default_path(simulator: bool) -> PathBuf {
    if simulator {
        let base = xdg_dir("XDG_CONFIG_HOME", ".config");
        let primary = base.join("quack").join("quack.toml");
        if primary.exists() {
            return primary;
        }
        let legacy = base.join("home-companion").join("home-companion.toml");
        if legacy.exists() {
            return legacy;
        }
        primary
    } else {
        let primary = PathBuf::from("/etc/quack/quack.toml");
        if primary.exists() {
            return primary;
        }
        let legacy = PathBuf::from("/etc/home-companion/home-companion.toml");
        if legacy.exists() {
            return legacy;
        }
        primary
    }
}

fn xdg_dir(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(fallback)))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// How the configuration was found (for the start-up log).
#[derive(Debug, Clone)]
pub enum Source {
    File(PathBuf),
    /// The default file does not exist: defaults.
    Missing(PathBuf),
}

/// Loads the configuration: defaults, then the simulator's overrides, then the file (the file
/// wins), then the version migration and [`Config::resolve`]. `explicit` is `--config`: a
/// missing explicit file is an error, a missing default file is not.
pub fn load(explicit: Option<&Path>, simulator: bool) -> Result<(Config, Source), String> {
    let path = explicit
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_path(simulator));
    let mut base = Config::default();
    if simulator {
        base.audio.backend = "cpal".into();
        base.audio.capture_channels = 1;
        base.audio.capture_device = String::new();
        base.audio.playback_device = String::new();
        base.audio.volume_control = String::new();
        base.ui.renderer = "window".into();
        base.ui.touch = String::new();
        base.screen.backlight = String::new();
        base.screen.accelerometer = String::new();
        base.screen.keys = false;
        base.audio.record.dir = String::new();
    }
    let (mut cfg, source) = match std::fs::read_to_string(&path) {
        Ok(text) => {
            let file: toml::Table =
                toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
            let file = migrate(file).map_err(|e| format!("{}: {e}", path.display()))?;
            let mut merged = toml::Table::try_from(&base).map_err(|e| format!("defaults: {e}"))?;
            merge(&mut merged, file);
            let cfg: Config = merged
                .try_into()
                .map_err(|e| format!("{}: {e}", path.display()))?;
            (cfg, Source::File(path.clone()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && explicit.is_none() => {
            (base, Source::Missing(path.clone()))
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let base_dir = match &source {
        Source::File(p) => p.parent().map(Path::to_path_buf).unwrap_or_default(),
        Source::Missing(_) => std::env::current_dir().unwrap_or_default(),
    };
    cfg.resolve(&base_dir, simulator);
    cfg.validate()?;
    Ok((cfg, source))
}

/// Version migrations of the file's table (none yet: format 1 is the first).
fn migrate(mut t: toml::Table) -> Result<toml::Table, String> {
    let v = t
        .get("version")
        .and_then(|v| v.as_integer())
        .unwrap_or(VERSION as i64);
    if v < 1 || v > VERSION as i64 {
        return Err(format!(
            "version = {v}: this program reads version {VERSION}"
        ));
    }
    t.insert("version".into(), toml::Value::Integer(VERSION as i64));
    Ok(t)
}

/// Deep merge: tables are merged key by key, everything else is replaced.
fn merge(base: &mut toml::Table, over: toml::Table) {
    for (k, v) in over {
        match (base.get_mut(&k), v) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => merge(b, o),
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}

fn resolve_path(base: &Path, p: &mut String) {
    if !p.is_empty() && Path::new(p.as_str()).is_relative() {
        *p = base.join(p.as_str()).to_string_lossy().into_owned();
    }
}

impl Config {
    /// Relative paths against `base` (the file's directory), then the empty "find it" paths.
    pub fn resolve(&mut self, base: &Path, simulator: bool) {
        for p in [
            &mut self.character.dir,
            &mut self.wake_word.model,
            &mut self.audio.capture_file,
            &mut self.audio.playback_file,
            &mut self.audio.record.dir,
            &mut self.ui.screenshot_dir,
            &mut self.paths.state_dir,
            &mut self.paths.locales_dir,
            &mut self.log.file,
            &mut self.home_assistant.token_file,
            &mut self.quack.characters_dir,
            &mut self.quack.packs_dir,
            &mut self.quack.archive_dir,
        ] {
            resolve_path(base, p);
        }
        for model in &mut self.quack.wake.models {
            resolve_path(base, &mut model.path);
        }
        for provider in &mut self.home.providers {
            resolve_path(base, &mut provider.token_file);
        }
        if self.character.dir.is_empty() {
            let repo = character::repo_characters().join("alfred");
            self.character.dir = if repo.is_dir() {
                clean(&repo)
            } else {
                format!("{SHARE_DIR}/characters/alfred")
            };
        }
        if self.paths.locales_dir.is_empty() {
            let repo = locale::repo_locales();
            self.paths.locales_dir = if repo.is_dir() {
                clean(&repo)
            } else {
                format!("{SHARE_DIR}/locales")
            };
        }
        if self.paths.state_dir.is_empty() {
            self.paths.state_dir = if simulator {
                xdg_dir("XDG_STATE_HOME", ".local/state")
                    .join("quack")
                    .to_string_lossy()
                    .into_owned()
            } else {
                "/var/lib/quack".into()
            };
        }
        if self.ui.screenshot_dir.is_empty() {
            self.ui.screenshot_dir = Path::new(&self.paths.state_dir)
                .join("screenshots")
                .to_string_lossy()
                .into_owned();
        }
        if self.audio.record.dir.is_empty() {
            self.audio.record.dir = Path::new(&self.paths.state_dir)
                .join("dev-wake")
                .to_string_lossy()
                .into_owned();
        }
        if self.quack.characters_dir.is_empty() {
            let parent = Path::new(&self.character.dir)
                .parent()
                .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
                .map(clean);
            self.quack.characters_dir = parent.unwrap_or_else(|| {
                let repo = character::repo_characters();
                if repo.is_dir() {
                    clean(&repo)
                } else {
                    format!("{SHARE_DIR}/characters")
                }
            });
        }
        if self.wake_word.stop_model.is_empty() {
            let models = crate::wake_models::discover_stop_models(
                &self.state_dir(),
                Path::new(&self.character.dir),
                Path::new(&self.quack.characters_dir),
                "",
                &self.quack.locale.spoken_languages,
                &self.quack.locale.ui_language,
                &self.character.language,
            );
            self.wake_word.stop_model = models
                .iter()
                .map(|m| m.manifest_path.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(",");
        }
        if self.quack.packs_dir.is_empty() {
            self.quack.packs_dir = Path::new(&self.paths.state_dir)
                .join("packs")
                .to_string_lossy()
                .into_owned();
        }
    }

    fn validate(&self) -> Result<(), String> {
        let one_of = |key: &str, v: &str, ok: &[&str]| {
            if ok.contains(&v) {
                Ok(())
            } else {
                Err(format!("{key} = {v:?}: expected one of {}", ok.join(", ")))
            }
        };
        one_of(
            "audio.backend",
            &self.audio.backend,
            &["alsa", "cpal", "null", "file"],
        )?;
        one_of(
            "audio.capture_channel",
            &self.audio.capture_channel,
            &["left", "right", "average", "beamform"],
        )?;
        one_of(
            "ui.renderer",
            &self.ui.renderer,
            &["auto", "gpu", "software", "window", "headless"],
        )?;
        one_of(
            "ui.rotation",
            &self.ui.rotation,
            &["auto", "0", "90", "180", "270"],
        )?;
        one_of(
            "log.level",
            &self.log.level,
            &["error", "warn", "info", "debug", "trace"],
        )?;
        one_of(
            "log.format",
            &self.log.format,
            &["auto", "journal", "text", "json"],
        )?;
        self.bind_addr()?;
        self.allowed_nets()?;
        self.home.validate()?;
        if !self.home_assistant.url.is_empty() {
            crate::ha::endpoint(&self.home_assistant.url)
                .map_err(|e| format!("home_assistant.url = {e}"))?;
        }
        if !self.weather.entity.is_empty() && !self.weather.entity.starts_with("weather.") {
            return Err(format!(
                "weather.entity = {:?}: a weather.* entity",
                self.weather.entity
            ));
        }
        if !(0.0..=1.0).contains(&self.audio.volume) {
            return Err(format!("audio.volume = {}: 0.0 to 1.0", self.audio.volume));
        }
        let a = &self.audio;
        if !(1..=50).contains(&a.volume_step) {
            return Err(format!("audio.volume_step = {}: 1 to 50", a.volume_step));
        }
        if !(30..=100).contains(&a.alarm_volume_pct) {
            return Err(format!(
                "audio.alarm_volume_pct = {}: 30 to 100",
                a.alarm_volume_pct
            ));
        }
        if !(5..=100).contains(&a.night_voice_cap_pct) {
            return Err(format!(
                "audio.night_voice_cap_pct = {}: 5 to 100",
                a.night_voice_cap_pct
            ));
        }
        if a.volume_min_amp < 0 || a.volume_min_amp > a.volume_max_amp {
            return Err(format!(
                "audio.volume_min_amp = {}: 0 to volume_max_amp ({})",
                a.volume_min_amp, a.volume_max_amp
            ));
        }
        if !(1..=2).contains(&self.audio.capture_channels) {
            return Err(format!(
                "audio.capture_channels = {}: 1 or 2",
                self.audio.capture_channels
            ));
        }
        if self.ui.fps == 0 || self.ui.fps > 60 {
            return Err(format!("ui.fps = {}: 1 to 60", self.ui.fps));
        }
        let sc = &self.screen;
        if !(0.0..=3600.0).contains(&sc.awake_seconds) {
            return Err(format!(
                "screen.awake_seconds = {}: 0 to 3600",
                sc.awake_seconds
            ));
        }
        if !(0.0..=600.0).contains(&sc.loading_seconds) {
            return Err(format!(
                "screen.loading_seconds = {}: 0 to 600",
                sc.loading_seconds
            ));
        }
        if sc.motion_threshold.is_nan() || sc.motion_threshold < 0.0 {
            return Err(format!(
                "screen.motion_threshold = {}: 0 (off) or more",
                sc.motion_threshold
            ));
        }
        self.web.validate()?;
        if self.home_assistant.link_port == 0 {
            return Err("home_assistant.link_port = 0: a free TCP port, 8124 by default".into());
        }
        if !(0.0..=1.0).contains(&self.wake_word.cutoff) {
            return Err(format!(
                "wake_word.cutoff = {}: 0.0 (the manifest's) to 1.0",
                self.wake_word.cutoff
            ));
        }
        one_of(
            "quack.youtube_viewer",
            &self.quack.youtube_viewer,
            &["native_gstreamer", "wpe_tv", "cattube", "mpv_ytdlp"],
        )?;
        for ip in &self.quack.mcp_allow_ips {
            ip.parse::<std::net::IpAddr>()
                .map_err(|e| format!("quack.mcp_allow_ips entry {ip:?}: {e}"))?;
        }
        if !self.quack.mcp_bearer_token_env.is_empty() {
            let bytes = self.quack.mcp_bearer_token_env.as_bytes();
            if bytes[0].is_ascii_digit()
                || !bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
            {
                return Err(format!(
                    "quack.mcp_bearer_token_env = {:?}: expected ASCII alphanumeric or '_' and not starting with a digit",
                    self.quack.mcp_bearer_token_env
                ));
            }
        }
        if !self.quack.mcp_bind.is_empty() {
            let addr = self
                .quack
                .mcp_bind
                .parse::<std::net::SocketAddr>()
                .map_err(|e| format!("quack.mcp_bind = {:?}: {e}", self.quack.mcp_bind))?;
            if !addr.ip().is_loopback()
                && self.quack.mcp_allow_ips.is_empty()
                && self.quack.mcp_bearer_token_env.trim().is_empty()
            {
                return Err("non-loopback quack.mcp_bind requires quack.mcp_allow_ips or quack.mcp_bearer_token_env".into());
            }
        }
        if !self.quack.calendar_ics_url.is_empty()
            && !self.quack.calendar_ics_url.starts_with("http://")
            && !self.quack.calendar_ics_url.starts_with("https://")
        {
            return Err(format!(
                "quack.calendar_ics_url = {:?}: expected http:// or https:// URL",
                self.quack.calendar_ics_url
            ));
        }
        if self.quack.locale.ui_language.trim().is_empty() {
            return Err("quack.locale.ui_language must not be empty".into());
        }
        if self.quack.locale.spoken_languages.is_empty()
            || self
                .quack
                .locale
                .spoken_languages
                .iter()
                .any(|lang| lang.trim().is_empty())
        {
            return Err(
                "quack.locale.spoken_languages must contain at least one non-empty language tag"
                    .into(),
            );
        }
        if !(1..=wakeword::MAX_ACTIVE_WAKE_WORDS).contains(&self.quack.wake.max_active) {
            return Err(format!(
                "quack.wake.max_active = {}: expected 1..={}",
                self.quack.wake.max_active,
                wakeword::MAX_ACTIVE_WAKE_WORDS
            ));
        }
        one_of(
            "quack.wake.sensitivity",
            &self.quack.wake.sensitivity.to_ascii_lowercase(),
            &["less", "normal", "more"],
        )?;
        for m in &self.quack.wake.models {
            if let Some(c) = m.cutoff
                && !(0.0..=1.0).contains(&c)
            {
                return Err(format!(
                    "quack.wake.models[{}].cutoff = {c}: expected 0.0..=1.0",
                    m.id
                ));
            }
        }
        if self.quack.companion_enabled && !self.quack.companion_bind.is_empty() {
            self.quack
                .companion_bind
                .parse::<std::net::SocketAddr>()
                .map_err(|e| {
                    format!(
                        "quack.companion_bind = {:?}: {e}",
                        self.quack.companion_bind
                    )
                })?;
        }
        if self
            .quack
            .companion_name
            .chars()
            .any(|c| c == '\r' || c == '\n' || c == '\0' || c.is_control())
        {
            return Err("quack.companion_name must not contain control characters".into());
        }
        Ok(())
    }

    /// Enabled smart-home providers sorted by `(priority, config_index)`.
    ///
    /// Backwards-compatibility: when `[[home.providers]]` does not explicitly declare a
    /// `home_assistant` entry (enabled or disabled) and legacy `[home_assistant]` has a URL
    /// or linked `<state_dir>/ha-auth.json` (without `ha-disabled`), synthesize a lower-priority
    /// `home_assistant` provider automatically.
    pub fn effective_home_providers(&self) -> Vec<quack_agent::HomeProviderConfig> {
        let mut providers: Vec<quack_agent::HomeProviderConfig> = self
            .home
            .sorted_enabled_providers()
            .into_iter()
            .cloned()
            .collect();
        if !self
            .home
            .has_declared_kind(quack_agent::HomeProviderKind::HomeAssistant)
        {
            let state_dir = self.state_dir();
            let disabled = state_dir.join(quack_agent::home_ha::HA_DISABLED_FILE).exists();
            let linked = state_dir.join(quack_agent::home_ha::HA_AUTH_FILE).exists();
            if !disabled && (!self.home_assistant.url.trim().is_empty() || linked) {
                providers.push(quack_agent::HomeProviderConfig {
                    id: "home_assistant".into(),
                    kind: quack_agent::HomeProviderKind::HomeAssistant,
                    enabled: true,
                    priority: 100,
                    url: self.home_assistant.url.clone(),
                    token_env: "QUACK_HA_TOKEN".into(),
                    token_file: self.home_assistant.token_file.clone(),
                    tls_pin_sha256: String::new(),
                    timeout_secs: None,
                });
                providers.sort_by_key(|p| p.priority);
            }
        }
        providers
    }

    /// Highest-priority enabled `home_assistant` provider (if any and not disconnected via `ha-disabled`).
    pub fn enabled_ha_provider(&self) -> Option<quack_agent::HomeProviderConfig> {
        if self
            .state_dir()
            .join(quack_agent::home_ha::HA_DISABLED_FILE)
            .exists()
        {
            return None;
        }
        self.effective_home_providers()
            .into_iter()
            .find(|p| p.kind == quack_agent::HomeProviderKind::HomeAssistant)
    }

    /// True when Home Assistant is enabled (either via `[[home.providers]]` or legacy `[home_assistant]`).
    /// False on Keel-only units or when `home_assistant` is explicitly `enabled = false`.
    pub fn has_enabled_ha_provider(&self) -> bool {
        self.enabled_ha_provider().is_some()
    }

    /// True when at least one `kind = "keel"` provider is enabled in `[[home.providers]]`.
    pub fn has_enabled_keel_provider(&self) -> bool {
        self.effective_home_providers()
            .iter()
            .any(|p| p.kind == quack_agent::HomeProviderKind::Keel)
    }

    /// Effective base URL for the enabled Home Assistant provider (preferring linked `ha-auth.json`,
    /// then the enabled `[[home.providers]]` entry, then legacy `[home_assistant] url`).
    pub fn enabled_ha_url(&self) -> Option<String> {
        let ha_provider = self.enabled_ha_provider()?;
        let auth = self.ha_auth();
        if let Ok(Some(linked)) = crate::ha::auth::load(auth.auth_file()) {
            let u = linked.hass_url.trim();
            if !u.is_empty() {
                return Some(u.to_string());
            }
        }
        let provider_url = ha_provider.url.trim();
        if !provider_url.is_empty() {
            return Some(provider_url.to_string());
        }
        let legacy = self.home_assistant.url.trim();
        (!legacy.is_empty()).then(|| legacy.to_string())
    }

    /// Home Assistant's address and a token are configured (else Settings → Home Assistant and
    /// the first start show the setup page).
    pub fn ha_linked(&self) -> bool {
        self.enabled_ha_url().is_some() && self.ha_auth().has_token()
    }

    /// The body's tokens for Home Assistant (linked by QR code, or the token file).
    pub fn ha_auth(&self) -> crate::ha::auth::Auth {
        let ha = &self.home_assistant;
        let provider = self
            .home
            .sorted_enabled_providers()
            .into_iter()
            .find(|p| p.kind == quack_agent::HomeProviderKind::HomeAssistant);
        let url = provider
            .map(|p| p.url.trim())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| ha.url.trim());
        let token_file = provider
            .map(|p| p.token_file.trim())
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| ha.token_file.trim());
        crate::ha::auth::Auth::new(url, Path::new(token_file), &self.state_dir())
    }

    /// Home Assistant's host name ("ha.example.org"), for the setup page.
    pub fn ha_host(&self) -> Option<String> {
        let url = self.enabled_ha_url()?;
        let rest = url.split_once("://").map_or(url.as_str(), |(_, r)| r);
        let host = rest.split(['/', ':']).next()?;
        (!host.is_empty()).then(|| host.to_string())
    }

    /// The automatic brightness curve, if on.
    pub fn brightness_curve(&self) -> Option<crate::ui::light::Curve> {
        let s = &self.screen;
        let point = |p: [f32; 3]| {
            (
                p[0],
                crate::ui::backlight::Levels {
                    idle: p[1].max(0.0) as u32,
                    active: p[2].max(0.0) as u32,
                },
            )
        };
        s.auto_brightness.then(|| crate::ui::light::Curve {
            dark: point(s.auto_dark),
            room: point(s.auto_room),
            bright: point(s.auto_bright),
        })
    }

    /// The setup of Home Assistant (Settings → Home Assistant), sharing `auth`.
    pub fn setup_config(
        &self,
        auth: std::sync::Arc<crate::ha::auth::Auth>,
    ) -> crate::ha::setup::SetupConfig {
        crate::ha::setup::SetupConfig {
            url: self
                .enabled_ha_url()
                .unwrap_or_else(|| self.home_assistant.url.clone()),
            auth,
            state_file: self.state_dir().join(crate::ha::setup::STATE_FILE),
            name: self.satellite.name.clone(),
        }
    }

    /// The weather thread's settings, sharing `auth` with the rest of the body.
    pub fn weather_config(
        &self,
        auth: std::sync::Arc<crate::ha::auth::Auth>,
    ) -> Option<crate::ha::WeatherConfig> {
        let ha_url = self.enabled_ha_url()?;
        if self.weather.entity.is_empty() {
            return None;
        }
        Some(crate::ha::WeatherConfig::new(
            &ha_url,
            auth,
            &self.weather.entity,
        ))
    }

    pub fn bind_addr(&self) -> Result<std::net::SocketAddr, String> {
        self.satellite
            .bind
            .parse()
            .map_err(|e| format!("satellite.bind = {:?}: {e}", self.satellite.bind))
    }

    fn allowed_nets(&self) -> Result<Vec<crate::net::Net>, String> {
        self.satellite
            .allowed
            .iter()
            .map(|a| crate::net::Net::parse(a).map_err(|e| format!("satellite.allowed {a:?}: {e}")))
            .collect()
    }

    /// The audio crate's configuration.
    pub fn audio_config(&self) -> audio::AudioConfig {
        let a = &self.audio;
        let opt = |s: &str| {
            if s.is_empty() {
                None
            } else {
                Some(PathBuf::from(s))
            }
        };
        let backend = match a.backend.as_str() {
            "cpal" => audio::Backend::Cpal,
            "null" => audio::Backend::Null,
            "file" => audio::Backend::File {
                capture: opt(&a.capture_file),
                playback: opt(&a.playback_file),
                realtime: a.file_realtime,
            },
            _ => audio::Backend::Alsa,
        };
        audio::AudioConfig {
            backend,
            playback_device: a.playback_device.clone(),
            capture_device: a.capture_device.clone(),
            capture_channels: a.capture_channels,
            capture_channel: match a.capture_channel.as_str() {
                "right" => audio::ChannelPick::Right,
                "average" => audio::ChannelPick::Average,
                "beamform" => audio::ChannelPick::Beamform,
                _ => audio::ChannelPick::Left,
            },
            period_ms: a.period_ms,
            keep_open: a.keep_open,
            idle_close: Duration::from_secs(30),
            agc: a.agc,
            aec: a.aec,
            realtime: a.realtime,
            volume: a.volume,
            recorder: a.record.enabled.then(|| audio::RecorderConfig {
                dir: PathBuf::from(&a.record.dir),
                keep: a.record.keep,
                pre_roll_ms: a.record.pre_roll_ms,
                wake_context_ms: a.record.wake_context_ms,
                false_wake_only: a.record.false_wake_only,
                max_post_wake_ms: a.record.max_post_wake_ms,
                max_total_bytes: a.record.max_total_bytes,
                enabled_until_unix: a.record.enabled_until_unix,
            }),
        }
    }

    /// The volume's configuration.
    pub fn volume_config(&self) -> crate::volume::VolumeConfig {
        let a = &self.audio;
        crate::volume::VolumeConfig {
            // Only the real card's control: the file and null backends (tests) never touch it.
            control: if a.backend == "alsa" {
                a.volume_control.clone()
            } else {
                String::new()
            },
            card: a.volume_card.clone(),
            curve: crate::volume::Curve {
                min_amp: a.volume_min_amp,
                max_amp: a.volume_max_amp,
                step: a.volume_step,
            },
            base_gain: a.volume,
        }
    }

    /// The wake word detector's configuration.
    pub fn detector_config(&self) -> wakeword::DetectorConfig {
        let w = &self.wake_word;
        wakeword::DetectorConfig {
            cutoff: (w.cutoff > 0.0).then_some(w.cutoff),
            cooloff: Duration::from_secs_f32(w.cooloff_seconds.max(0.0)),
            refractory: Duration::from_secs_f32(w.refractory_seconds.max(0.0)),
            ..Default::default()
        }
    }

    pub fn state_dir(&self) -> PathBuf {
        PathBuf::from(&self.paths.state_dir)
    }

    /// The effective configuration as TOML (`--print-config`).
    pub fn to_toml(&self) -> String {
        toml::to_string(self).unwrap_or_default()
    }
}

/// `a/b/../c` → `a/c` for display (the repository paths go through `crates/x/../../`).
fn clean(p: &Path) -> String {
    p.canonicalize()
        .unwrap_or_else(|_| p.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, text: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join("home-companion.toml");
        std::fs::write(&p, text).unwrap();
        p
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "home-companion-config-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn defaults_round_trip_and_validate() {
        let c = Config::default();
        let t = c.to_toml();
        let back: Config = toml::from_str(&t).unwrap();
        assert_eq!(back.satellite.bind, "0.0.0.0:10700");
        assert!(back.satellite.allowed.is_empty());
        assert_eq!(back.timers.bell_repeats, 6);
        assert_eq!(back.screen.idle_brightness, 600);
        assert_eq!(back.screen.active_brightness, 4095);
    }

    #[test]
    fn retired_update_usage_and_lists_sections_still_load() {
        // Devices installed before the detachment carry these sections in
        // /etc/home-companion/home-companion.toml; `check-config` must keep passing on them.
        let legacy = "version = 1\n\
                      [lists]\nshopping = \"todo.shopping\"\n\
                      [usage]\nstt_per_minute = 0.006\n\
                      [update]\nrepo = \"m0s4ik/home-companion\"\nprerelease = false\n";
        let parsed: Config = toml::from_str(legacy).expect("legacy sections are ignored");
        let out = parsed.to_toml();
        for gone in ["[update]", "[usage]", "[lists]", "m0s4ik"] {
            assert!(!out.contains(gone), "{gone} is never written back:\n{out}");
        }
        let d = tmp("legacy-update");
        let p = write(&d, legacy);
        load(Some(&p), false).expect("check-config accepts a pre-detachment file");
        // Typos elsewhere are still caught.
        assert!(toml::from_str::<Config>("version = 1\n[updates]\nrepo = \"x/y\"\n").is_err());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn weather_needs_url_and_entity() {
        let d = tmp("weather");
        let (c, _) = load(Some(&write(&d, "version = 1\n")), false).unwrap();
        assert!(c.weather_config(std::sync::Arc::new(c.ha_auth())).is_none());
        let p = write(
            &d,
            "version = 1\n[home_assistant]\nurl = \"http://192.0.2.10:8123\"\n[weather]\nentity = \"weather.home\"\n",
        );
        let (c, _) = load(Some(&p), false).unwrap();
        let w = c.weather_config(std::sync::Arc::new(c.ha_auth())).unwrap();
        assert!(!w.auth.has_token());
        assert_eq!(w.entity, "weather.home");
        let p = write(
            &d,
            "version = 1\n[home_assistant]\nurl = \"http://192.0.2.10:8123\"\n[weather]\nentity = \"\"\n",
        );
        let c = load(Some(&p), false).unwrap().0;
        assert!(c.weather_config(std::sync::Arc::new(c.ha_auth())).is_none());
        for bad in [
            "[home_assistant]\nurl = \"https://192.0.2.10:8123\"\n",
            "[weather]\nentity = \"sensor.outside\"\n",
        ] {
            let p = write(&d, &format!("version = 1\n{bad}"));
            assert!(load(Some(&p), false).is_err(), "{bad}");
        }
    }

    #[test]
    fn unknown_keys_are_errors() {
        let d = tmp("unknown");
        let p = write(&d, "version = 1\n[audio]\nvolumee = 0.5\n");
        let e = load(Some(&p), false).unwrap_err();
        assert!(e.contains("volumee"), "{e}");
        let p = write(&d, "colour = 1\n");
        assert!(load(Some(&p), false).is_err());
    }

    #[test]
    fn file_wins_over_simulator_overrides_and_paths_resolve() {
        let d = tmp("sim");
        let p = write(
            &d,
            "version = 1\n[audio]\nbackend = \"null\"\n[paths]\nstate_dir = \"state\"\n[satellite]\nallowed = [\"192.0.2.10\"]\n",
        );
        let (c, _) = load(Some(&p), true).unwrap();
        assert_eq!(c.audio.backend, "null");
        assert_eq!(c.audio.capture_channels, 1);
        assert_eq!(c.ui.renderer, "window");
        assert_eq!(c.screen.backlight, "");
        assert_eq!(c.satellite.allowed, vec!["192.0.2.10".to_string()]);
        assert_eq!(PathBuf::from(&c.paths.state_dir), d.join("state"));
        assert!(c.wake_word.model.is_empty());
    }

    #[test]
    fn bad_values_and_versions() {
        let d = tmp("bad");
        for text in [
            "version = 2\n",
            "[audio]\nbackend = \"pulse\"\n",
            "[satellite]\nallowed = [\"not an address\"]\n",
            "[satellite]\nbind = \"nowhere\"\n",
            "[audio]\nvolume = 1.5\n",
            "[screen]\nawake_seconds = -1\n",
            "[screen]\nidle_brightness = -5\n",
        ] {
            let p = write(&d, text);
            assert!(load(Some(&p), false).is_err(), "{text}");
        }
    }

    #[test]
    fn missing_explicit_file_is_an_error() {
        assert!(load(Some(Path::new("/nonexistent/home-companion.toml")), false).is_err());
    }

    #[test]
    fn focus_config_maps_home_states_and_accepts_overrides() {
        let defaults = FocusCfg::default();
        assert!(defaults.ha_entity.is_empty());
        for (raw, expected) in [
            (" bEdTime ", Some(FocusMode::Sleep)),
            ("ON", Some(FocusMode::Sleep)),
            (" Do Not Disturb ", Some(FocusMode::DoNotDisturb)),
            (" work ", Some(FocusMode::DoNotDisturb)),
            ("normal", Some(FocusMode::Off)),
            ("off", Some(FocusMode::Off)),
            ("unavailable", None),
        ] {
            assert_eq!(defaults.map_ha_state(raw), expected, "{raw:?}");
        }
        let config: Config = toml::from_str(r#"
            [quack.focus]
            ha_entity = "input_select.example_focus"
            sleep_states = ["Rest", "Сон"]
        "#).unwrap();
        assert_eq!(config.quack.focus.ha_entity, "input_select.example_focus");
        assert_eq!(config.quack.focus.map_ha_state(" rest "), Some(FocusMode::Sleep));
        assert_eq!(config.quack.focus.map_ha_state(" СОН "), Some(FocusMode::Sleep));
        assert_eq!(config.quack.focus.map_ha_state("sleep"), None);
        assert_eq!(config.quack.focus.map_ha_state("dnd"), Some(FocusMode::DoNotDisturb));
    }

    #[test]
    fn quack_config_defaults_and_overrides() {
        let d = tmp("quack");
        let p = write(
            &d,
            "version = 1\n[paths]\nstate_dir = \"state\"\n[quack]\nenabled = true\nmcp_bind = \"127.0.0.1:8765\"\nyoutube_viewer = \"wpe_tv\"\nha_allowed_entities = [\"light.kitchen\"]\n",
        );
        let (c, _) = load(Some(&p), false).unwrap();
        assert_eq!(c.quack.model, quack_agent::voice::DEFAULT_GEMINI_LIVE_MODEL);
        assert_eq!(c.quack.model, "models/gemini-4-live");
        assert_eq!(c.quack.api_key_env, "GEMINI_API_KEY");
        assert_eq!(c.quack.mcp_bind, "127.0.0.1:8765");
        assert_eq!(c.quack.youtube_viewer, "wpe_tv");
        assert_eq!(
            c.quack.ha_allowed_entities,
            vec!["light.kitchen".to_string()]
        );
        assert_eq!(PathBuf::from(&c.quack.packs_dir), d.join("state/packs"));
        assert!(!c.quack.characters_dir.is_empty());
        assert!(c.quack.archive_dir.is_empty());
        assert!(c.quack.calendar_ics_url.is_empty());

        let def = Config::default();
        assert_eq!(def.quack.youtube_viewer, "native_gstreamer");
        assert_eq!(def.quack.locale.ui_language, "en");
        assert_eq!(def.quack.locale.spoken_languages, vec!["en".to_string()]);
        assert!(def.quack.locale.follow_spoken_language);

        let p_loc = write(
            &d,
            "version = 1\n[quack]\nenabled = true\n[quack.locale]\nui_language = \"he\"\nspoken_languages = [\"en\", \"he\", \"ru\"]\nfollow_spoken_language = true\n",
        );
        let (c_loc, _) = load(Some(&p_loc), false).unwrap();
        assert_eq!(c_loc.quack.locale.ui_language, "he");
        assert_eq!(
            c_loc.quack.locale.spoken_languages,
            vec!["en".to_string(), "he".to_string(), "ru".to_string()]
        );
        let agent_loc = c_loc.quack.locale.to_agent_locale();
        assert_eq!(agent_loc.ui_language, "he");
        assert_eq!(agent_loc.spoken_languages, vec!["en", "he", "ru"]);
    }

    #[test]
    fn retired_sections_and_quack_enable_toggle_are_accepted() {
        let dir = tempfile::tempdir().unwrap();
        for enabled in [true, false] {
            let path = write(
                dir.path(),
                &format!(
                    r#"
                    [satellite]
                    name = "Compatibility Display"
                    allowed = ["192.0.2.0/24", "2001:db8::/32"]
                    [reflexes]
                    enabled = true
                    model_dir = "retired-vosk-model"
                    [brain]
                    enabled = true
                    [quack]
                    enabled = {enabled}
                    companion_enabled = false
                "#
                ),
            );
            let (cfg, _) = load(Some(&path), false).unwrap();
            assert_eq!(cfg.satellite.name, "Compatibility Display");
            assert_eq!(cfg.allowed_nets().unwrap().len(), 2);
            assert!(!cfg.quack.companion_enabled);
            let serialized: toml::Table = toml::from_str(&cfg.to_toml()).unwrap();
            assert!(serialized.get("reflexes").is_none());
            assert!(serialized.get("brain").is_none());
            assert!(serialized["quack"].get("enabled").is_none());
        }
    }

    #[test]
    fn quack_screensaver_config_optional_and_explicit_sources() {
        let d = tmp("screensaver");
        let p_legacy = write(&d, "version = 1\n[quack]\nenabled = true\n");
        let (c_legacy, _) = load(Some(&p_legacy), false).unwrap();
        assert_eq!(
            c_legacy.quack.screensaver,
            quack_agent::screensaver::ScreensaverConfig::default()
        );

        let p_full = write(
            &d,
            r#"
version = 1
[quack]
enabled = true

[quack.screensaver]
enabled = true
idle_seconds = 90
slide_seconds = 30
style = "diptych"
album_mix = "shuffle"
show_clock = false
show_caption = true
cache_budget_mib = 128
respect_sleep_focus = true

[[quack.screensaver.sources]]
type = "icloud_shared_album"
id = "family"
label = "Family"
token = "${IC}"
enabled = true
priority = 10
poll_minutes = 15

[[quack.screensaver.sources]]
type = "local_folder"
id = "local-snaps"
label = "Local Snaps"
path = "/tmp/photos"
enabled = true
priority = 20
"#,
        );
        let (c_full, _) = load(Some(&p_full), false).unwrap();
        let ss = &c_full.quack.screensaver;
        assert!(ss.enabled);
        assert_eq!(ss.idle_seconds, 90);
        assert_eq!(ss.slide_seconds, 30);
        assert_eq!(ss.style, "diptych");
        assert_eq!(ss.album_mix, "shuffle");
        assert!(!ss.show_clock);
        assert!(ss.show_caption);
        assert_eq!(ss.cache_budget_mib, 128);
        assert!(ss.respect_sleep_focus);
        assert_eq!(ss.sources.len(), 2);
        assert_eq!(ss.sources[0].id(), "family");
        assert_eq!(ss.sources[1].id(), "local-snaps");
    }

    #[test]
    fn quack_mcp_non_loopback_requires_allow_ips_or_bearer_token_env() {
        let d = tmp("mcp-auth");

        let p_reject = write(
            &d,
            "version = 1\n[quack]\nenabled = true\nmcp_bind = \"0.0.0.0:8765\"\n",
        );
        let err = load(Some(&p_reject), false).unwrap_err();
        assert!(
            err.contains("non-loopback quack.mcp_bind requires quack.mcp_allow_ips or quack.mcp_bearer_token_env"),
            "unexpected error: {err}"
        );

        let p_allow_ip = write(
            &d,
            "version = 1\n[quack]\nenabled = true\nmcp_bind = \"0.0.0.0:8765\"\nmcp_allow_ips = [\"192.0.2.50\"]\n",
        );
        let (c_ip, _) = load(Some(&p_allow_ip), false).unwrap();
        assert_eq!(c_ip.quack.mcp_allow_ips, vec!["192.0.2.50".to_string()]);

        let p_bearer = write(
            &d,
            "version = 1\n[quack]\nenabled = true\nmcp_bind = \"0.0.0.0:8765\"\nmcp_bearer_token_env = \"QUACK_MCP_TOKEN\"\n",
        );
        let (c_bearer, _) = load(Some(&p_bearer), false).unwrap();
        assert_eq!(c_bearer.quack.mcp_bearer_token_env, "QUACK_MCP_TOKEN");

        let p_bad_ip = write(
            &d,
            "version = 1\n[quack]\nenabled = true\nmcp_allow_ips = [\"not-an-ip\"]\n",
        );
        assert!(load(Some(&p_bad_ip), false).is_err());

        let p_bad_env = write(
            &d,
            "version = 1\n[quack]\nenabled = true\nmcp_bearer_token_env = \"1BAD_ENV\"\n",
        );
        assert!(load(Some(&p_bad_env), false).is_err());
    }

    #[test]
    fn quack_companion_defaults_and_validation() {
        let def = Config::default();
        assert!(def.quack.companion_enabled);
        assert_eq!(def.quack.companion_bind, "0.0.0.0:8080");
        assert!(def.quack.companion_name.is_empty());

        let d = tmp("companion-cfg");
        let p_ok = write(
            &d,
            "version = 1\n[quack]\nenabled = true\ncompanion_enabled = true\ncompanion_bind = \"127.0.0.1:0\"\ncompanion_name = \"Kitchen\"\n",
        );
        let (c_ok, _) = load(Some(&p_ok), false).unwrap();
        assert!(c_ok.quack.companion_enabled);
        assert_eq!(c_ok.quack.companion_bind, "127.0.0.1:0");
        assert_eq!(c_ok.quack.companion_name, "Kitchen");

        // Empty bind disables companion cleanly without error.
        let p_empty = write(
            &d,
            "version = 1\n[quack]\nenabled = true\ncompanion_bind = \"\"\n",
        );
        assert!(load(Some(&p_empty), false).is_ok());

        // Invalid SocketAddr fails when enabled.
        let p_bad_bind = write(
            &d,
            "version = 1\n[quack]\nenabled = true\ncompanion_enabled = true\ncompanion_bind = \"not-a-socket\"\n",
        );
        assert!(load(Some(&p_bad_bind), false).is_err());

        // Control chars in companion_name rejected.
        let p_bad_name = write(
            &d,
            "version = 1\n[quack]\nenabled = true\ncompanion_name = \"Kitchen\\nEvil\"\n",
        );
        assert!(load(Some(&p_bad_name), false).is_err());
    }

    #[test]
    fn quack_room_defaults_empty_and_parses_from_toml() {
        let def = Config::default();
        assert!(def.quack.room.is_empty());

        let d = tmp("quack-room");
        let p = write(
            &d,
            "version = 1\n[quack]\nroom = \"Living Room\"\n",
        );
        let (cfg, _) = load(Some(&p), false).unwrap();
        assert_eq!(cfg.quack.room, "Living Room");
    }

    #[test]
    fn quack_web_search_config_defaults_and_parses_from_toml() {
        let def = Config::default();
        assert!(def.quack.web_search.enabled);
        assert_eq!(
            def.quack.web_search.model,
            quack_agent::DEFAULT_WEB_SEARCH_MODEL
        );
        assert_eq!(def.quack.web_search.api_key_env, "GEMINI_API_KEY");
        assert_eq!(
            def.quack.web_search.timeout_secs,
            quack_agent::DEFAULT_WEB_SEARCH_TIMEOUT_SECS
        );
        assert!(def.quack.web_search.base_url.is_none());
        assert!(!def.quack.web_search.allow_loopback);

        let d = tmp("quack-web-search");
        let p = write(
            &d,
            "version = 1\n[quack.web_search]\nenabled = false\nmodel = \"gemini-3.8-flash\"\ntimeout_secs = 6\n",
        );
        let (cfg, _) = load(Some(&p), false).unwrap();
        assert!(!cfg.quack.web_search.enabled);
        assert_eq!(cfg.quack.web_search.model, "gemini-3.8-flash");
        assert_eq!(cfg.quack.web_search.timeout_secs, 6);
    }

    #[test]
    fn dev_wake_record_defaults_and_parses_from_toml() {
        let def = Config::default();
        assert!(!def.audio.record.enabled);
        assert_eq!(def.audio.record.dir, "/run/quack/dev-wake");
        assert_eq!(def.audio.record.keep, 20);
        assert_eq!(def.audio.record.wake_context_ms, 3000);
        assert!(def.audio.record.false_wake_only);
        assert_eq!(def.audio.record.max_post_wake_ms, 2500);
        assert_eq!(
            def.audio.record.max_total_bytes,
            audio::DEFAULT_RECORDER_MAX_TOTAL_BYTES
        );
        assert!(def.audio.record.enabled_until_unix.is_none());
        assert!(def.audio_config().recorder.is_none());

        let d = tmp("dev-wake-record");
        let p = write(
            &d,
            r#"
version = 1
[audio.record]
enabled = true
false_wake_only = true
max_post_wake_ms = 2000
max_total_bytes = 2097152
enabled_until_unix = 1800000000
"#,
        );
        let (cfg, _) = load(Some(&p), false).unwrap();
        let rec = cfg.audio_config().recorder.expect("recorder enabled");
        assert_eq!(rec.dir, Path::new("/run/quack/dev-wake"));
        assert!(rec.false_wake_only);
        assert_eq!(rec.max_post_wake_ms, 2000);
        assert_eq!(rec.max_total_bytes, 2_097_152);
        assert_eq!(rec.enabled_until_unix, Some(1_800_000_000));
    }

    #[test]
    fn multi_provider_home_config_supports_keel_hk_ha_and_gates_casa_webview() {
        let d = tmp("multi-home-providers");
        let state_dir = d.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();

        // 1. Legacy [home_assistant] config synthesizes HA provider and keeps Casa working.
        let p_legacy = write(
            &d,
            &format!(
                r#"
version = 1
[paths]
state_dir = "{}"
[home_assistant]
url = "http://ha.example:8123"
[web]
enabled = true
"#,
                state_dir.display()
            ),
        );
        let (cfg_legacy, _) = load(Some(&p_legacy), false).unwrap();
        assert!(cfg_legacy.has_enabled_ha_provider());
        assert!(!cfg_legacy.has_enabled_keel_provider());
        assert_eq!(
            cfg_legacy.enabled_ha_url().as_deref(),
            Some("http://ha.example:8123")
        );
        assert_eq!(
            crate::ui::webview::configured_page(&cfg_legacy).as_deref(),
            Ok("http://ha.example:8123/lovelace/0")
        );

        // 2. Keel + future HomeKit + explicitly disabled HA shuts off Casa webview & HA loops
        //    even if a legacy [home_assistant] url remains in the file.
        let p_keel = write(
            &d,
            &format!(
                r#"
version = 1
[paths]
state_dir = "{}"
[home_assistant]
url = "http://ha.example:8123"
[web]
enabled = true

[[home.providers]]
kind = "homekit"
id = "apple-home"
priority = 10
enabled = true

[[home.providers]]
kind = "keel"
id = "homestack-keel"
url = "https://keel.example:7421"
token_env = "QUACK_KEEL_TOKEN"
token_file = "keel-token"
tls_pin_sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
priority = 20
enabled = true

[[home.providers]]
kind = "home_assistant"
id = "ha"
url = "http://ha.example:8123"
priority = 30
enabled = false
"#,
                state_dir.display()
            ),
        );
        let (cfg_keel, _) = load(Some(&p_keel), false).unwrap();
        assert!(cfg_keel.has_enabled_keel_provider());
        assert!(!cfg_keel.has_enabled_ha_provider());
        assert!(cfg_keel.enabled_ha_url().is_none());
        assert!(cfg_keel.ha_host().is_none());
        assert!(
            crate::ui::webview::configured_page(&cfg_keel).is_err(),
            "Keel-only / HA-disabled config must never enable quack-web Casa"
        );
        let eff = cfg_keel.effective_home_providers();
        let ids: Vec<&str> = eff.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["apple-home", "homestack-keel"]);
        assert!(
            eff[1].token_file.ends_with("keel-token") && Path::new(&eff[1].token_file).is_absolute(),
            "relative provider token_file must resolve against config dir: {}",
            eff[1].token_file
        );
    }

    #[test]
    fn wake_chime_defaults_true_even_when_wake_section_omits_it() {
        let d = tempfile::tempdir().unwrap();
        let state_dir = d.path().join("state");
        let p_default = write(
            d.path(),
            &format!(
                "version = 1\n[paths]\nstate_dir = \"{}\"\n[quack.wake]\nsensitivity = \"more\"\n",
                state_dir.display()
            ),
        );
        let (cfg_default, _) = load(Some(&p_default), false).unwrap();
        assert!(
            cfg_default.quack.wake.wake_chime,
            "omitted [quack.wake].wake_chime must default to true"
        );

        let p_off = write(
            d.path(),
            &format!(
                "version = 1\n[paths]\nstate_dir = \"{}\"\n[quack.wake]\nwake_chime = false\n",
                state_dir.display()
            ),
        );
        let (cfg_off, _) = load(Some(&p_off), false).unwrap();
        assert!(!cfg_off.quack.wake.wake_chime);
    }
}
