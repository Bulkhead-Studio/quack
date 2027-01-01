// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Pure-Rust async `sounds.create` Pack pipeline + zero-overflow hot cache + archive re-hydration.
//!
//! Enforces:
//! - 128 MiB total Pack budget: 16 MiB staging cap + 112 MiB installed cap
//!   (including 32 MiB reserved for pinned Packs; LRU eviction of unpinned Packs only).
//! - Compact on-disk Pack format:
//!   - Visuals validated at full >= 1280x800 landscape 16:10-compatible aspect (`1.45..=1.85`)
//!     and stored compactly as JPEG (q82) or WebP so hundreds of Packs fit inside 112 MiB.
//!   - Audio validated for both `OggS` (Opus/Ogg compact container) and `RIFF`/`WAVE` PCM16.
//! - Deduplication / coalescing of identical pending `(subject, qualifier)` jobs.
//! - Approve artwork before starting a recording. Standalone images never create a Pack.
//! - Atomic staging -> installed swap preserving existing working Packs on failure/cancel,
//!   plus crash-recovery staging cleanup on startup.
//! - SQLite FTS5 Pack index (`packs` + `packs_fts`) stays synchronized on install, eviction
//!   (`local_path = NULL`, metadata + `archive_uri` preserved), and archive re-hydration.
//! - Safe ready prompt fenced by `turn_id` and `presentation_id`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ImageFormat, Rgb, RgbImage};
use serde::{Deserialize, Serialize};
pub use crate::security::sha256_hex;
use tokio::sync::broadcast;

mod reviewed;
pub(crate) use reviewed::ReviewedPack;

use crate::decisions::{DecisionChoice, DecisionRequest, DecisionSelector};
use crate::jobs::{JobRegistry, JobStatus};
use crate::pack_index::{PackIndex, PackRecord, multilingual_aliases_for};
use crate::session::SessionManager;
pub use crate::state::VALID_PACK_CATEGORIES;
use crate::state::{
    DEFAULT_SOUND_FOCAL, SoundImage, SoundPackEntry, SoundPackTomlManifest, SoundTake, SoundsCatalog,
    normalize_lang_tag, normalize_portrait_mode, normalize_sound_focal, normalize_subject,
    try_normalize_pack_category as normalize_pack_category,
};
use crate::system2::{System2Request, System2Role, System2Router};

/// Share canonical subjects across live requests and creation jobs before a pack is installed.
pub(crate) fn builtin_sound_subject(raw: &str) -> Option<&'static str> {
    match raw.trim().to_lowercase().as_str() {
        "תרנגול" | "петух" | "петуха" | "rooster" | "cockerel" => Some("rooster"),
        "תרנגול הודו" | "индейка" | "индюк" | "turkey" => Some("turkey"),
        "תרנגולת" | "курица" | "курицы" | "hen" | "chicken" => Some("chicken"),
        "ברווז" | "утка" | "утки" | "duck" => Some("duck"),
        "כלב" | "собака" | "собаки" | "dog" => Some("dog"),
        "חתול" | "חתולה" | "кошка" | "кошки" | "кот" | "кота" | "cat" => Some("cat"),
        "פרה" | "корова" | "коровы" | "cow" => Some("cow"),
        "אריה" | "лев" | "льва" | "lion" => Some("lion"),
        "פיל" | "слон" | "слона" | "elephant" => Some("elephant"),
        "סוס" | "лошадь" | "лошади" | "horse" => Some("horse"),
        "כבשה" | "овца" | "овцы" | "sheep" => Some("sheep"),
        "חזיר" | "свинья" | "свиньи" | "pig" => Some("pig"),
        "צפרדע" | "лягушка" | "лягушки" | "frog" => Some("frog"),
        "ינשוף" | "сова" | "совы" | "owl" => Some("owl"),
        "זאב" | "волк" | "волка" | "wolf" => Some("wolf"),
        "דוב" | "медведь" | "медведя" | "bear" => Some("bear"),
        "קוף" | "обезьяна" | "обезьяны" | "monkey" => Some("monkey"),
        _ => None,
    }
}

pub const TOTAL_BUDGET_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB
pub const STAGING_CAP_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB
pub const INSTALLED_CAP_BYTES: u64 = 112 * 1024 * 1024; // 112 MiB
pub const PINNED_RESERVE_BYTES: u64 = 32 * 1024 * 1024; // 32 MiB reserved for pinned Packs

pub const MIN_VISUAL_WIDTH: u32 = 1280;
pub const MIN_VISUAL_HEIGHT: u32 = 800;
pub const MIN_ASPECT_RATIO: f64 = 1.45;
pub const MAX_ASPECT_RATIO: f64 = 1.85;
pub const THUMB_WIDTH: u32 = 320;
pub const THUMB_HEIGHT: u32 = 200;
/// Hard Nest-Hub-grade SFX ceiling (5.8 s tolerance for 5.5 s mastered target + framing).
pub const MAX_SFX_DURATION_MS: u64 = 5_800;

/// Configurable storage budget (defaults to 128 MiB = 16 MiB staging + 112 MiB installed).
#[derive(Debug, Clone, Copy)]
pub struct PackBudget {
    pub staging_cap_bytes: u64,
    pub installed_cap_bytes: u64,
    pub pinned_reserve_bytes: u64,
}

impl Default for PackBudget {
    fn default() -> Self {
        Self {
            staging_cap_bytes: STAGING_CAP_BYTES,
            installed_cap_bytes: INSTALLED_CAP_BYTES,
            pinned_reserve_bytes: PINNED_RESERVE_BYTES,
        }
    }
}

/// Fetched or generated visual payload.
#[derive(Debug, Clone)]
pub struct VisualAsset {
    pub bytes: Vec<u8>,
    pub extension: String, // "jpg", "webp", "png"
    pub generated: bool,
    pub provenance: String,
}

/// A reviewed, generated 1280×800 JPEG held only by its caller. No pack or cache write.
/// The provider label contains a model identifier, never a URL, prompt or request ID.
#[derive(Clone)]
pub struct GeneratedImage {
    pub bytes: Vec<u8>,
    pub mime_type: &'static str,
    pub width: u32,
    pub height: u32,
    pub provenance: String,
}

impl std::fmt::Debug for GeneratedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeneratedImage")
            .field("byte_count", &self.bytes.len())
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// Fetched or generated audio payload (WAV PCM16 or Ogg/Opus).
#[derive(Debug, Clone)]
pub struct AudioAsset {
    pub bytes: Vec<u8>,
    pub generated: bool,
    pub provenance: String,
}

/// Structured media fetch plan produced by System 2 (`System2Role::SoundAuthor`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SoundAuthorPlan {
    #[serde(default)]
    pub canonical_id: String,
    #[serde(default)]
    pub is_fictional: bool,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub duration_secs: Option<f32>,
    #[serde(default)]
    pub visual_query: String,
    #[serde(default)]
    pub visual_prompt: String,
    #[serde(default)]
    pub audio_query: String,
    #[serde(default)]
    pub audio_prompt: String,
    #[serde(default)]
    pub portrait_mode: String,
    #[serde(default)]
    pub variant_label: String,
    #[serde(default)]
    pub titles: BTreeMap<String, String>,
    #[serde(default)]
    pub aliases: BTreeMap<String, Vec<String>>,
}

/// Optional fetch guidance supplied by System 2 Sound Author to media providers.
#[derive(Debug, Clone, Default)]
pub struct MediaFetchHint {
    pub search_query: Option<String>,
    pub generation_prompt: Option<String>,
    pub prefer_generated: bool,
    /// A standalone picture may never be satisfied by search or a stock photo.
    pub require_generated: bool,
    /// Transient Canvas web photo lookup (never persisted to Sound Packs).
    pub web_photo_search: bool,
    /// Optional non-personal reference image bytes for live conversational image remixing.
    pub reference_image_bytes: Option<Vec<u8>>,
    /// Target Nest-grade SFX duration in seconds (`1.95..=5.2`).
    pub target_duration_secs: Option<f32>,
    /// Household names / room labels stripped before cloud prompt egress.
    pub blocked_pii_names: Vec<String>,
}

/// Pluggable async visual provider (licensed photos or cloud image generation).
/// Only confirmed payment failures map to `SoundCreateFailure::VisualCreditsDepleted.code()`.
/// No free-form body or error text can opt a job into local artwork reuse.
#[async_trait]
pub trait VisualProvider: Send + Sync {
    /// Reload credential-backed routes while preserving pins and unrelated cooldowns.
    fn reload_visual_config(&self) {}

    /// True only if a recorded billing failure blocks every approved visual path.
    fn credits_paused(&self) -> bool {
        false
    }

    /// Avoid optional planning and paid delivery decisions during a known outage.
    fn planning_paused(&self) -> bool {
        self.credits_paused()
    }

    /// Only a provider with a separate approval step can serve image-only requests.
    /// Stock searches, bare HTTP clients and local fixtures have no such capability.
    async fn fetch_generated_visual(
        &self,
        _prompt: &str,
        _blocked_pii_names: &[String],
        _cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<VisualAsset, String> {
        Err(SoundCreateFailure::VisualUnconfigured.code().into())
    }

    /// Transient Canvas family-safe web photo lookup (Openverse -> Wikimedia -> iNaturalist
    /// -> optional Pexels -> optional critic-gated Brave). Never writes to Sound Packs.
    async fn fetch_web_photo(
        &self,
        _query: &str,
        _blocked_pii_names: &[String],
        _cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<crate::cloud_media::WebPhotoAsset, crate::cloud_media::WebPhotoFailure> {
        Err(crate::cloud_media::WebPhotoFailure::SearchMiss(
            SoundCreateFailure::VisualUnconfigured,
        ))
    }

    async fn fetch_visual(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<VisualAsset, String>;

    /// Chains use this to avoid starting another attempt after the owning job is cancelled.
    async fn fetch_visual_for_job(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<VisualAsset, String> {
        if cancelled() {
            return Err("cancelled".into());
        }
        self.fetch_visual(subject, qualifier).await
    }

    /// System 2 planned fetch hook (search query, generation prompt, real-vs-fictional preference).
    async fn fetch_visual_planned(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        _hint: &MediaFetchHint,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<VisualAsset, String> {
        self.fetch_visual_for_job(subject, qualifier, cancelled).await
    }
}

/// Pluggable async audio provider (field recordings or cloud SFX generation).
#[async_trait]
pub trait AudioProvider: Send + Sync {
    async fn fetch_audio(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<AudioAsset, String>;

    /// Chains use this to avoid starting another attempt after the owning job is cancelled.
    async fn fetch_audio_for_job(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<AudioAsset, String> {
        if cancelled() {
            return Err("cancelled".into());
        }
        self.fetch_audio(subject, qualifier).await
    }

    /// System 2 planned fetch hook (search query, generation prompt, real-vs-fictional preference).
    async fn fetch_audio_planned(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        _hint: &MediaFetchHint,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<AudioAsset, String> {
        self.fetch_audio_for_job(subject, qualifier, cancelled).await
    }

    /// Optional provider-readiness diagnostic surfaced when audio retrieval fails
    /// (e.g., listing configured providers and missing optional SFX credentials).
    fn readiness_diagnostics(&self) -> Option<String> {
        None
    }
}

/// Deterministic local fixture visual provider (generates a valid 1280x800 image in memory).
pub struct FixtureVisualProvider {
    pub width: u32,
    pub height: u32,
    pub generated: bool,
}

impl Default for FixtureVisualProvider {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 800,
            generated: true,
        }
    }
}

#[async_trait]
impl VisualProvider for FixtureVisualProvider {
    async fn fetch_visual(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<VisualAsset, String> {
        let bytes = encode_solid_jpeg(self.width, self.height, [14, 16, 22], 82)?;
        let label = match qualifier {
            Some(q) if !q.is_empty() => format!("{subject} ({q})"),
            _ => subject.to_string(),
        };
        Ok(VisualAsset {
            bytes,
            extension: "jpg".into(),
            generated: self.generated,
            provenance: format!("fixture-visual:{label}"),
        })
    }
}

/// Deterministic local fixture audio provider (generates valid silent/low-tone 16kHz PCM16 WAV).
pub struct FixtureAudioProvider {
    pub sample_rate: u32,
    pub duration_ms: u32,
    pub generated: bool,
}

impl Default for FixtureAudioProvider {
    fn default() -> Self {
        Self {
            sample_rate: 16_000,
            duration_ms: 400,
            generated: true,
        }
    }
}

#[async_trait]
impl AudioProvider for FixtureAudioProvider {
    async fn fetch_audio(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<AudioAsset, String> {
        let sample_count = (self.sample_rate as u64 * self.duration_ms as u64 / 1000) as usize;
        let mut pcm = Vec::with_capacity(sample_count);
        for i in 0..sample_count {
            let t = i as f32 / self.sample_rate as f32;
            let sample = ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 4000.0) as i16;
            pcm.push(sample);
        }
        let bytes = encode_pcm16_wav(&pcm, self.sample_rate, 1);
        let label = match qualifier {
            Some(q) if !q.is_empty() => format!("{subject} ({q})"),
            _ => subject.to_string(),
        };
        Ok(AudioAsset {
            bytes,
            generated: self.generated,
            provenance: format!("fixture-audio:{label}"),
        })
    }
}

/// Bounded HTTP provider ready for licensed media or cloud image/SFX endpoints.
pub struct BoundedHttpProvider {
    client: reqwest::Client,
    visual_endpoint: String,
    audio_endpoint: String,
    max_bytes: usize,
}

impl BoundedHttpProvider {
    pub fn new(
        visual_endpoint: impl Into<String>,
        audio_endpoint: impl Into<String>,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<Self, String> {
        let allow_local_http = cfg!(test);
        let policy = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 3 {
                return attempt.error("too many HTTP redirects");
            }
            let ssrf = crate::security::SsrfPolicy {
                scheme: if allow_local_http {
                    crate::security::HttpSchemePolicy::HttpAndHttps
                } else {
                    crate::security::HttpSchemePolicy::HttpsOnly
                },
                allow_loopback: allow_local_http,
                allow_private_lan: false,
                allow_cgnat: false,
                allow_query_or_fragment: true,
                block_local_tld: !allow_local_http,
                block_internal_tld: !allow_local_http,
                block_env_placeholders: false,
            };
            if let Err(err) = crate::security::validate_parsed_ssrf_url(attempt.url(), ssrf) {
                return attempt.error(err.to_string());
            }
            attempt.follow()
        });
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(policy)
            .build()
            .map_err(|e| format!("http client init: {e}"))?;
        Ok(Self {
            client,
            visual_endpoint: visual_endpoint.into(),
            audio_endpoint: audio_endpoint.into(),
            max_bytes,
        })
    }
}

async fn read_bounded_http_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length()
        && len as usize > max_bytes
    {
        return Err(format!("{label} exceeds max_bytes ({max_bytes})"));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("{label} body error: {}", e.without_url()))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("{label} exceeds max_bytes ({max_bytes})"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

#[async_trait]
impl VisualProvider for BoundedHttpProvider {
    async fn fetch_visual(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<VisualAsset, String> {
        let resp = self
            .client
            .get(&self.visual_endpoint)
            .query(&[("subject", subject), ("qualifier", qualifier.unwrap_or(""))])
            .send()
            .await
            .map_err(|e| format!("visual http error: {}", e.without_url()))?;
        if !resp.status().is_success() {
            if resp.status() == reqwest::StatusCode::PAYMENT_REQUIRED {
                return Err(SoundCreateFailure::VisualCreditsDepleted.code().into());
            }
            return Err(format!("visual http status {}", resp.status()));
        }
        let bytes = read_bounded_http_bytes(resp, self.max_bytes, "visual").await?;
        Ok(VisualAsset {
            bytes,
            extension: "jpg".into(),
            generated: true,
            provenance: self.visual_endpoint.clone(),
        })
    }
}

#[async_trait]
impl AudioProvider for BoundedHttpProvider {
    async fn fetch_audio(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<AudioAsset, String> {
        let resp = self
            .client
            .get(&self.audio_endpoint)
            .query(&[("subject", subject), ("qualifier", qualifier.unwrap_or(""))])
            .send()
            .await
            .map_err(|e| format!("audio http error: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("audio http status {}", resp.status()));
        }
        let bytes = read_bounded_http_bytes(resp, self.max_bytes, "audio").await?;
        Ok(AudioAsset {
            bytes,
            generated: true,
            provenance: self.audio_endpoint.clone(),
        })
    }
}

/// On-disk Pack manifest schema verified during staging validation and archive re-hydration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackManifest {
    pub schema_version: u32,
    pub id: String,
    pub subject: String,
    pub title: String,
    pub qualifier: Option<String>,
    pub generated: bool,
    pub pinned: bool,
    pub visual_file: String,
    #[serde(default)]
    pub thumb_file: Option<String>,
    pub audio_file: String,
    #[serde(default = "default_visual_format")]
    pub visual_format: String,
    #[serde(default = "default_audio_format")]
    pub audio_format: String,
    pub visual_sha256: String,
    #[serde(default)]
    pub thumb_sha256: Option<String>,
    #[serde(default)]
    pub thumb_bytes: u64,
    pub audio_sha256: String,
    pub width: u32,
    pub height: u32,
    pub sample_rate: u32,
    pub channels: u16,
    pub duration_ms: u64,
    pub provenance_visual: String,
    pub provenance_audio: String,
    pub total_bytes: u64,
    pub last_used_unix: u64,
}

fn default_visual_format() -> String {
    "jpeg".to_string()
}

fn default_audio_format() -> String {
    "wav".to_string()
}

/// Ready notification fenced by `turn_id` and `presentation_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadyPromptDecision {
    SurfacePrompt,
    BackgroundInstalledFenced,
    BackgroundInstalledQuiet,
}

/// Reject abstract or non-sound-making subjects (digits, numbers, letters, colors, shapes,
/// calendar units, concepts) from `sounds.create` and auto-creation on `sounds.play`.
/// Returns `(reason_code, optional_likely_confusion_pack_id)` so high-frequency ASR slips
/// such as Hebrew `"איך עושה פרה"` -> `"איך עושה ספרה"` ("digit") surface `"cow"` cleanly
/// instead of generating a nonsensical Sound Pack.
pub fn non_sound_subject_hint(
    subject: &str,
    lang: Option<&str>,
) -> Option<(&'static str, Option<&'static str>)> {
    let raw: String = subject
        .trim()
        .to_lowercase()
        .chars()
        .filter(|ch| !('\u{0591}'..='\u{05C7}').contains(ch))
        .collect();
    let trimmed = raw
        .trim_matches(|c: char| !c.is_alphanumeric() && !c.is_whitespace())
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if trimmed.is_empty() {
        return None;
    }
    let core = trimmed
        .strip_prefix("a ")
        .or_else(|| trimmed.strip_prefix("an "))
        .or_else(|| trimmed.strip_prefix("the "))
        .unwrap_or(trimmed.as_str());
    let is_numeric_token = |tok: &str| -> bool {
        !tok.is_empty() && tok.chars().all(|c| c.is_numeric())
    };
    let is_number_word = |tok: &str| -> bool {
        matches!(
            tok,
            "zero"
                | "one"
                | "two"
                | "three"
                | "four"
                | "five"
                | "six"
                | "seven"
                | "eight"
                | "nine"
                | "ten"
                | "eleven"
                | "twelve"
                | "אפס"
                | "אחת"
                | "אחד"
                | "שתיים"
                | "שניים"
                | "שלוש"
                | "ארבע"
                | "חמש"
                | "שש"
                | "שבע"
                | "שמונה"
                | "תשע"
                | "עשר"
                | "ноль"
                | "один"
                | "два"
                | "три"
                | "четыре"
                | "пять"
                | "шесть"
                | "семь"
                | "восемь"
                | "девять"
                | "десять"
        )
    };
    if is_numeric_token(core) {
        return Some(("non_sound_abstract_number", None));
    }
    let is_he = lang.is_some_and(|l| l.eq_ignore_ascii_case("he"));
    let tokens: Vec<&str> = core.split_whitespace().collect();
    if tokens.len() == 2
        && (is_numeric_token(tokens[1]) || is_number_word(tokens[1]))
        && matches!(
            tokens[0],
            "digit"
                | "numeral"
                | "number"
                | "integer"
                | "ספרה"
                | "הספרה"
                | "מספר"
                | "המספר"
                | "цифра"
                | "число"
        )
    {
        return Some(("non_sound_abstract_number", None));
    }
    match core {
        "digit" | "digits" | "numeral" | "numerals" | "ספרה" | "ספרות" | "הספרה" => {
            let cow_hint = (is_he || !core.is_ascii()).then_some("cow");
            Some(("non_sound_abstract_number", cow_hint))
        }
        "teddy bear"
        | "teddy"
        | "teddybear"
        | "stuffed bear"
        | "plush bear"
        | "דובי"
        | "הדובי"
        | "דובון"
        | "плюшевый мишка"
        | "плюшевый медведь"
        | "мишка плюшевый" => Some(("non_sound_plush_toy", Some("bear"))),
        "doll"
        | "dolls"
        | "plush"
        | "plushie"
        | "plushies"
        | "stuffed animal"
        | "stuffed toy"
        | "toy"
        | "toys"
        | "action figure"
        | "בובה"
        | "בובות"
        | "צעצוע"
        | "צעצועים"
        | "кукла"
        | "куклы"
        | "игрушка"
        | "игрушки"
        | "мягкая игрушка" => Some(("non_sound_abstract_toy", None)),
        "number" | "numbers" | "integer" | "zero" | "one" | "two" | "three" | "four" | "five"
        | "six" | "seven" | "eight" | "nine" | "ten" | "מספר" | "מספרים" | "המספר" | "цифра"
        | "цифры" | "число" | "числа" => Some(("non_sound_abstract_number", None)),
        "letter" | "letters" | "alphabet" | "word" | "words" | "sentence" | "text" | "אות"
        | "אותיות" | "מילה" | "מילים" | "буква" | "буквы" | "алфавит" | "слово" | "слова" => {
            Some(("non_sound_abstract_text", None))
        }
        "color" | "colors" | "colour" | "colours" | "red" | "blue" | "green" | "yellow"
        | "purple" | "orange" | "pink" | "black" | "white" | "shape" | "shapes" | "circle"
        | "square" | "rectangle" | "math" | "mathematics" | "idea" | "thought"
        | "feeling" | "emotion" | "dream" | "memory" | "time" | "date" | "day" | "week"
        | "month" | "year" | "צבע" | "צבעים" | "צורה" | "צורות" | "חשבון" | "רעיון"
        | "רגש" | "זמן" | "цвет" | "цвета" | "форма" | "формы" | "идея" | "мысль" | "время" => {
            Some(("non_sound_abstract_concept", None))
        }
        _ => None,
    }
}

/// Status of a `sounds.create` job.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreateJobState {
    Pending,
    Installed,
    Failed,
    Cancelled,
}

/// Stable, zero-PII reasons shared by `sounds.create`, JobRegistry and voice.
/// Only `VisualCreditsDepleted` permits trying already-installed artwork.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoundCreateFailure {
    VisualCreditsDepleted,
    VisualQuotaExceeded,
    VisualUnconfigured,
    VisualBusy,
    VisualUnavailable,
    VisualRejected,
    PolicyBlocked,
    AudioUnavailable,
    AudioNotFound,
    AudioDecodeFailed,
    AudioSpeechDetected,
    AudioReviewUnavailable,
    AudioAndVisualUnavailable,
    TimedOut,
    RateLimited,
    NetworkError,
    ChecksumMismatch,
    StorageLimit,
    InstallFailed,
    Cancelled,
}

impl SoundCreateFailure {
    /// Decode an exact registry reason without interpreting arbitrary provider prose.
    pub fn from_job_error(raw: &str) -> Option<Self> {
        use serde::de::value::{Error, StrDeserializer};
        Self::deserialize(StrDeserializer::<Error>::new(raw)).ok()
    }

    /// Exact value published as `JobRecord.error` on the existing job event channel.
    pub const fn code(self) -> &'static str {
        match self {
            Self::VisualCreditsDepleted => "visual_credits_depleted",
            Self::VisualQuotaExceeded => "visual_quota_exceeded",
            Self::VisualUnconfigured => "visual_unconfigured",
            Self::VisualBusy => "visual_busy",
            Self::VisualUnavailable => "visual_unavailable",
            Self::VisualRejected => "visual_rejected",
            Self::PolicyBlocked => "policy_blocked",
            Self::AudioUnavailable => "audio_unavailable",
            Self::AudioNotFound => "audio_not_found",
            Self::AudioDecodeFailed => "audio_decode_failed",
            Self::AudioSpeechDetected => "audio_speech_detected",
            Self::AudioReviewUnavailable => "audio_review_unavailable",
            Self::AudioAndVisualUnavailable => "audio_and_visual_unavailable",
            Self::TimedOut => "timed_out",
            Self::RateLimited => "rate_limited",
            Self::NetworkError => "network_error",
            Self::ChecksumMismatch => "checksum_mismatch",
            Self::StorageLimit => "storage_limit",
            Self::InstallFailed => "install_failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// A later user-requested retry may succeed without a configuration or billing change.
    pub const fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::VisualBusy | Self::TimedOut | Self::RateLimited | Self::NetworkError
        )
    }

    /// Only exact visual codes cross the provider boundary. Never interpret echoed prose.
    pub(crate) fn visual(error: &str) -> Self {
        use SoundCreateFailure::*;
        match Self::from_job_error(error) {
            Some(
                reason @ (VisualCreditsDepleted
                | VisualQuotaExceeded
                | VisualUnconfigured
                | VisualBusy
                | VisualRejected
                | PolicyBlocked
                | TimedOut
                | RateLimited
                | NetworkError
                | Cancelled),
            ) => reason,
            _ => VisualUnavailable,
        }
    }

    pub(crate) fn audio(error: &str) -> Self {
        if let Some(
            reason @ (Self::AudioNotFound
            | Self::AudioDecodeFailed
            | Self::AudioSpeechDetected
            | Self::AudioReviewUnavailable
            | Self::TimedOut
            | Self::RateLimited
            | Self::PolicyBlocked
            | Self::NetworkError),
        ) = Self::from_job_error(error)
        {
            return reason;
        }
        let lower = error.to_ascii_lowercase();
        let mentions = |words: &[&str]| words.iter().any(|word| lower.contains(word));
        if mentions(&["family safety", "policy", "blocked"]) {
            Self::PolicyBlocked
        } else if mentions(&["timeout", "timed out"]) {
            Self::TimedOut
        } else if mentions(&["429", "rate limit", "quota"]) {
            Self::RateLimited
        } else if mentions(&[
            "no free recording",
            "no matching",
            "no results",
            "not found",
            "404",
        ]) {
            Self::AudioNotFound
        } else if mentions(&["decode", "ffmpeg", "mp3", "ogg", "wav"]) {
            Self::AudioDecodeFailed
        } else if mentions(&["connect", "dns", "network", "http"]) {
            Self::NetworkError
        } else {
            Self::AudioUnavailable
        }
    }
}

// Remaining fallible operations are local staging, integrity and publication.
// Filesystem, codec and database errors can contain paths or manifest fields.
impl From<String> for SoundCreateFailure {
    fn from(error: String) -> Self {
        if error.contains("checksum") {
            Self::ChecksumMismatch
        } else if error.contains("budget") || error.contains("cap exceeded") {
            Self::StorageLimit
        } else {
            Self::InstallFailed
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateJobRecord {
    pub job_id: String,
    pub dedupe_key: String,
    pub subject: String,
    pub qualifier: Option<String>,
    pub origin_turn_id: u64,
    pub origin_presentation_id: u64,
    pub state: CreateJobState,
    pub pack_id: Option<String>,
    pub ready_decision: Option<ReadyPromptDecision>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_code: Option<SoundCreateFailure>,
    #[serde(default)]
    pub reused_visual: bool,
    pub created_at: DateTime<Utc>,
}

/// In-process terminal outcome counts, independent of the initial tool receipt
/// and of whether a completed job has been dismissed from the display.
#[derive(Default, Serialize)]
pub struct SoundCreationStats {
    pub pending: u64,
    pub installed: u64,
    pub reused_visual: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub failures: BTreeMap<&'static str, u64>,
    pub visual_credits_paused: bool,
}

/// Validated WAV audio metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavInfo {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub data_bytes: usize,
    pub duration_ms: u64,
}

/// Validated audio metadata supporting both WAV PCM16 and compact Ogg/Opus containers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioInfo {
    pub format: String, // "wav" | "opus" | "ogg"
    pub extension: String, // "wav" | "ogg"
    pub sample_rate: u32,
    pub channels: u16,
    pub duration_ms: u64,
}

/// Typed notification emitted when a background `sounds.create` job installs a Pack.
/// Bridge Integration consumes this at a safe audio boundary to announce readiness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackReadyEvent {
    pub pack_id: String,
    pub subject: String,
    pub title: String,
    #[serde(default)]
    pub titles: BTreeMap<String, String>,
    pub lang: String,
    #[serde(default)]
    pub is_new_take: bool,
}

impl PackReadyEvent {
    pub fn title_for_lang(&self, lang: &str) -> String {
        let base = normalize_lang_tag(lang);
        if let Some(t) = self.titles.get(&base).filter(|s| !s.trim().is_empty()) {
            return t.trim().to_string();
        }
        if let Some(t) = self.titles.get("en").filter(|s| !s.trim().is_empty()) {
            return t.trim().to_string();
        }
        self.title.clone()
    }

    /// Natural localized ready announcement (`"Hey, the [X] sound is ready!"`).
    pub fn announcement(&self, lang: &str) -> String {
        let base = normalize_lang_tag(lang);
        let name = self.title_for_lang(&base);
        match base.as_str() {
            "he" => format!("היי, הצליל של {name} מוכן!"),
            "ru" => format!("Эй, звук «{name}» готов!"),
            _ => format!("Hey, the {} sound is ready!", name.to_lowercase()),
        }
    }
}

/// Optional completion preference for a Sounds Pack job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReadyPreference {
    #[default]
    Default,
    WhenConvenient,
    Quiet,
}

struct InstalledPack {
    manifest: PackManifest,
    titles: BTreeMap<String, String>,
    ready_decision: ReadyPromptDecision,
    reused_visual: bool,
}

struct ReusableVisual {
    pack: SoundPackEntry,
    prior: SoundPackTomlManifest,
    doc: toml::Table,
    thumb: Vec<u8>,
    digest: String,
}

struct PendingCreate {
    job_id: String,
    ready_preference: ReadyPreference,
}

/// Optional localized metadata and take-append options for `sounds.create`.
#[derive(Debug, Clone, Default)]
pub struct CreatePackMetadata {
    pub titles: BTreeMap<String, String>,
    pub aliases: BTreeMap<String, Vec<String>>,
    pub lang: Option<String>,
    pub spoken_languages: Vec<String>,
    pub add_take: bool,
    pub ready_preference: ReadyPreference,
}

/// Pure-Rust async Pack creation, LRU cache, and archive re-hydration manager.
pub struct SoundsPipeline {
    root_dir: PathBuf,
    /// Pinned directory descriptor for `root_dir` (`O_DIRECTORY | O_CLOEXEC`) opened once at startup
    /// so all non-personal visual reads, remix writes, rollbacks, and pin updates stay anchored to
    /// the original directory inode without re-resolving root pathnames.
    root_dir_fd: Arc<crate::policy::ContainedDir>,
    archive_dir: Option<PathBuf>,
    budget: PackBudget,
    visual_provider: Arc<dyn VisualProvider>,
    audio_provider: Arc<dyn AudioProvider>,
    decisions: Option<Arc<DecisionSelector>>,
    system2: Option<Arc<System2Router>>,
    catalog: Arc<SoundsCatalog>,
    pack_index: Arc<PackIndex>,
    sessions: Arc<SessionManager>,
    job_registry: Arc<JobRegistry>,
    jobs: Arc<Mutex<HashMap<String, CreateJobRecord>>>,
    pending_by_key: Arc<Mutex<HashMap<String, PendingCreate>>>,
    ready_tx: broadcast::Sender<PackReadyEvent>,
    pending_ready: Arc<Mutex<VecDeque<PackReadyEvent>>>,
    /// Shared per-pipeline lock serializing ALL `pack.toml` mutations (`remix_pack_visual`,
    /// `set_pinned`) so concurrent remixes and pin toggles can never clobber each other.
    pack_manifest_lock: Arc<Mutex<()>>,
    publication_lock: tokio::sync::Mutex<()>,
}

impl SoundsPipeline {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        root_dir: impl Into<PathBuf>,
        archive_dir: Option<PathBuf>,
        budget: PackBudget,
        visual_provider: Arc<dyn VisualProvider>,
        audio_provider: Arc<dyn AudioProvider>,
        catalog: Arc<SoundsCatalog>,
        pack_index: Arc<PackIndex>,
        sessions: Arc<SessionManager>,
        job_registry: Arc<JobRegistry>,
    ) -> Result<Self, String> {
        let root_dir = root_dir.into();
        std::fs::create_dir_all(&root_dir)
            .map_err(|e| format!("create packs root dir: {e}"))?;
        let root_dir_fd = Arc::new(crate::policy::ContainedDir::open_root(&root_dir)?);
        std::fs::create_dir_all(root_dir.join(".staging"))
            .map_err(|e| format!("create staging dir: {e}"))?;
        if let Some(ref adir) = archive_dir {
            std::fs::create_dir_all(adir).map_err(|e| format!("create archive dir: {e}"))?;
        }
        let (ready_tx, _) = broadcast::channel(32);
        let pipeline = Self {
            root_dir,
            root_dir_fd,
            archive_dir,
            budget,
            visual_provider,
            audio_provider,
            decisions: None,
            system2: None,
            catalog,
            pack_index,
            sessions,
            job_registry,
            jobs: Arc::new(Mutex::new(HashMap::new())),
            pending_by_key: Arc::new(Mutex::new(HashMap::new())),
            ready_tx,
            pending_ready: Arc::new(Mutex::new(VecDeque::new())),
            pack_manifest_lock: Arc::new(Mutex::new(())),
            publication_lock: tokio::sync::Mutex::new(()),
        };
        // Crash recovery: discard any orphaned staging directories left from prior crashes.
        let _ = pipeline.recover_staging();
        Ok(pipeline)
    }

    pub fn with_decisions(mut self, decisions: Option<Arc<DecisionSelector>>) -> Self {
        self.decisions = decisions;
        self
    }

    pub fn with_system2(mut self, system2: Option<Arc<System2Router>>) -> Self {
        self.system2 = system2;
        self
    }

    /// Explicit audio-provider readiness summary (configured chain + missing recommended keys).
    pub fn audio_provider_readiness(&self) -> Option<String> {
        self.audio_provider.readiness_diagnostics()
    }

    async fn plan_with_system2(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        lang: Option<&str>,
        spoken_languages: &[String],
    ) -> Option<SoundAuthorPlan> {
        let router = self.system2.as_ref()?;
        let mut langs: Vec<String> = vec!["en".into(), "he".into(), "ru".into()];
        for raw in spoken_languages {
            let tag = normalize_lang_tag(raw);
            if !tag.is_empty() && !langs.contains(&tag) {
                langs.push(tag);
            }
        }
        if let Some(tag) = lang.map(normalize_lang_tag).filter(|s| !s.is_empty())
            && !langs.contains(&tag)
        {
            langs.push(tag);
        }
        let langs_csv = langs.join(", ");
        let qual_line = qualifier
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(|q| format!("\nQualifier: {q}"))
            .unwrap_or_default();
        let prompt = format!(
            "Plan a family-friendly Sound Pack for a smart countertop display (1280x800 landscape AND 800x1280 portrait).\n\
             Subject: {subject}{qual_line}\n\
             (The subject may be in any language.)\n\
             Return strictly valid JSON with:\n\
             - canonical_id: concise lowercase English ASCII snake_case id (e.g. 'tuba', 'capybara', 'dragon')\n\
             - is_fictional: true if mythical/sci-fi/fictional/impossible scene, false if real-world animal/instrument/vehicle/nature\n\
             - category: one of ['animals', 'vehicles', 'instruments', 'nature', 'everyday', 'fantasy', 'scenes']\n\
             - tags: 2-5 concise lowercase English semantic search tags (include broad parent noun like 'truck', 'cat', 'dog', 'guitar', 'farm', 'emergency' when applicable so the voice model can discover siblings via FTS5)\n\
             - duration_secs: unified Nest-style sound bite length in seconds between 2.4 and 5.0 (e.g. 2.8 for bark/meow/hammer, 3.8 for tractor/truck/train, 4.6 for guitar/piano/instrument riff)\n\
             - visual_query: ALWAYS IN ENGLISH, clean 3-5 word Wikimedia/photo search query of ONE whole intact standalone subject (NO people/players/disassembled parts/diagrams/engravings/logos/drawings/white background)\n\
             - visual_prompt: ALWAYS IN ENGLISH, single unbroken edge-to-edge full-bleed photorealistic editorial wildlife and nature widescreen 16:10 photograph with NO black letterbox bars, NO split panels, and NO vertical seam lines (for clearly mythical/fantasy subjects like dragons, unicorns, aliens, or whimsical scenes, use rich cinematic fantasy illustration — NEVER black-and-white engraving, labeled diagram, or white studio cutout). Centered dual-orientation composition: frame ONE whole intact healthy subject in its natural upright orientation (musical instruments standing upright naturally with bell/keys clearly visible, never upside-down) centered in the middle of the frame with generous continuous seamless real-world background extending smoothly across both the left and right sides (indoor concert hall/room for instruments, workshop/home for household tools, natural habitat for animals) with warm natural lighting and shallow depth of field, so both landscape and center-cropped portrait keep the whole subject intact without chopping. Never mention numeric pixel percentages or crop zones in the prompt. Immediately recognizable at a single glance, no bystanders/players (unless the subject itself is a person), no disassembled parts, no text or watermarks.\n\
             - audio_query: ALWAYS IN ENGLISH, clean 2-3 word authentic field-recording search query using the core acoustic animal/object noun plus its sound (e.g. 'dog bark' for any dog breed, 'horse neigh' for 'neigh', 'car engine' for 'engine'; no breed adjectives, no speech, no human voice imitation, no music unless musical instrument)\n\
             - audio_prompt: ALWAYS IN ENGLISH, concise realistic close-up foreground sound-effect generation prompt describing the concrete unmistakable physical acoustic sound (for subtle animals, specify exact non-human chirps, clicks, whistles, purrs, or calls — never human speech, human voice, or throat imitation) with minimal background noise\n\
             - portrait_mode: 'cover' when the subject fits cleanly in the center of the frame for both landscape and portrait (default for generated centered shots and animals/upright instruments), or 'matte' only for ultra-wide side-profile scenes (full side-view airplane, train, grand piano, whale)\n\
             - variant_label: short 1-3 word English breed, species, or specific subtype ONLY when more specific than the general subject (e.g. 'Golden Retriever', 'Bengal Cat', 'Barn Owl', 'Grand Piano', 'Electric Guitar'), or empty string '' if generic\n\
             - titles: localized display titles for {langs_csv}\n\
             - aliases: exact-subject spoken aliases for {langs_csv} (never generic cross-species terms)"
        );
        let mut title_props = serde_json::Map::new();
        let mut alias_props = serde_json::Map::new();
        for l in &langs {
            title_props.insert(l.clone(), serde_json::json!({ "type": "STRING" }));
            alias_props.insert(
                l.clone(),
                serde_json::json!({ "type": "ARRAY", "items": { "type": "STRING" } }),
            );
        }
        let schema = serde_json::json!({
            "type": "OBJECT",
            "properties": {
                "canonical_id": { "type": "STRING" },
                "is_fictional": { "type": "BOOLEAN" },
                "category": {
                    "type": "STRING",
                    "enum": ["animals", "vehicles", "instruments", "nature", "everyday", "fantasy", "scenes"]
                },
                "tags": { "type": "ARRAY", "items": { "type": "STRING" } },
                "duration_secs": { "type": "NUMBER" },
                "visual_query": { "type": "STRING" },
                "visual_prompt": { "type": "STRING" },
                "audio_query": { "type": "STRING" },
                "audio_prompt": { "type": "STRING" },
                "portrait_mode": { "type": "STRING", "enum": ["cover", "matte"] },
                "variant_label": { "type": "STRING" },
                "titles": {
                    "type": "OBJECT",
                    "properties": title_props
                },
                "aliases": {
                    "type": "OBJECT",
                    "properties": alias_props
                }
            },
            "required": [
                "canonical_id",
                "is_fictional",
                "category",
                "tags",
                "visual_query",
                "visual_prompt",
                "audio_query",
                "audio_prompt",
                "portrait_mode",
                "titles",
                "aliases"
            ]
        });
        let mut req = System2Request::new(System2Role::SoundAuthor, prompt)
            .with_system_prompt("You are Quack's System-2 Sound Pack Author. Output strictly valid JSON matching the schema.")
            .with_json_schema(schema);
        if let Some(l) = lang.filter(|s| !s.trim().is_empty()) {
            req = req.with_lang(l);
        }
        let resp = router.generate(&req).await.ok()?;
        let val = resp
            .json
            .or_else(|| serde_json::from_str::<serde_json::Value>(&resp.text).ok())?;
        serde_json::from_value::<SoundAuthorPlan>(val).ok()
    }

    /// Subscribe to live `PackReadyEvent` notifications emitted as background packs finish.
    pub fn subscribe_ready(&self) -> broadcast::Receiver<PackReadyEvent> {
        self.ready_tx.subscribe()
    }

    /// Pop the next unread `PackReadyEvent` (non-blocking, safe for UI/Core polling).
    pub fn pop_ready_event(&self) -> Option<PackReadyEvent> {
        self.pending_ready.lock().unwrap().pop_front()
    }

    pub fn staging_dir(&self) -> PathBuf {
        self.root_dir.join(".staging")
    }

    /// Unified Pack install directory (`<packs_dir>/<id>/`) so newly created packs are
    /// immediately discoverable and playable with zero path mismatch.
    pub fn installed_dir(&self) -> PathBuf {
        self.root_dir.clone()
    }

    pub fn archive_dir(&self) -> Option<&Path> {
        self.archive_dir.as_deref()
    }

    /// Crash-recovery cleanup: remove all leftover staging directories without touching installed Packs.
    pub fn recover_staging(&self) -> Result<usize, String> {
        let mut removed = 0usize;
        for staging in [self.staging_dir(), self.root_dir.join("staging")] {
            if let Ok(entries) = std::fs::read_dir(&staging) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        let _ = std::fs::remove_dir_all(&p);
                    } else {
                        let _ = std::fs::remove_file(&p);
                    }
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    /// Enqueue a `sounds.create` job asynchronously, coalescing identical pending `(subject, qualifier)`.
    pub fn enqueue_create(
        self: &Arc<Self>,
        subject: &str,
        qualifier: Option<&str>,
        pinned: bool,
    ) -> Result<(CreateJobRecord, bool), String> {
        self.enqueue_create_with_metadata(
            subject,
            qualifier,
            pinned,
            CreatePackMetadata::default(),
        )
    }

    /// Enqueue a `sounds.create` job to append a brand-new `(visual, audio)` take onto an existing Pack.
    pub fn enqueue_create_new_take(
        self: &Arc<Self>,
        subject: &str,
        qualifier: Option<&str>,
        pinned: bool,
        lang: Option<String>,
    ) -> Result<(CreateJobRecord, bool), String> {
        self.enqueue_create_with_metadata(
            subject,
            qualifier,
            pinned,
            CreatePackMetadata {
                lang,
                add_take: true,
                ..Default::default()
            },
        )
    }

    fn canonicalize_create_subject(
        &self,
        subject: &str,
        qualifier: Option<&str>,
        metadata: &CreatePackMetadata,
    ) -> (String, Option<String>) {
        let trimmed_sub = subject.trim();
        let trimmed_qual = qualifier.map(str::trim).filter(|q| !q.is_empty());

        // Check if an already-installed pack matches exact (subject, qualifier) or if the
        // qualifier itself is a canonical pack/alias (e.g. ("chicken", Some("rooster")) -> "rooster").
        // Never collapse a photo-variant hit (e.g. "Golden Retriever" on "dog") or strip a real
        // scene/variation qualifier (e.g. "in a cave") during sounds.create!
        if let Ok(Some(hit)) = self.pack_index.resolve_for_play(trimmed_sub, trimmed_qual)
            && hit.matched_variant.is_none()
        {
            let q = hit.qualifier.filter(|s| !s.trim().is_empty());
            return (hit.subject, q);
        }
        if let Some(q) = trimmed_qual {
            if let Ok(Some(hit)) = self.pack_index.resolve_for_play(q, None)
                && hit.matched_variant.is_none()
            {
                let hq = hit.qualifier.filter(|s| !s.trim().is_empty());
                return (hit.subject, hq);
            }
            if let Some(canon_q) = builtin_sound_subject(q)
                && self.catalog.find_pack(canon_q, None).is_some()
            {
                return (canon_q.to_string(), None);
            }
        }
        if trimmed_qual.is_none()
            && let Some(existing) = self.catalog.find_pack(trimmed_sub, None)
        {
            return (existing.subject, existing.qualifier);
        }
        if let Some(canon) = builtin_sound_subject(trimmed_sub) {
            return (canon.to_string(), trimmed_qual.map(String::from));
        }
        if let Some(en_title) = metadata
            .titles
            .get("en")
            .map(String::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            && !trimmed_sub.is_ascii()
        {
            return (en_title.to_lowercase(), trimmed_qual.map(String::from));
        }
        (trimmed_sub.to_string(), trimmed_qual.map(String::from))
    }

    /// Enqueue a `sounds.create` job with optional localized `titles`, `aliases`, and `add_take`.
    pub fn enqueue_create_with_metadata(
        self: &Arc<Self>,
        subject: &str,
        qualifier: Option<&str>,
        pinned: bool,
        metadata: CreatePackMetadata,
    ) -> Result<(CreateJobRecord, bool), String> {
        let (canon_subject, canon_qualifier) =
            self.canonicalize_create_subject(subject, qualifier, &metadata);
        let norm_subject = normalize_subject(&canon_subject);
        if norm_subject.is_empty() {
            return Err("subject must not be empty".into());
        }
        let existing_installed = self.catalog.get_pack(&norm_subject).is_some();
        if !existing_installed
            && (non_sound_subject_hint(subject, metadata.lang.as_deref()).is_some()
                || non_sound_subject_hint(&canon_subject, metadata.lang.as_deref()).is_some())
        {
            return Err(
                "non_sound_subject: abstract concepts like digits, numbers, letters, colors, or shapes do not make real-world sounds; do not create a Sound Pack (check if the user meant a similar-sounding animal or object such as Hebrew 'פרה' / cow)."
                    .into(),
            );
        }
        let norm_qual = canon_qualifier
            .as_deref()
            .map(normalize_subject)
            .filter(|q| !q.is_empty());
        let base_key = match &norm_qual {
            Some(q) => format!("{norm_subject}::{q}"),
            None => norm_subject.clone(),
        };
        let dedupe_key = if metadata.add_take {
            format!("{base_key}::new_take")
        } else {
            base_key
        };

        // Use the same lock order at enqueue and completion. A quiet request can
        // suppress the notification of a job that is still pending.
        let mut pending = self.pending_by_key.lock().unwrap();
        if let Some(existing) = pending.get_mut(&dedupe_key)
            && !self.is_cancelled(&existing.job_id)
            && let Some(rec) = self.jobs.lock().unwrap().get(&existing.job_id).cloned()
            && matches!(rec.state, CreateJobState::Pending)
        {
            if metadata.ready_preference == ReadyPreference::Quiet {
                existing.ready_preference = ReadyPreference::Quiet;
            }
            return Ok((rec, true));
        }

        let job_id = format!("job-{}", uuid::Uuid::new_v4());
        let origin_turn_id = self.sessions.current_turn_id();
        let origin_presentation_id = self.sessions.current_presentation_id();
        let record = CreateJobRecord {
            job_id: job_id.clone(),
            dedupe_key: dedupe_key.clone(),
            subject: canon_subject,
            qualifier: canon_qualifier,
            origin_turn_id,
            origin_presentation_id,
            state: CreateJobState::Pending,
            pack_id: None,
            ready_decision: None,
            error: None,
            failure_code: None,
            reused_visual: false,
            created_at: Utc::now(),
        };

        let display_label = match record.qualifier.as_deref() {
            Some(q) => format!("Creating \"{} {}\"", title_case(&record.subject), q),
            None if metadata.add_take => format!("Adding new take for \"{}\"", title_case(&record.subject)),
            None => format!("Creating \"{}\"", title_case(&record.subject)),
        };
        let _ = self.job_registry.register(
            &job_id,
            "sounds.create",
            display_label,
            "Queued…",
            0.05,
            origin_turn_id,
        );

        self.jobs
            .lock()
            .unwrap()
            .insert(job_id.clone(), record.clone());
        pending.insert(
            dedupe_key,
            PendingCreate {
                job_id: job_id.clone(),
                ready_preference: metadata.ready_preference,
            },
        );
        drop(pending);

        let this = Arc::clone(self);
        let subj = record.subject.clone();
        let qual = record.qualifier.clone();
        let jid = job_id.clone();
        tokio::spawn(async move {
            this.run_job(&jid, &subj, qual.as_deref(), pinned, metadata)
                .await;
        });

        Ok((record, false))
    }

    /// Execute a `sounds.create` job directly and wait for completion (useful for tests/CLI).
    pub async fn create_and_wait(
        self: &Arc<Self>,
        subject: &str,
        qualifier: Option<&str>,
        pinned: bool,
    ) -> Result<CreateJobRecord, String> {
        self.create_and_wait_with_metadata(
            subject,
            qualifier,
            pinned,
            CreatePackMetadata::default(),
        )
        .await
    }

    /// Execute a `sounds.create` job with metadata directly and wait for completion.
    pub async fn create_and_wait_with_metadata(
        self: &Arc<Self>,
        subject: &str,
        qualifier: Option<&str>,
        pinned: bool,
        metadata: CreatePackMetadata,
    ) -> Result<CreateJobRecord, String> {
        let (rec, _) = self.enqueue_create_with_metadata(subject, qualifier, pinned, metadata)?;
        for _ in 0..9000 {
            if let Some(cur) = self.job_status(&rec.job_id)
                && !matches!(cur.state, CreateJobState::Pending)
            {
                return Ok(cur);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Err("sounds.create timed out".into())
    }

    async fn acquire_publication_locks(
        &self,
    ) -> Result<(tokio::sync::MutexGuard<'_, ()>, crate::stock_packs::StockPacksDirLock), String>
    {
        // Strict lock order: in-process publication mutex, then cross-process packs-dir flock.
        let publication = self.publication_lock.lock().await;
        let packs_dir = self.installed_dir();
        let dir_lock = tokio::task::spawn_blocking(move || {
            crate::stock_packs::lock_stock_packs_dir(&packs_dir)
        })
        .await
        .map_err(|e| format!("acquire stock packs dir lock: {e}"))??;
        Ok((publication, dir_lock))
    }

    /// Atomically re-hydrate an evicted Pack from the configured archive back into the
    /// 112 MiB hot cache (verifying manifest + SHA-256 + enforcing LRU budget before swap).
    pub async fn rehydrate_from_archive(&self, canonical_id: &str) -> Result<PackManifest, String> {
        if canonical_id.trim().is_empty()
            || canonical_id.contains('/')
            || canonical_id.contains('\\')
            || canonical_id.contains("..")
            || Path::new(canonical_id).is_absolute()
        {
            return Err(format!("invalid canonical pack id '{canonical_id}'"));
        }
        let (_publication, dir_lock) = self.acquire_publication_locks().await?;
        self.rehydrate_locked(canonical_id, &dir_lock).await
    }

    async fn rehydrate_locked(
        &self,
        canonical_id: &str,
        dir_lock: &crate::stock_packs::StockPacksDirLock,
    ) -> Result<PackManifest, String> {
        let rec = self
            .pack_index
            .get(canonical_id)?
            .ok_or_else(|| format!("pack '{canonical_id}' not found in FTS5 index"))?;

        let Some(ref adir) = self.archive_dir else {
            return Err("rehydrate_unavailable: no archive configured for pack".into());
        };
        let canonical_archive_dir = std::fs::canonicalize(adir)
            .map_err(|e| format!("rehydrate_unavailable: archive directory invalid: {e}"))?;

        let raw_archive_path = if let Some(ref uri) = rec.archive_uri {
            if let Some(path_str) = uri.strip_prefix("file://") {
                PathBuf::from(path_str)
            } else {
                PathBuf::from(uri)
            }
        } else {
            adir.join(canonical_id)
        };

        let archive_path = std::fs::canonicalize(&raw_archive_path).map_err(|_| {
            format!(
                "rehydrate_unavailable: archive directory '{}' missing",
                raw_archive_path.display()
            )
        })?;
        if !archive_path.starts_with(&canonical_archive_dir) {
            return Err(
                "rehydrate_unavailable: archive path escapes configured archive directory".into(),
            );
        }

        if !archive_path.is_dir()
            || (!archive_path.join("pack.toml").is_file()
                && !archive_path.join("manifest.json").is_file())
        {
            return Err(format!(
                "rehydrate_unavailable: archive directory '{}' missing",
                archive_path.display()
            ));
        }

        let stage_path = self
            .staging_dir()
            .join(format!("rehydrate-{canonical_id}-{}", uuid::Uuid::new_v4()));
        let res = self
            .rehydrate_via_staging(
                &archive_path,
                &stage_path,
                canonical_id,
                &rec.sha256,
                dir_lock,
            )
            .await;
        if stage_path.exists() {
            let _ = tokio::fs::remove_dir_all(&stage_path).await;
        }
        res
    }

    /// Publish both newly created and rehydrated packs while the caller holds
    /// `publication_lock` and the cross-process `StockPacksDirLock` (and, for create jobs,
    /// has already entered the `JobRegistry::try_begin_commit` boundary).
    async fn install_staged_pack_locked(
        &self,
        stage_path: &Path,
        manifest: &PackManifest,
        _dir_lock: &crate::stock_packs::StockPacksDirLock,
    ) -> Result<PathBuf, String> {
        let packs_dir = self.installed_dir();
        let stage_path = stage_path.to_owned();
        let pack_id = manifest.id.clone();
        let generated = manifest.generated;
        tokio::task::spawn_blocking(move || {
            use crate::stock_packs::{is_pack_user_generated, record_shadowed_stock_pack_locked};
            use std::fs;

            let dest = packs_dir.join(&pack_id);
            let backup = packs_dir.join(format!(".{pack_id}.prev"));
            if backup.exists() {
                let _ = fs::remove_dir_all(&backup);
            }
            let had_existing = dest.exists();
            let was_stock = generated
                && fs::symlink_metadata(&dest).is_ok_and(|m| m.is_dir())
                && !is_pack_user_generated(&dest);
            if had_existing {
                fs::rename(&dest, &backup).map_err(|e| format!("backup existing pack: {e}"))?;
            }
            if let Err(e) = fs::rename(stage_path, &dest) {
                if had_existing {
                    let _ = fs::rename(&backup, &dest);
                }
                return Err(format!("atomic install rename failed: {e}"));
            }
            // Keep the original directory available as evidence for pre-digest stamps.
            if was_stock {
                match record_shadowed_stock_pack_locked(&packs_dir, &pack_id) {
                    Ok(true) => log::info!(
                        event = "sounds_stock_shadow_recorded"; "updated stock coverage"
                    ),
                    Ok(false) => {}
                    Err(_) => log::warn!(
                        event = "sounds_stock_shadow_failed"; "family pack installed but stock stamp update failed"
                    ),
                }
            }
            if had_existing {
                let _ = fs::remove_dir_all(&backup);
            }
            Ok(dest)
        })
        .await
        .map_err(|e| format!("install staged pack: {e}"))?
    }

    async fn rehydrate_via_staging(
        &self,
        archive_path: &Path,
        stage_path: &Path,
        canonical_id: &str,
        expected_bundle_sha: &str,
        dir_lock: &crate::stock_packs::StockPacksDirLock,
    ) -> Result<PackManifest, String> {
        copy_dir_files(archive_path, stage_path)?;
        let original_audio = if canonical_id == "marmot" {
            crate::sound_source::repair_copy(stage_path, None)?
        } else {
            None
        };
        let mut manifest = verify_staged_pack(stage_path)?;
        if manifest.id != canonical_id {
            return Err("archive pack ID mismatch".into());
        }
        if !expected_bundle_sha.is_empty() && !expected_bundle_sha.starts_with("builtin-") {
            let actual_bundle_sha = bundle_sha256(
                &manifest.visual_sha256,
                original_audio.as_deref().unwrap_or(&manifest.audio_sha256),
            );
            if actual_bundle_sha != expected_bundle_sha {
                return Err(format!(
                    "archive SHA-256 mismatch for '{canonical_id}': expected {expected_bundle_sha}, got {actual_bundle_sha}"
                ));
            }
        }
        manifest.last_used_unix = now_unix();
        if stage_path.join("pack.toml").is_file() {
            // Count every recording and photo, including approved additions.
            manifest.total_bytes = dir_size_bytes(stage_path);
        }
        if stage_path.join("manifest.json").is_file() {
            let updated_manifest = serde_json::to_vec_pretty(&manifest)
                .map_err(|e| format!("serialize rehydrated manifest: {e}"))?;
            tokio::fs::write(stage_path.join("manifest.json"), &updated_manifest)
                .await
                .map_err(|e| format!("write rehydrated manifest: {e}"))?;
        }

        // Enforce 112 MiB installed cap before atomic swap.
        self.evict_for_install(manifest.total_bytes, manifest.pinned, &manifest.id)?;

        let dest = self
            .install_staged_pack_locked(stage_path, &manifest, dir_lock)
            .await?;

        let thumb_path_str = manifest
            .thumb_file
            .as_deref()
            .map(|tf| dest.join(tf).display().to_string());
        self.pack_index.mark_rehydrated(
            &manifest.id,
            &dest.display().to_string(),
            thumb_path_str.as_deref(),
            manifest.total_bytes,
            manifest.last_used_unix,
        )?;
        let entry = SoundPackEntry::from_pack_dir(&dest)?;
        self.catalog.register_pack(entry);

        Ok(manifest)
    }
}

/// Output of a live conversational Sound Pack visual remix (`sounds.remix`).
#[derive(Debug, Clone)]
pub struct RemixVisualResult {
    pub pack_dir: PathBuf,
    pub image_id: String,
    pub image_index: usize,
    pub updated_pack: SoundPackEntry,
    pub path: PathBuf,
    pub relative_path: String,
    pub safe_variant_label: String,
    pub safe_caption: String,
    pub width: u32,
    pub height: u32,
    pub bytes_len: usize,
    pub sha256: String,
    pub focal_x: f32,
    pub focal_y: f32,
    pub provenance: String,
}

static REMIX_IMAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Losslessly update or insert the top-level `pinned = <bool>` key (including quoted `"pinned"` /
/// `'pinned'` forms) in raw `pack.toml` text without touching `[[photos]]`, `[[images]]`, `sha256`,
/// attribution, or comments.
fn update_toml_top_level_pinned(raw: &str, pinned: bool) -> Result<String, String> {
    let mut out_lines: Vec<String> = Vec::new();
    let mut in_top_level = true;
    let mut replaced = false;
    let pinned_line = format!("pinned = {}", if pinned { "true" } else { "false" });
    for line in raw.lines() {
        let trimmed = line.trim();
        if in_top_level && trimmed.starts_with('[') {
            if !replaced {
                out_lines.push(pinned_line.clone());
                replaced = true;
            }
            in_top_level = false;
            out_lines.push(line.to_string());
            continue;
        }
        if in_top_level
            && let Some((lhs, rhs)) = trimmed.split_once('=')
            && lhs.trim().trim_matches(|c| c == '"' || c == '\'') == "pinned"
        {
            if !replaced {
                let comment = rhs
                    .find('#')
                    .map(|idx| format!(" {}", rhs[idx..].trim_end()))
                    .unwrap_or_default();
                out_lines.push(format!("{pinned_line}{comment}"));
                replaced = true;
            }
            continue;
        }
        out_lines.push(line.to_string());
    }
    if !replaced {
        out_lines.push(pinned_line);
    }
    let mut updated = out_lines.join("\n");
    updated.push('\n');
    let _: SoundPackTomlManifest = toml::from_str(&updated)
        .map_err(|e| format!("validate updated pinned pack.toml: {e}"))?;
    Ok(updated)
}

/// Re-encode a decoded reference image into clean metadata/EXIF/GPS-free RGB JPEG bytes
/// before cloud upload so no embedded metadata can ever leave the device.
fn strip_metadata_reencode_jpeg(raw_bytes: &[u8]) -> Result<Vec<u8>, String> {
    check_image_header_bounds(raw_bytes, "remix reference")?;
    let img = image::load_from_memory(raw_bytes)
        .map_err(|e| format!("decode remix reference image: {e}"))?;
    let rgb = img.to_rgb8();
    let mut out = Vec::with_capacity(64 * 1024);
    let mut enc = JpegEncoder::new_with_quality(&mut out, 85);
    enc.encode(
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )
    .map_err(|e| format!("re-encode stripped remix reference jpeg: {e}"))?;
    Ok(out)
}

/// A validated transient 1280×800 web photo held only by its caller. Never written to Sound Packs.
#[derive(Clone)]
pub struct TransientWebPhoto {
    pub bytes: Vec<u8>,
    pub mime_type: &'static str,
    pub width: u32,
    pub height: u32,
    pub tier: crate::cloud_media::WebPhotoTier,
    pub critic_reviewed: bool,
    pub provenance: String,
}

impl std::fmt::Debug for TransientWebPhoto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransientWebPhoto")
            .field("byte_count", &self.bytes.len())
            .field("width", &self.width)
            .field("height", &self.height)
            .field("tier", &self.tier)
            .field("critic_reviewed", &self.critic_reviewed)
            .finish_non_exhaustive()
    }
}

impl SoundsPipeline {
    pub fn reload_visual_config(&self) {
        self.visual_provider.reload_visual_config();
    }

    /// Look up a family-safe real-world web photo for immediate transient Canvas display.
    /// Never writes to disk, Sound Packs, staging, or remix provenance.
    async fn search_web_photo_detailed(
        &self,
        query: &str,
        blocked_pii_names: &[String],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<TransientWebPhoto, crate::cloud_media::WebPhotoFailure> {
        use crate::cloud_media::WebPhotoFailure;
        use SoundCreateFailure::*;
        if cancelled() {
            return Err(WebPhotoFailure::Cancelled);
        }
        let safe_query = crate::policy::sanitize_for_cloud_visual(query, blocked_pii_names)
            .map_err(|_| WebPhotoFailure::PolicyBlocked)?;
        if !crate::cloud_media::web_photo::is_visual_metadata_family_safe(&safe_query) {
            return Err(WebPhotoFailure::PolicyBlocked);
        }
        let web = self
            .visual_provider
            .fetch_web_photo(&safe_query, blocked_pii_names, cancelled)
            .await?;
        if cancelled() {
            return Err(WebPhotoFailure::Cancelled);
        }
        if web.asset.generated
            || web.asset.bytes.len() > crate::cloud_media::MAX_VISUAL_BODY_BYTES
            || image::guess_format(&web.asset.bytes).ok() != Some(ImageFormat::Jpeg)
        {
            return Err(WebPhotoFailure::SearchMiss(VisualRejected));
        }
        let (width, height) = validate_visual_bytes(&web.asset.bytes)
            .map_err(|_| WebPhotoFailure::SearchMiss(VisualRejected))?;
        if (width, height) != (MIN_VISUAL_WIDTH, MIN_VISUAL_HEIGHT) {
            return Err(WebPhotoFailure::SearchMiss(VisualRejected));
        }
        if cancelled() {
            return Err(WebPhotoFailure::Cancelled);
        }
        Ok(TransientWebPhoto {
            bytes: web.asset.bytes,
            mime_type: "image/jpeg",
            width,
            height,
            tier: web.tier,
            critic_reviewed: web.critic_reviewed,
            provenance: web.asset.provenance,
        })
    }

    pub async fn search_web_photo(
        &self,
        query: &str,
        blocked_pii_names: &[String],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<TransientWebPhoto, SoundCreateFailure> {
        self.search_web_photo_detailed(query, blocked_pii_names, cancelled)
            .await
            .map_err(crate::cloud_media::WebPhotoFailure::into_sound_failure)
    }

    /// Look up a real-world web photo first (`$0`, `<1.5 s`), gracefully falling back to
    /// configured AI image generation on genuine lookup misses (never on `PolicyBlocked`,
    /// `Cancelled`, or a failing/paused `VisualCritic`).
    pub(crate) async fn search_web_photo_or_generate(
        &self,
        query: &str,
        blocked_pii_names: &[String],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<crate::canvas::picture::RenderedPicture, SoundCreateFailure> {
        use crate::canvas::picture::{PictureSourceTier, RenderedPicture};
        use crate::cloud_media::WebPhotoFailure;
        use SoundCreateFailure::*;
        match self
            .search_web_photo_detailed(query, blocked_pii_names, cancelled)
            .await
        {
            Ok(photo) => Ok(RenderedPicture {
                bytes: photo.bytes,
                source_tier: match photo.tier {
                    crate::cloud_media::WebPhotoTier::Tier1Curated => {
                        PictureSourceTier::Tier1Curated
                    }
                    crate::cloud_media::WebPhotoTier::Tier2GeneralWeb => {
                        PictureSourceTier::Tier2GeneralWeb
                    }
                },
                critic_reviewed: photo.critic_reviewed,
            }),
            Err(WebPhotoFailure::Cancelled) => Err(Cancelled),
            Err(WebPhotoFailure::PolicyBlocked) => Err(PolicyBlocked),
            Err(WebPhotoFailure::CriticFailed(reason)) => Err(reason),
            Err(WebPhotoFailure::SearchMiss(photo_miss)) => {
                log::info!(
                    event = "canvas_photo_ai_fallback",
                    trigger_reason = photo_miss.code();
                    "Falling back to AI image generation after web photo miss"
                );
                match self
                    .generate_image(query, blocked_pii_names, cancelled)
                    .await
                {
                    Ok(img) => Ok(RenderedPicture {
                        bytes: img.bytes,
                        source_tier: PictureSourceTier::AiGenerated,
                        critic_reviewed: true,
                    }),
                    Err(VisualUnconfigured) => Err(photo_miss),
                    Err(ai_err) => Err(ai_err),
                }
            }
        }
    }

    /// Generate an image for immediate display. The caller owns cancellation and retention.
    /// No pack lookup, planning, recording, paid delivery decision or disk writes occur here.
    pub async fn generate_image(
        &self,
        prompt: &str,
        blocked_pii_names: &[String],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<GeneratedImage, SoundCreateFailure> {
        use SoundCreateFailure::*;
        if cancelled() {
            return Err(Cancelled);
        }
        let prompt = crate::policy::sanitize_for_cloud_visual(prompt, blocked_pii_names)
            .map_err(|_| PolicyBlocked)?;
        let result = self
            .visual_provider
            .fetch_generated_visual(&prompt, blocked_pii_names, cancelled)
            .await;
        if cancelled() {
            return Err(Cancelled);
        }
        let asset = result.map_err(|err| SoundCreateFailure::visual(&err))?;
        if crate::cloud_media::generated_service(&asset).is_none()
            || asset.bytes.len() > crate::cloud_media::MAX_VISUAL_BODY_BYTES
            || image::guess_format(&asset.bytes).ok() != Some(ImageFormat::Jpeg)
        {
            return Err(VisualRejected);
        }
        let (width, height) = validate_visual_bytes(&asset.bytes).map_err(|_| VisualRejected)?;
        if (width, height) != (MIN_VISUAL_WIDTH, MIN_VISUAL_HEIGHT) {
            return Err(VisualRejected);
        }
        if cancelled() {
            return Err(Cancelled);
        }
        Ok(GeneratedImage {
            bytes: asset.bytes,
            mime_type: "image/jpeg",
            width,
            height,
            provenance: asset.provenance,
        })
    }

    /// Remix an existing non-personal Sound Pack's visual via Gemini multimodal image editing
    /// and atomically commit BOTH the new JPEG under `<pack_dir>/photos/` AND the lossless
    /// `pack.toml` append under `self.pack_manifest_lock`.
    ///
    /// Enforces all 5 privacy/safety layers:
    /// 1. Single PII/URL/secret-scrubbed + family-safe instruction shared across generator, critic, and labels.
    /// 2. Hard fail-closed provenance + descriptor-relative `openat(O_DIRECTORY|O_NOFOLLOW)` read
    ///    (`open_validated_non_personal_visual`) blocking missing/personal provenance, ancestor/leaf symlink
    ///    swaps, camera frames, and Photo Frame paths.
    /// 3. Clean EXIF/GPS-stripping RGB JPEG re-encode prior to cloud upload.
    /// 4. Pre-display fail-closed `GeminiVisualCritic` + Gemini `BLOCK_LOW_AND_ABOVE`.
    /// 5. Descriptor-relative `openat`/`renameat` atomic write strictly inside `<pack_dir>/photos/` +
    ///    lossless `pack.toml` append under `self.pack_manifest_lock` with orphan rollback on failure.
    pub async fn remix_pack_visual(
        &self,
        pack: &SoundPackEntry,
        current_image_index: usize,
        instruction: &str,
        blocked_pii_names: &[String],
    ) -> Result<RemixVisualResult, String> {
        let clean_instruction: String = instruction
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if clean_instruction.is_empty() {
            return Err("remix instruction must not be empty".into());
        }
        if clean_instruction.chars().count() > 240 {
            return Err("remix instruction exceeds 240 character limit".into());
        }
        // Scrub household PII/URLs/emails/secret tokens + check family safety ONCE and reuse everywhere.
        let safe_instruction =
            crate::policy::sanitize_for_cloud_visual(&clean_instruction, blocked_pii_names)?;
        let safe_display = crate::policy::redact_live_context_text(&safe_instruction, 120);
        if safe_display.is_empty() {
            return Err("remix instruction empty after privacy scrub".into());
        }
        let safe_variant_label: String = safe_display.chars().take(48).collect();
        let safe_caption: String = safe_display.chars().take(120).collect();

        let selected_img = pack
            .images
            .get(current_image_index)
            .or_else(|| pack.images.first());
        let ref_path_str = selected_img
            .map(|img| img.path.as_str())
            .filter(|p| !p.trim().is_empty())
            .unwrap_or(pack.visual_path.as_str());
        if ref_path_str.trim().is_empty() {
            return Err(format!("pack '{}' has no reference visual to remix", pack.id));
        }
        let provenance = selected_img.and_then(|img| img.provenance.as_deref());

        // Pinned-root descriptor-relative O_NOFOLLOW validation + read (zero TOCTOU) + EXIF-free JPEG re-encode.
        const MAX_REF_BYTES: u64 = 12 * 1024 * 1024;
        let root_for_read = self.root_dir.clone();
        let root_fd_for_read = Arc::clone(&self.root_dir_fd);
        let ref_path_owned = PathBuf::from(ref_path_str);
        let prov_owned = provenance.map(String::from);
        let (canonical_ref, clean_ref_jpeg) = tokio::task::spawn_blocking(move || {
            let (canon, raw_bytes) = root_fd_for_read.open_validated_non_personal_visual(
                &root_for_read,
                &ref_path_owned,
                prov_owned.as_deref(),
                MAX_REF_BYTES,
            )?;
            let stripped = strip_metadata_reencode_jpeg(&raw_bytes)?;
            Ok::<(PathBuf, Vec<u8>), String>((canon, stripped))
        })
        .await
        .map_err(|e| format!("remix reference task failed: {e}"))??;

        let subject = if pack.subject.trim().is_empty() {
            pack.id.as_str()
        } else {
            pack.subject.trim()
        };
        let raw_prompt = format!(
            "Edit the provided {subject} photograph: {safe_instruction}. \
             Keep the same {subject} clearly recognizable and centered in a single unbroken \
             edge-to-edge full-bleed widescreen 16:10 frame with warm natural lighting, \
             gentle family-friendly tone, and no text, watermarks, borders, or split panels."
        );
        let safe_prompt = crate::policy::sanitize_for_cloud_visual(&raw_prompt, blocked_pii_names)?;

        let hint = MediaFetchHint {
            search_query: None,
            generation_prompt: Some(safe_prompt),
            prefer_generated: true,
            require_generated: false,
            web_photo_search: false,
            reference_image_bytes: Some(clean_ref_jpeg),
            target_duration_secs: None,
            blocked_pii_names: blocked_pii_names.to_vec(),
        };
        let asset = self
            .visual_provider
            .fetch_visual_planned(subject, Some(&safe_instruction), &hint, &|| false)
            .await?;
        let (width, height, compact_bytes, ext, _) = validate_and_compact_visual(&asset.bytes)?;
        let bytes_len = compact_bytes.len();
        let (focal_x, focal_y) = estimate_focal_point_from_bytes(&compact_bytes);
        let digest = sha256_hex(&compact_bytes);

        let canonical_root = self.root_dir_fd.canonical_path().to_path_buf();
        // Resolve the actual owning pack directory from `canonical_ref` (supports both
        // `<packs_dir>/<id>/` and legacy `<packs_dir>/installed/<id>/` while staying strictly inside root).
        let pack_dir = {
            let mut dir = canonical_ref
                .parent()
                .ok_or_else(|| "remix reference has no parent directory".to_string())?
                .to_path_buf();
            if matches!(
                dir.file_name().and_then(|n| n.to_str()),
                Some("photos" | "images")
            ) && let Some(parent) = dir.parent()
                && parent.starts_with(&canonical_root)
                && parent != canonical_root
            {
                dir = parent.to_path_buf();
            }
            if !dir.starts_with(&canonical_root) || dir == canonical_root {
                return Err("remix output directory escapes packs_dir".into());
            }
            dir
        };
        let rel_pack_segs: Vec<String> = pack_dir
            .strip_prefix(&canonical_root)
            .map_err(|_| "remix pack directory escapes packs_dir".to_string())?
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(seg) => Some(seg.to_string_lossy().to_string()),
                _ => None,
            })
            .collect();
        if rel_pack_segs.is_empty() {
            return Err("remix pack relative directory is empty".into());
        }

        // Allocate unique filename + image ID AND commit JPEG + lossless `pack.toml` append +
        // catalog registration + SQLite FTS5 variant-label update atomically under ONE
        // `self.pack_manifest_lock` and ONE pinned `pack_dir_fd` / `photos_dir_fd` pair!
        let lock = Arc::clone(&self.pack_manifest_lock);
        let root_fd = Arc::clone(&self.root_dir_fd);
        let catalog = Arc::clone(&self.catalog);
        let pack_index = Arc::clone(&self.pack_index);
        let pack_fallback = pack.clone();
        let pack_id = pack.id.clone();
        let ext_owned = ext.to_string();
        let provenance_out = asset.provenance.clone();
        let safe_variant_label_c = safe_variant_label.clone();
        let safe_caption_c = safe_caption.clone();
        let digest_c = digest.clone();
        let pack_dir_c = pack_dir.clone();

        let (image_id, final_path, relative_path, updated_pack, image_index) =
            tokio::task::spawn_blocking(move || {
                let _guard = lock.lock().unwrap();
                let epoch_ms = Utc::now().timestamp_millis().max(0);
                let seq = REMIX_IMAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let file_name = format!("remix_{epoch_ms}_{seq}.{ext_owned}");
                let image_id = format!("{pack_id}-remix-{epoch_ms}-{seq}");
                let relative_path = format!("photos/{file_name}");

                let pack_segs: Vec<&str> = rel_pack_segs.iter().map(String::as_str).collect();
                // Pin `pack_dir_fd` and `photos_dir_fd` ONCE from `root_fd` so write, manifest
                // update, and error rollback all target the exact same verified directory inodes.
                let pack_dir_fd = root_fd
                    .open_dir_chain(&pack_segs, false)
                    .map_err(|e| format!("open remix pack dir fd: {e}"))?;
                let photos_dir_fd = pack_dir_fd
                    .open_subdir("photos", true)
                    .map_err(|e| format!("open remix photos dir fd: {e}"))?;

                // 1. Atomic JPEG write directly inside `photos_dir_fd`.
                let final_path = photos_dir_fd
                    .write_file_atomic(&file_name, &compact_bytes)
                    .map_err(|e| format!("commit remix visual atomically: {e}"))?;

                // 2. Lossless `pack.toml` read + TOML-parsed array detection + validation + atomic
                //    write directly inside `pack_dir_fd`. Roll back JPEG via `photos_dir_fd` on error!
                let manifest_res: Result<(), String> = (|| {
                    let (_, toml_bytes) = pack_dir_fd
                        .read_file("pack.toml", 1024 * 1024)
                        .map_err(|e| format!("read pack.toml for remix append: {e}"))?;
                    let existing = String::from_utf8(toml_bytes)
                        .map_err(|e| format!("pack.toml is not valid UTF-8: {e}"))?;
                    let parsed_val: toml::Value = toml::from_str(&existing)
                        .map_err(|e| format!("parse existing pack.toml: {e}"))?;
                    let uses_photos_array = parsed_val
                        .as_table()
                        .is_some_and(|t| t.contains_key("photos") && !t.contains_key("images"));

                    let q = |s: &str| toml::Value::String(s.to_string()).to_string();
                    let entry_block = if uses_photos_array {
                        format!(
                            "\n[[photos]]\n\
                             id = {}\n\
                             file = {}\n\
                             width = {}\n\
                             height = {}\n\
                             bytes = {}\n\
                             sha256 = {}\n\
                             focal_x = {:.3}\n\
                             focal_y = {:.3}\n\
                             portrait_mode = \"cover\"\n\
                             variant_label = {}\n\
                             caption = {}\n\
                             generated = true\n\
                             source = {}\n",
                            q(&image_id),
                            q(&relative_path),
                            width,
                            height,
                            compact_bytes.len(),
                            q(&digest_c),
                            focal_x,
                            focal_y,
                            q(&safe_variant_label_c),
                            q(&safe_caption_c),
                            q(&provenance_out),
                        )
                    } else {
                        format!(
                            "\n[[images]]\n\
                             id = {}\n\
                             path = {}\n\
                             focal_x = {:.3}\n\
                             focal_y = {:.3}\n\
                             portrait_mode = \"cover\"\n\
                             variant_label = {}\n\
                             caption = {}\n\
                             generated = true\n\
                             provenance = {}\n",
                            q(&image_id),
                            q(&relative_path),
                            focal_x,
                            focal_y,
                            q(&safe_variant_label_c),
                            q(&safe_caption_c),
                            q(&provenance_out),
                        )
                    };

                    let mut combined = existing;
                    if !combined.ends_with('\n') {
                        combined.push('\n');
                    }
                    combined.push_str(&entry_block);
                    let _: SoundPackTomlManifest = toml::from_str(&combined)
                        .map_err(|e| format!("validate appended pack.toml: {e}"))?;
                    let _ = pack_dir_fd
                        .write_file_atomic("pack.toml", combined.as_bytes())
                        .map_err(|e| format!("persist pack.toml: {e}"))?;
                    Ok(())
                })();

                if let Err(err) = manifest_res {
                    if let Err(uerr) = photos_dir_fd.unlink_file(&file_name) {
                        tracing::warn!(
                            pack_id = %pack_id,
                            file = %file_name,
                            error = %uerr,
                            "remix rollback unlink failed"
                        );
                    }
                    return Err(err);
                }

                // 3. Publish into catalog + SQLite FTS5 while STILL holding `pack_manifest_lock`,
                //    using `add_variant_label` so concurrent pins/remixes never overwrite each other.
                let mut new_img = crate::state::SoundImage::new(
                    image_id.clone(),
                    final_path.display().to_string(),
                );
                new_img.variant_label = Some(safe_variant_label_c.clone());
                new_img.caption = Some(safe_caption_c.clone());
                new_img.generated = true;
                new_img.provenance = Some(provenance_out);
                new_img.focal_x = focal_x;
                new_img.focal_y = focal_y;
                new_img.portrait_mode = "cover".to_string();

                let mut updated_pack = catalog.get_pack(&pack_id).unwrap_or(pack_fallback);
                updated_pack.images.push(new_img);
                let image_index = updated_pack.images.len().saturating_sub(1);
                catalog.register_pack(updated_pack.clone());

                let fallback_rec = PackRecord {
                    canonical_id: updated_pack.id.clone(),
                    subject: updated_pack.subject.clone(),
                    title: updated_pack.title.clone(),
                    qualifier: updated_pack.qualifier.clone().unwrap_or_default(),
                    tags: updated_pack.tags.join(", "),
                    category: updated_pack
                        .category
                        .clone()
                        .unwrap_or_else(|| "everyday".into()),
                    generated: updated_pack.generated,
                    pinned: updated_pack.pinned,
                    local_path: Some(pack_dir_c.display().to_string()),
                    sha256: digest_c,
                    visual_format: "jpeg".into(),
                    audio_format: "wav".into(),
                    ..Default::default()
                };
                pack_index.add_variant_label(&pack_id, &safe_variant_label_c, &fallback_rec)?;

                Ok::<(String, PathBuf, String, SoundPackEntry, usize), String>((
                    image_id,
                    final_path,
                    relative_path,
                    updated_pack,
                    image_index,
                ))
            })
            .await
            .map_err(|e| format!("remix atomic commit task failed: {e}"))??;

        Ok(RemixVisualResult {
            pack_dir,
            image_id,
            image_index,
            updated_pack,
            path: final_path,
            relative_path,
            safe_variant_label,
            safe_caption,
            width,
            height,
            bytes_len,
            sha256: digest,
            focal_x,
            focal_y,
            provenance: asset.provenance,
        })
    }
}

impl SoundsPipeline {
    /// Toggle pin status on a Pack in SQLite FTS5, on-disk `pack.toml` (losslessly under
    /// `self.pack_manifest_lock` and pinned `self.root_dir_fd`, preserving `[[photos]]`/hashes/
    /// attribution), legacy `manifest.json` if present, and live SoundsCatalog.
    pub fn set_pinned(&self, canonical_id: &str, pinned: bool) -> Result<PackRecord, String> {
        let _guard = self.pack_manifest_lock.lock().unwrap();
        let updated = self.pack_index.set_pinned(canonical_id, pinned)?;

        // Support both flat `<root>/<id>` and legacy `<root>/installed/<id>` anchored at `root_dir_fd`.
        for dir_segs in [vec![canonical_id], vec!["installed", canonical_id]] {
            let Ok(pack_dir_fd) = self.root_dir_fd.open_dir_chain(&dir_segs, false) else {
                continue;
            };
            if let Ok((_, bytes)) = pack_dir_fd.read_file("pack.toml", 1024 * 1024)
                && let Ok(raw) = String::from_utf8(bytes)
                && let Ok(patched) = update_toml_top_level_pinned(&raw, pinned)
            {
                let _ = pack_dir_fd.write_file_atomic("pack.toml", patched.as_bytes());
            }
            if let Ok((_, bytes)) = pack_dir_fd.read_file("manifest.json", 1024 * 1024)
                && let Ok(mut manifest) = serde_json::from_slice::<PackManifest>(&bytes)
            {
                manifest.pinned = pinned;
                if let Ok(encoded) = serde_json::to_vec_pretty(&manifest) {
                    let _ = pack_dir_fd.write_file_atomic("manifest.json", &encoded);
                }
            }
        }
        if let Some(mut entry) = self.catalog.get_pack(canonical_id) {
            entry.pinned = pinned;
            self.catalog.register_pack(entry);
        }
        Ok(updated)
    }

    pub fn cancel_job(&self, job_id: &str) {
        let _ = self.job_registry.cancel(job_id);
    }

    pub fn job_status(&self, job_id: &str) -> Option<CreateJobRecord> {
        self.jobs.lock().unwrap().get(job_id).cloned()
    }

    pub fn creation_stats(&self) -> SoundCreationStats {
        let mut stats = SoundCreationStats {
            visual_credits_paused: self.visual_provider.credits_paused(),
            ..Default::default()
        };
        for job in self.jobs.lock().unwrap().values() {
            match job.state {
                CreateJobState::Pending => stats.pending += 1,
                CreateJobState::Installed => {
                    stats.installed += 1;
                    stats.reused_visual += u64::from(job.reused_visual);
                }
                CreateJobState::Failed => {
                    stats.failed += 1;
                    let reason = job.failure_code.map_or("unknown", SoundCreateFailure::code);
                    *stats.failures.entry(reason).or_default() += 1;
                }
                CreateJobState::Cancelled => stats.cancelled += 1,
            }
        }
        stats
    }

    fn failure_detail(&self, reason: SoundCreateFailure) -> String {
        use SoundCreateFailure::*;
        let mut detail = match reason {
            VisualRejected => "no approved landscape visual".into(),
            AudioNotFound => "no free recording matched".into(),
            _ => reason.code().replace('_', " "),
        };
        if matches!(
            reason,
            AudioNotFound | AudioUnavailable | AudioDecodeFailed | AudioAndVisualUnavailable
        ) && let Some(readiness) = self.audio_provider_readiness()
        {
            // Providers are pluggable. Never forward arbitrary diagnostics or provider bodies.
            let missing: Vec<_> = ["FREESOUND_API_KEY", "ELEVENLABS_API_KEY", "FAL_KEY"]
                .into_iter()
                .filter(|&key| readiness.contains(key))
                .collect();
            if !missing.is_empty() {
                detail.push_str(&format!(" [optional SFX keys: {}]", missing.join(", ")));
            }
        }
        detail
    }

    async fn run_job(
        &self,
        job_id: &str,
        subject: &str,
        qualifier: Option<&str>,
        pinned: bool,
        metadata: CreatePackMetadata,
    ) {
        let stage_path = self.staging_dir().join(job_id);
        let is_new_take = metadata.add_take;
        let lang = metadata
            .lang
            .as_deref()
            .map(normalize_lang_tag)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "en".to_string());
        let result = self
            .execute_pipeline(job_id, &stage_path, subject, qualifier, pinned, &metadata)
            .await;

        // Always clean up staging path if still present (failure, cancellation, or leftover).
        if stage_path.exists() {
            let _ = tokio::fs::remove_dir_all(&stage_path).await;
        }

        let detail = result.as_ref().err().map(|&reason| self.failure_detail(reason));
        let mut ready_event = None;
        {
            let mut pending = self.pending_by_key.lock().unwrap();
            let mut jobs = self.jobs.lock().unwrap();
            if let Some(rec) = jobs.get_mut(job_id) {
                let preference = pending.get(&rec.dedupe_key)
                    .filter(|entry| entry.job_id == job_id)
                    .map(|entry| entry.ready_preference);
                let owns_key = preference.is_some();
                let preference = preference.unwrap_or(ReadyPreference::Quiet);
                // Once `execute_pipeline` has crossed `try_begin_commit`, neither a concurrent
                // `dismiss()` right after `mark_ready` nor a late `cancel()` on a post-commit
                // failure may rewrite the outcome to `Cancelled`.
                let result = match result {
                    Ok(installed) => {
                        self.job_registry.mark_ready(job_id, &installed.manifest.id);
                        Ok(installed)
                    }
                    Err(err) => {
                        if !self.job_registry.is_committing(job_id) && self.is_cancelled(job_id) {
                            Err(SoundCreateFailure::Cancelled)
                        } else {
                            Err(err)
                        }
                    }
                };
                let delivery = self.decisions.as_ref().filter(|_| {
                    result.is_ok()
                        && preference == ReadyPreference::WhenConvenient
                        && !self.visual_provider.planning_paused()
                });
                if owns_key && delivery.is_none() {
                    pending.remove(&rec.dedupe_key);
                }
                match result {
                    Ok(InstalledPack { manifest, titles, ready_decision, reused_visual }) => {
                        log::info!(event = "sounds_create_terminal", outcome = "installed",
                            reused_visual; "Sound Pack installed");
                        rec.state = CreateJobState::Installed;
                        rec.reused_visual = reused_visual;
                        rec.pack_id = Some(manifest.id.clone());
                        rec.ready_decision = Some(if preference == ReadyPreference::Quiet {
                            ReadyPromptDecision::BackgroundInstalledQuiet
                        } else {
                            ready_decision
                        });
                        rec.error = None;
                        let title = titles
                            .get(&lang)
                            .or_else(|| titles.get("en"))
                            .cloned()
                            .unwrap_or_else(|| manifest.title.clone());
                        if preference != ReadyPreference::Quiet {
                            ready_event = Some((
                                PackReadyEvent {
                                    pack_id: manifest.id,
                                    subject: manifest.subject,
                                    title,
                                    titles,
                                    lang,
                                    is_new_take: is_new_take || reused_visual,
                                },
                                delivery.map(|decisions| (
                                    decisions,
                                    rec.dedupe_key.clone(),
                                    rec.origin_turn_id,
                                    rec.origin_presentation_id,
                                )),
                            ));
                        }
                    }
                    Err(reason) if reason != SoundCreateFailure::Cancelled
                        && self.job_registry.mark_failed(job_id, reason.code()) =>
                    {
                        log::warn!(event = "sounds_create_terminal", outcome = "failed",
                            reason = reason.code(); "Sound Pack creation failed");
                        rec.state = CreateJobState::Failed;
                        rec.failure_code = Some(reason);
                        rec.error = detail;
                    }
                    Err(reason) => {
                        if reason == SoundCreateFailure::Cancelled {
                            let _ = self.job_registry.cancel(job_id);
                        }
                        log::info!(event = "sounds_create_terminal", outcome = "cancelled";
                            "Sound Pack creation cancelled");
                        rec.state = CreateJobState::Cancelled;
                        rec.error = Some("cancelled".into());
                    }
                }
            }
        }
        // Pack installation and Jobs readiness are already committed. Only delivery may wait.
        if let Some((evt, delivery)) = ready_event {
            if let Some((decisions, dedupe_key, origin_turn, origin_presentation)) = delivery {
                let decision_turn = self.sessions.current_turn_id();
                let decision_presentation = self.sessions.current_presentation_id();
                let request = DecisionRequest {
                    goal: "Choose whether to queue a brief Sounds Pack ready announcement for an idle moment or leave it quietly available in Jobs.".into(),
                    context: BTreeMap::from([
                        ("same_turn".into(), (decision_turn == origin_turn).to_string()),
                        (
                            "same_presentation".into(),
                            (decision_presentation == origin_presentation).to_string(),
                        ),
                        ("new_take".into(), evt.is_new_take.to_string()),
                    ]),
                    choices: vec![
                        DecisionChoice::new("announce", "Queue the usual brief ready announcement for an idle moment."),
                        DecisionChoice::new("quiet", "Make the result available in Jobs without a ready announcement."),
                    ],
                };
                let choice = decisions.select(&request).await;
                let mut pending = self.pending_by_key.lock().unwrap();
                let superseded = pending.get(&dedupe_key).is_none_or(|entry| entry.job_id != job_id);
                if !superseded {
                    pending.remove(&dedupe_key);
                }
                if superseded || choice.is_some_and(|choice| {
                    choice == "quiet"
                        || !self.sessions.can_surface_async_result(decision_turn, decision_presentation)
                }) {
                    if let Some(rec) = self.jobs.lock().unwrap().get_mut(job_id) {
                        rec.ready_decision = Some(ReadyPromptDecision::BackgroundInstalledQuiet);
                    }
                    return;
                }
                self.queue_ready_event(evt);
            } else {
                self.queue_ready_event(evt);
            }
        }
    }

    fn queue_ready_event(&self, event: PackReadyEvent) {
        let norm_id = normalize_subject(&event.pack_id);
        let mut queue = self.pending_ready.lock().unwrap();
        // Dedupe strictly by canonical pack_id so distinct qualified packs (e.g. `dog` vs `dog-puppy`)
        // never drop each other while duplicate emissions for the same pack still coalesce.
        let duplicate = !norm_id.is_empty()
            && queue
                .iter()
                .any(|existing| normalize_subject(&existing.pack_id) == norm_id);
        if duplicate {
            return;
        }
        if queue.len() >= 16 {
            queue.pop_front();
        }
        queue.push_back(event.clone());
        drop(queue);
        let _ = self.ready_tx.send(event);
    }

    fn is_cancelled(&self, job_id: &str) -> bool {
        self.job_registry.is_cancelled(job_id)
    }

    /// Validate before spending credits, then re-open and validate again
    /// under the publication locks. A pack can change during generation.
    fn reusable_visual(
        &self,
        subject: &str,
        qualifier: Option<&str>,
    ) -> Result<ReusableVisual, SoundCreateFailure> {
        use SoundCreateFailure::*;
        // Playback can broaden qualifiers. A related pack is never a valid source.
        let pack = self
            .catalog
            .find_pack(subject, qualifier)
            .filter(|p| {
                normalize_subject(&p.subject) == normalize_subject(subject)
                    && p.qualifier.as_deref().map(normalize_subject) == qualifier.map(normalize_subject)
            })
            .ok_or(VisualCreditsDepleted)?;
        let image = pack.images.first().ok_or(VisualCreditsDepleted)?;
        if Path::new(&pack.id).file_name().and_then(|s| s.to_str()) != Some(pack.id.as_str()) {
            return Err(VisualRejected);
        }
        let root = self.installed_dir().join(&pack.id);
        let dir = self
            .root_dir_fd
            .open_subdir(&pack.id, false)
            .map_err(|_| VisualRejected)?;
        let (_, bytes) = dir
            .read_file("pack.toml", 1024 * 1024)
            .map_err(|_| VisualRejected)?;
        let raw = std::str::from_utf8(&bytes).map_err(|_| VisualRejected)?;
        let prior: SoundPackTomlManifest = toml::from_str(raw).map_err(|_| VisualRejected)?;
        let photo = prior.images.first().ok_or(VisualRejected)?;
        let provenance = photo.provenance.as_deref().ok_or(VisualRejected)?;
        let prior_subject = if prior.subject.is_empty() {
            &prior.id
        } else {
            &prior.subject
        };
        if prior.id != pack.id
            || normalize_subject(prior_subject) != normalize_subject(subject)
            || prior.qualifier.as_deref().map(normalize_subject) != qualifier.map(normalize_subject)
            || image.id.is_empty()
            || (!photo.id.is_empty() && photo.id != image.id)
            || Path::new(&photo.path).is_absolute()
            || root.join(&photo.path) != Path::new(&image.path)
            || photo.provenance != image.provenance
            || provenance.trim().to_ascii_lowercase().starts_with("fixture")
        {
            return Err(VisualRejected);
        }
        let (_, visual) = dir
            .open_validated_non_personal_visual(
                dir.canonical_path(),
                &dir.canonical_path().join(&photo.path),
                Some(provenance),
                crate::cloud_media::MAX_VISUAL_BODY_BYTES as u64,
            )
            .map_err(|_| VisualRejected)?;
        let mut doc: toml::Table = toml::from_str(raw).map_err(|_| VisualRejected)?;
        let digest = sha256_hex(&visual);
        let images_key = if doc.contains_key("images") {
            "images"
        } else {
            "photos"
        };
        let primary = doc
            .get_mut(images_key)
            .and_then(toml::Value::as_array_mut)
            .and_then(|images| images.first_mut())
            .and_then(toml::Value::as_table_mut)
            .ok_or(VisualRejected)?;
        if let Some(expected) = primary.get("sha256")
            && expected.as_str() != Some(digest.as_str())
        {
            return Err(ChecksumMismatch);
        }
        // Stock photos can have a catalog-assigned ID absent from the on-disk table.
        primary.insert("id".into(), toml::Value::String(image.id.clone()));
        primary.insert("sha256".into(), toml::Value::String(digest.clone()));
        let (_, _, _, _, _, thumb) =
            validate_and_compact_visual_with_thumb(&visual).map_err(|_| VisualRejected)?;

        Ok(ReusableVisual { pack, prior, doc, thumb, digest })
    }

    /// Append just the verified recording to an identical installed pack, under the
    /// usual publication locks. Preserve all photo IDs, licensing and take metadata.
    fn stage_take_with_installed_visual(
        &self,
        stage_path: &Path,
        subject: &str,
        qualifier: Option<&str>,
        pinned: bool,
        audio: &AudioAsset,
        info: &AudioInfo,
    ) -> Result<(PackManifest, SoundPackTomlManifest), SoundCreateFailure> {
        use SoundCreateFailure::*;
        if audio
            .provenance
            .trim()
            .to_ascii_lowercase()
            .starts_with("fixture")
        {
            return Err(AudioUnavailable);
        }
        let ReusableVisual { pack, prior, mut doc, thumb, digest } =
            self.reusable_visual(subject, qualifier)?;
        let root = self.installed_dir().join(&pack.id);
        let image = pack.images.first().ok_or(VisualRejected)?;
        let takes = doc
            .get_mut("takes")
            .and_then(toml::Value::as_array_mut)
            .ok_or(VisualRejected)?;
        let index = takes.len() + 1;
        let take = SoundTake {
            id: format!("{}-take-{index}", pack.id),
            path: format!("take-{index}.{}", info.extension),
            labels: BTreeMap::new(),
            image_id: Some(image.id.clone()),
            duration_ms: info.duration_ms,
            generated: audio.generated,
            provenance: Some(audio.provenance.clone()),
        };
        if prior
            .takes
            .iter()
            .any(|existing| existing.id == take.id || existing.path == take.path)
        {
            return Err(InstallFailed);
        }
        takes.push(toml::Value::try_from(&take).map_err(|_| InstallFailed)?);
        doc.insert("subject".into(), toml::Value::String(pack.subject.clone()));
        doc.insert("title".into(), toml::Value::String(pack.title.clone()));
        doc.insert("pinned".into(), toml::Value::Boolean(pinned || prior.pinned));
        doc.insert(
            "generated".into(),
            toml::Value::Boolean(prior.generated || audio.generated),
        );
        doc.insert("thumb".into(), toml::Value::String("thumb.jpg".into()));
        doc.insert("thumb_sha256".into(), toml::Value::String(sha256_hex(&thumb)));
        let updated = toml::to_string_pretty(&doc).map_err(|_| InstallFailed)?;
        let bytes = dir_size_bytes(&self.staging_dir())
            .saturating_add(dir_size_bytes(&root))
            .saturating_add((audio.bytes.len() + thumb.len() + updated.len()) as u64);
        if bytes > self.budget.staging_cap_bytes {
            return Err(StorageLimit);
        }
        copy_dir_files(&root, stage_path)?;
        drop_stale_legacy_manifest(stage_path)?;
        let path = stage_path.join(&take.path);
        if path.exists() {
            return Err(InstallFailed);
        }
        std::fs::write(&path, &audio.bytes).map_err(|_| InstallFailed)?;
        std::fs::write(stage_path.join("thumb.jpg"), thumb).map_err(|_| InstallFailed)?;
        std::fs::write(stage_path.join("pack.toml"), updated).map_err(|_| InstallFailed)?;
        let mut manifest = verify_staged_pack(stage_path)?;
        if manifest.visual_sha256 != digest
            || std::fs::read(&path).map_err(|_| InstallFailed)? != audio.bytes
        {
            return Err(ChecksumMismatch);
        }
        manifest.total_bytes = dir_size_bytes(stage_path);
        if dir_size_bytes(&self.staging_dir()) > self.budget.staging_cap_bytes {
            return Err(StorageLimit);
        }
        Ok((manifest, prior))
    }

    async fn execute_pipeline(
        &self,
        job_id: &str,
        stage_path: &Path,
        subject: &str,
        qualifier: Option<&str>,
        pinned: bool,
        metadata: &CreatePackMetadata,
    ) -> Result<InstalledPack, SoundCreateFailure> {
        if self.is_cancelled(job_id) {
            return Err(SoundCreateFailure::Cancelled);
        }

        if [Some(subject), qualifier]
            .into_iter()
            .flatten()
            .any(|text| crate::policy::check_family_safe(text).is_err())
        {
            return Err(SoundCreateFailure::PolicyBlocked);
        }
        // After a confirmed billing error, avoid paying for planning or a new
        // recording that cannot be installed. Recheck exact artwork, rights,
        // integrity and safety under the publication locks before any reuse.
        if self.visual_provider.credits_paused() {
            self.reusable_visual(subject, qualifier)?;
        }
        // 0. Optional System 2 SoundAuthor planning (real vs fictional, multilingual metadata,
        //    clean English search queries, generative prompts, portrait framing hint).
        let plan = if self.system2.is_some() && !self.visual_provider.planning_paused() {
            self.job_registry.update_stage(
                job_id,
                JobStatus::Running,
                "Planning visual & sound…",
                0.15,
            );
            self.plan_with_system2(
                subject,
                qualifier,
                metadata.lang.as_deref(),
                &metadata.spoken_languages,
            )
            .await
        } else {
            None
        };
        if self.is_cancelled(job_id) {
            return Err(SoundCreateFailure::Cancelled);
        }

        // For live creation without a curated take, prefer dual-orientation generated
        // visuals (gemini-image) and click-free Nest-grade generated SFX (fal-ai-sfx / elevenlabs)
        // when credentials are configured — even if System 2 planning timed out or was skipped!
        let target_duration_secs = plan
            .as_ref()
            .and_then(|p| p.duration_secs)
            .map(|d| d.clamp(1.95, 5.2));
        let visual_hint = plan
            .as_ref()
            .map(|p| MediaFetchHint {
                search_query: (!p.visual_query.trim().is_empty())
                    .then(|| p.visual_query.trim().to_string()),
                generation_prompt: (!p.visual_prompt.trim().is_empty())
                    .then(|| p.visual_prompt.trim().to_string()),
                prefer_generated: true,
                require_generated: false,
                web_photo_search: false,
                reference_image_bytes: None,
                target_duration_secs: None,
                blocked_pii_names: Vec::new(),
            })
            .unwrap_or_else(|| MediaFetchHint {
                prefer_generated: true,
                ..Default::default()
            });
        let audio_hint = plan
            .as_ref()
            .map(|p| MediaFetchHint {
                search_query: (!p.audio_query.trim().is_empty())
                    .then(|| p.audio_query.trim().to_string()),
                generation_prompt: (!p.audio_prompt.trim().is_empty())
                    .then(|| p.audio_prompt.trim().to_string()),
                prefer_generated: true,
                require_generated: false,
                web_photo_search: false,
                reference_image_bytes: None,
                target_duration_secs,
                blocked_pii_names: Vec::new(),
            })
            .unwrap_or_else(|| MediaFetchHint {
                prefer_generated: true,
                target_duration_secs: Some(3.2),
                ..Default::default()
            });

        // 1. Never start a paid recording until we have an approved visual, or have
        //    verified an exact, already-installed photo after confirmed depletion.
        self.job_registry
            .update_stage(job_id, JobStatus::Running, "Checking artwork…", 0.35);
        let cancelled = || self.is_cancelled(job_id);
        let visual_res = self
            .visual_provider
            .fetch_visual_planned(subject, qualifier, &visual_hint, &cancelled)
            .await;
        if cancelled() {
            return Err(SoundCreateFailure::Cancelled);
        }
        let approved = match visual_res.map_err(|err| SoundCreateFailure::visual(&err)) {
            Ok(visual) => {
                let compact = validate_and_compact_visual_with_thumb(&visual.bytes)
                    .map_err(|_| SoundCreateFailure::VisualRejected)?;
                Some((visual, compact))
            }
            Err(SoundCreateFailure::VisualCreditsDepleted) => {
                if visual_hint
                    .generation_prompt
                    .as_deref()
                    .is_some_and(|text| crate::policy::check_family_safe(text).is_err())
                {
                    return Err(SoundCreateFailure::PolicyBlocked);
                }
                self.reusable_visual(subject, qualifier)?;
                None
            }
            Err(reason) => return Err(reason),
        };
        if cancelled() {
            return Err(SoundCreateFailure::Cancelled);
        }
        // 2. Report recording failures even when the artwork was reused.
        self.job_registry
            .update_stage(job_id, JobStatus::Running, "Creating sound…", 0.65);
        // A known field recording wins over speculative synthesis on the
        // first take. A request for a different take must still be different.
        let audio_res = if !metadata.add_take && crate::sound_source::marmot(subject, qualifier) {
            Ok(AudioAsset {
                bytes: crate::sound_source::MARMOT.to_vec(),
                generated: false,
                provenance: crate::sound_source::MARMOT_SOURCE.into(),
            })
        } else {
            self.audio_provider
                .fetch_audio_planned(subject, qualifier, &audio_hint, &cancelled)
                .await
        };
        if cancelled() || audio_res.as_ref().is_err_and(|err| err == "cancelled") {
            return Err(SoundCreateFailure::Cancelled);
        }
        let mut audio = audio_res.map_err(|err| SoundCreateFailure::audio(&err))?;
        if crate::sound_source::known_spoken(&audio.bytes)
            || crate::sound_source::pronunciation(&audio.provenance)
        {
            return Err(SoundCreateFailure::AudioSpeechDetected);
        }
        let audio_info = validate_audio_bytes(&audio.bytes)
            .map_err(|_| SoundCreateFailure::AudioDecodeFailed)?;

        audio.provenance = crate::cloud_media::sanitize_media_provenance(&audio.provenance);
        let Some((mut visual, compact)) = approved else {
            let (_publication, dir_lock) = self.acquire_publication_locks().await?;
            if cancelled() {
                return Err(SoundCreateFailure::Cancelled);
            }
            let (manifest, pack) = self.stage_take_with_installed_visual(
                stage_path,
                subject,
                qualifier,
                pinned,
                &audio,
                &audio_info,
            )?;
            return self
                .publish_pack(job_id, stage_path, manifest, pack, &dir_lock, true)
                .await;
        };

        visual.provenance = crate::cloud_media::sanitize_media_provenance(&visual.provenance);

        // 3. Estimate the portrait focal point from the previously validated compact image.
        self.job_registry
            .update_stage(job_id, JobStatus::Running, "Validating…", 0.80);
        let (width, height, compact_visual_bytes, visual_ext, visual_format, thumb_bytes_vec) =
            compact;
        let (focal_x, focal_y) = estimate_focal_point_from_bytes(&compact_visual_bytes);
        let portrait_mode = plan
            .as_ref()
            .map(|p| normalize_portrait_mode(&p.portrait_mode))
            .unwrap_or_else(|| "cover".to_string());
        let thumb_bytes = thumb_bytes_vec.len() as u64;

        // 4. Enforce 16 MiB staging cap BEFORE writing/installing (including thumbnail bytes).
        let staged_bytes =
            compact_visual_bytes.len() as u64 + thumb_bytes + audio.bytes.len() as u64 + 4096;
        let current_staging = dir_size_bytes(&self.staging_dir());
        if current_staging + staged_bytes > self.budget.staging_cap_bytes {
            return Err(SoundCreateFailure::StorageLimit);
        }

        // 5. Write files + thumbnail + manifest into staging and re-verify SHA-256 checksums on disk.
        tokio::fs::create_dir_all(stage_path)
            .await
            .map_err(|e| format!("create stage dir: {e}"))?;

        let visual_file = format!("visual.{visual_ext}");
        let thumb_file = "thumb.jpg".to_string();
        let audio_file = format!("audio.{}", audio_info.extension);
        let visual_sha256 = sha256_hex(&compact_visual_bytes);
        let thumb_sha256 = sha256_hex(&thumb_bytes_vec);
        let audio_sha256 = sha256_hex(&audio.bytes);

        let raw_slug = normalize_subject(subject);
        let base_slug = if raw_slug.is_ascii() && !raw_slug.is_empty() {
            raw_slug
        } else {
            plan.as_ref()
                .map(|p| normalize_subject(&p.canonical_id))
                .filter(|s| !s.is_empty() && s.is_ascii())
                .unwrap_or(raw_slug)
        };
        let pack_id = match qualifier.map(normalize_subject).filter(|q| !q.is_empty()) {
            Some(q) => format!("{base_slug}-{q}"),
            None => base_slug,
        };
        let plan_en_title = plan
            .as_ref()
            .and_then(|p| p.titles.get("en"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        let base_title = plan_en_title
            .map(String::from)
            .unwrap_or_else(|| title_case(subject));
        let title = match qualifier.filter(|q| !q.trim().is_empty()) {
            Some(q) => format!("{base_title} ({})", q.trim()),
            None => base_title,
        };

        // Builds may fetch concurrently. Publication acquires both the in-process publication
        // lock and the cross-process packs-dir flock before reading existing manifests (add_take)
        // or mutating the shared LRU budget, archive, installed directory, stock stamp, and index.
        let (_publication, _dir_lock) = self.acquire_publication_locks().await?;
        if self.is_cancelled(job_id) {
            return Err(SoundCreateFailure::Cancelled);
        }
        let existing_dest = self.installed_dir().join(&pack_id);
        let mut toml_images: Vec<SoundImage> = Vec::new();
        let mut toml_takes: Vec<SoundTake> = Vec::new();
        let mut titles: BTreeMap<String, String> = BTreeMap::new();
        let mut aliases_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut pack_meta = SoundPackMeta::default();

        // When adding a new take to an existing pack on disk, carry over existing files (including
        // `photos/remix_*.jpg`) & manifest lists; fail closed if any copy/symlink check fails.
        if metadata.add_take && existing_dest.is_dir() {
            copy_dir_files(&existing_dest, stage_path)?;
            drop_stale_legacy_manifest(stage_path)?;
            if let Ok(prev_toml_raw) = std::fs::read_to_string(existing_dest.join("pack.toml"))
                && let Ok(prev) = toml::from_str::<SoundPackTomlManifest>(&prev_toml_raw)
            {
                titles = prev.titles;
                aliases_map = prev.aliases;
                toml_images = prev.images;
                pack_meta = SoundPackMeta::from_toml(&prev_toml_raw);
                for (index, image) in toml_images.iter_mut().enumerate() {
                    pack_meta.apply_framing(image, pack_meta.images.get(index));
                }
                toml_takes = prev.takes;
            } else if let Ok(prev_entry) = SoundPackEntry::from_pack_dir(&existing_dest) {
                titles = prev_entry.titles;
                for img in prev_entry.images {
                    let rel = Path::new(&img.path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&visual_file)
                        .to_string();
                    toml_images.push(SoundImage {
                        path: rel,
                        thumb_path: img.thumb_path.and_then(|p| {
                            Path::new(&p)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .map(String::from)
                        }),
                        ..img
                    });
                }
                for take in prev_entry.takes {
                    let rel = Path::new(&take.path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&audio_file)
                        .to_string();
                    toml_takes.push(SoundTake { path: rel, ..take });
                }
            }
        }

        if let Some(ref p) = plan {
            for (k, v) in &p.titles {
                let tag = normalize_lang_tag(k);
                if !tag.is_empty() && !v.trim().is_empty() {
                    titles.entry(tag).or_insert_with(|| v.trim().to_string());
                }
            }
            for (k, list) in &p.aliases {
                let tag = normalize_lang_tag(k);
                if !tag.is_empty() {
                    let entry = aliases_map.entry(tag).or_default();
                    for item in list {
                        let clean = item.trim().to_string();
                        if !clean.is_empty() && !entry.contains(&clean) {
                            entry.push(clean);
                        }
                    }
                }
            }
        }
        for (k, v) in &metadata.titles {
            let tag = normalize_lang_tag(k);
            if !tag.is_empty() && !v.trim().is_empty() {
                titles.insert(tag, v.trim().to_string());
            }
        }
        titles.entry("en".into()).or_insert_with(|| title.clone());
        let (default_en, default_he, default_ru) = multilingual_aliases_for(subject);
        for (lang_key, default_str) in [
            ("en", default_en.as_str()),
            ("he", default_he.as_str()),
            ("ru", default_ru.as_str()),
        ] {
            let entry = aliases_map.entry(lang_key.into()).or_default();
            if entry.is_empty() && !default_str.is_empty() {
                for tok in default_str.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    entry.push(tok.to_string());
                }
            }
        }
        for (k, list) in &metadata.aliases {
            let tag = normalize_lang_tag(k);
            if !tag.is_empty() {
                let entry = aliases_map.entry(tag).or_default();
                for item in list {
                    let clean = item.trim().to_string();
                    if !clean.is_empty() && !entry.contains(&clean) {
                        entry.push(clean);
                    }
                }
            }
        }
        // Always include the user's exact spoken subject term in the pack's alias map so
        // non-ASCII requests (e.g. Hebrew/Russian) hit exact lookup immediately after install.
        let req_lang = metadata
            .lang
            .as_deref()
            .map(normalize_lang_tag)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "en".to_string());
        let trimmed_subject = subject.trim().to_string();
        if !trimmed_subject.is_empty() {
            let entry = aliases_map.entry(req_lang).or_default();
            if !entry.iter().any(|s| s.eq_ignore_ascii_case(&trimmed_subject)) {
                entry.push(trimmed_subject);
            }
        }

        let new_img_idx = toml_images.len() + 1;
        let new_take_idx = toml_takes.len() + 1;
        let staged_visual_name = if metadata.add_take && !toml_images.is_empty() {
            format!("visual-{new_img_idx}.{visual_ext}")
        } else {
            visual_file.clone()
        };
        let staged_audio_name = if metadata.add_take && !toml_takes.is_empty() {
            format!("take-{new_take_idx}.{}", audio_info.extension)
        } else {
            audio_file.clone()
        };

        tokio::fs::write(stage_path.join(&staged_visual_name), &compact_visual_bytes)
            .await
            .map_err(|e| format!("write staged visual: {e}"))?;
        if !stage_path.join(&visual_file).exists() {
            tokio::fs::write(stage_path.join(&visual_file), &compact_visual_bytes)
                .await
                .map_err(|e| format!("write staged primary visual: {e}"))?;
        }
        tokio::fs::write(stage_path.join(&thumb_file), &thumb_bytes_vec)
            .await
            .map_err(|e| format!("write staged thumb: {e}"))?;
        tokio::fs::write(stage_path.join(&staged_audio_name), &audio.bytes)
            .await
            .map_err(|e| format!("write staged audio: {e}"))?;
        if !stage_path.join(&audio_file).exists() {
            tokio::fs::write(stage_path.join(&audio_file), &audio.bytes)
                .await
                .map_err(|e| format!("write staged primary audio: {e}"))?;
        }

        let variant_label = plan
            .as_ref()
            .map(|p| p.variant_label.trim())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(subject.trim()))
            .map(String::from);
        let new_img_id = format!("{pack_id}-img-{new_img_idx}");
        let [focal_x, focal_y] = normalize_sound_focal(Some([focal_x, focal_y]));
        toml_images.push(SoundImage {
            id: new_img_id.clone(),
            path: staged_visual_name.clone(),
            thumb_path: Some(thumb_file.clone()),
            caption: None,
            variant_label,
            generated: visual.generated,
            provenance: Some(visual.provenance.clone()),
            focal_x,
            focal_y,
            portrait_mode,
        });
        toml_takes.push(SoundTake {
            id: format!("{pack_id}-take-{new_take_idx}"),
            path: staged_audio_name.clone(),
            labels: BTreeMap::new(),
            image_id: Some(new_img_id),
            duration_ms: audio_info.duration_ms,
            generated: audio.generated,
            provenance: Some(audio.provenance.clone()),
        });

        let resolved_category = plan
            .as_ref()
            .and_then(|p| normalize_pack_category(&p.category))
            .map(String::from)
            .or_else(|| {
                plan.as_ref()
                    .and_then(|p| p.is_fictional.then(|| "fantasy".to_string()))
            })
            .or_else(|| {
                if metadata.add_take && existing_dest.is_dir() {
                    std::fs::read_to_string(existing_dest.join("pack.toml"))
                        .ok()
                        .and_then(|raw| toml::from_str::<SoundPackTomlManifest>(&raw).ok())
                        .and_then(|prev| prev.category)
                        .and_then(|c| normalize_pack_category(&c).map(String::from))
                } else {
                    None
                }
            });
        let mut pack_tags: Vec<String> = Vec::new();
        if let Some(ref p) = plan {
            for t in &p.tags {
                let clean = t.trim().to_ascii_lowercase();
                if !clean.is_empty() && !pack_tags.contains(&clean) {
                    pack_tags.push(clean);
                }
            }
        }
        if let Some(q) = qualifier.map(str::trim).filter(|s| !s.is_empty()) {
            let ql = q.to_ascii_lowercase();
            if !pack_tags.contains(&ql) {
                pack_tags.push(ql);
            }
        }
        let origin_tag = if visual.generated || audio.generated {
            "generated"
        } else {
            "curated"
        };
        if !pack_tags.iter().any(|t| t == origin_tag) {
            pack_tags.push(origin_tag.to_string());
        }

        let toml_manifest = SoundPackTomlManifest {
            schema_version: 2,
            id: pack_id.clone(),
            subject: subject.trim().to_string(),
            title: title.clone(),
            titles,
            aliases: aliases_map,
            qualifier: qualifier
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            category: resolved_category,
            thumb: Some(thumb_file.clone()),
            thumb_sha256: Some(thumb_sha256.clone()),
            tags: pack_tags,
            generated: visual.generated || audio.generated,
            pinned,
            images: toml_images,
            takes: toml_takes,
        };
        let [pack_fx, pack_fy] = normalize_sound_focal(pack_meta.focal.or_else(|| {
            toml_manifest.images.first().map(|img| [img.focal_x, img.focal_y])
        }));
        let manifest_text =
            toml::to_string_pretty(&toml_manifest).map_err(|e| format!("serialize pack.toml: {e}"))?;
        let toml_text = format!(
            "focal = [{:.3}, {:.3}]\n{manifest_text}",
            pack_fx, pack_fy
        );
        tokio::fs::write(stage_path.join("pack.toml"), toml_text.as_bytes())
            .await
            .map_err(|e| format!("write staged pack.toml: {e}"))?;

        let now_ts = now_unix();
        let manifest = PackManifest {
            schema_version: 1,
            id: pack_id.clone(),
            subject: subject.trim().to_string(),
            title: title.clone(),
            qualifier: qualifier
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            generated: visual.generated || audio.generated,
            pinned,
            visual_file: visual_file.clone(),
            thumb_file: Some(thumb_file.clone()),
            audio_file: audio_file.clone(),
            visual_format: visual_format.clone(),
            audio_format: audio_info.format.clone(),
            visual_sha256: if metadata.add_take && stage_path.join(&visual_file).is_file() {
                sha256_hex(&std::fs::read(stage_path.join(&visual_file)).unwrap_or_else(|_| compact_visual_bytes.clone()))
            } else {
                visual_sha256.clone()
            },
            thumb_sha256: Some(thumb_sha256),
            thumb_bytes,
            audio_sha256: if metadata.add_take && stage_path.join(&audio_file).is_file() {
                sha256_hex(&std::fs::read(stage_path.join(&audio_file)).unwrap_or_else(|_| audio.bytes.clone()))
            } else {
                audio_sha256.clone()
            },
            width,
            height,
            sample_rate: audio_info.sample_rate,
            channels: audio_info.channels,
            duration_ms: audio_info.duration_ms,
            provenance_visual: visual.provenance,
            provenance_audio: audio.provenance,
            total_bytes: compact_visual_bytes.len() as u64
                + thumb_bytes
                + audio.bytes.len() as u64
                + toml_text.len() as u64,
            last_used_unix: now_ts,
        };

        // Re-verify staged `pack.toml` + media integrity from staging disk before atomic swap.
        verify_staged_pack(stage_path)?;

        self.publish_pack(job_id, stage_path, manifest, toml_manifest, &_dir_lock, false).await
    }

    async fn publish_pack(
        &self,
        job_id: &str,
        stage_path: &Path,
        manifest: PackManifest,
        pack: SoundPackTomlManifest,
        dir_lock: &crate::stock_packs::StockPacksDirLock,
        reused_visual: bool,
    ) -> Result<InstalledPack, SoundCreateFailure> {
        // Linearize cancellation against irreversible publication (archive, LRU eviction, atomic
        // swap, and stock shadow stamping) under the JobRegistry mutex. The commit fence stays
        // active all the way through terminal `mark_ready` / `mark_failed` so neither concurrent
        // `cancel()` nor `dismiss()` can rewrite a committed install or post-commit failure into
        // `Cancelled`.
        if !self.job_registry.try_begin_commit(job_id) {
            return Err(SoundCreateFailure::Cancelled);
        }

        self.install_verified(stage_path, &manifest, &pack, dir_lock).await?;
        let titles = pack.titles;

        // 10. Turn-ID & Presentation-ID fencing for Ready prompt.
        let (orig_turn, orig_pres) = {
            let jobs = self.jobs.lock().unwrap();
            let rec = jobs.get(job_id).unwrap();
            (rec.origin_turn_id, rec.origin_presentation_id)
        };
        let decision = if self.sessions.can_surface_async_result(orig_turn, orig_pres) {
            ReadyPromptDecision::SurfacePrompt
        } else {
            ReadyPromptDecision::BackgroundInstalledFenced
        };

        Ok(InstalledPack { manifest, titles, ready_decision: decision, reused_visual })
    }

    // Both publication paths use the same lock order, storage budget and swap.
    // Approved Companion packages never register a job or surface a ready prompt.
    async fn install_verified(
        &self,
        stage_path: &Path,
        manifest: &PackManifest,
        pack: &SoundPackTomlManifest,
        dir_lock: &crate::stock_packs::StockPacksDirLock,
    ) -> Result<(), String> {
        let pack_id = &manifest.id;
        // 6. Optional archive sync (before moving staging so archive is always complete & verified).
        let archive_uri = if let Some(ref adir) = self.archive_dir {
            let arch_dest = adir.join(pack_id);
            let arch_tmp = adir.join(format!(".{pack_id}.tmp-{}", uuid::Uuid::new_v4()));
            let result = copy_dir_files(stage_path, &arch_tmp)
                .and_then(|()| publish_archive(&arch_tmp, &arch_dest)
                    .map_err(|e| format!("atomic archive sync: {e}")));
            // After an exchange this path holds the previous archive. On failure it holds staging.
            let _ = std::fs::remove_dir_all(&arch_tmp);
            result?;
            Some(format!("file://{}", arch_dest.display()))
        } else {
            None
        };

        // 7. Enforce 112 MiB installed cap (with 32 MiB reserved for pinned Packs) via LRU eviction
        // of unpinned packs ONLY — preserving SQLite FTS5 rows with `local_path = NULL`!
        self.evict_for_install(manifest.total_bytes, manifest.pinned, pack_id)?;

        // 8. Atomic install directly into `<packs_dir>/<pack_id>` preserving working packs on error.
        let dest = self
            .install_staged_pack_locked(stage_path, manifest, dir_lock)
            .await?;

        self.index_verified(&dest, manifest, pack, archive_uri)
    }

    // A retry may arrive after a successful directory swap but before SQLite
    // or the in-memory catalog was updated. Reconcile from the verified files.
    fn index_verified(
        &self,
        dest: &Path,
        manifest: &PackManifest,
        pack: &SoundPackTomlManifest,
        archive_uri: Option<String>,
    ) -> Result<(), String> {
        let now_ts = manifest.last_used_unix;
        let (default_en, default_he, default_ru) = multilingual_aliases_for(&manifest.subject);
        let SoundPackTomlManifest {
            aliases: aliases_map, tags: pack_tags, category: resolved_category, ..
        } = pack;

        let aliases_en = aliases_map
            .get("en")
            .map(|v| v.join(", "))
            .filter(|s| !s.is_empty())
            .unwrap_or(default_en);
        let aliases_he = aliases_map
            .get("he")
            .map(|v| v.join(", "))
            .filter(|s| !s.is_empty())
            .unwrap_or(default_he);
        let aliases_ru = aliases_map
            .get("ru")
            .map(|v| v.join(", "))
            .filter(|s| !s.is_empty())
            .unwrap_or(default_ru);
        let mut tag_parts = pack_tags.clone();
        if let Some(cat) = resolved_category
            && !tag_parts.iter().any(|t| t == cat)
        {
            tag_parts.push(cat.clone());
        }
        let category_str = resolved_category
            .as_deref()
            .map(crate::state::normalize_pack_category)
            .unwrap_or("everyday")
            .to_string();
        let entry = SoundPackEntry::from_pack_dir(dest)?;
        let variant_labels = entry
            .images
            .iter()
            .flat_map(|img| entry.variant_names(img))
            .collect::<Vec<_>>()
            .join(", ");
        let tags = tag_parts.join(", ");
        self.pack_index.upsert(&PackRecord {
            canonical_id: manifest.id.clone(),
            subject: manifest.subject.clone(),
            title: manifest.title.clone(),
            aliases_en,
            aliases_he,
            aliases_ru,
            qualifier: manifest.qualifier.clone().unwrap_or_default(),
            tags,
            category: category_str,
            duration_ms: manifest.duration_ms,
            play_count: 0,
            created_at_unix: now_ts,
            variant_labels,
            generated: manifest.generated,
            pinned: manifest.pinned,
            size_bytes: manifest.total_bytes,
            last_played_at: manifest.last_used_unix,
            local_path: Some(dest.display().to_string()),
            thumb_path: manifest
                .thumb_file
                .as_deref()
                .map(|tf| dest.join(tf).display().to_string()),
            archive_uri,
            sha256: bundle_sha256(&manifest.visual_sha256, &manifest.audio_sha256),
            visual_format: manifest.visual_format.clone(),
            audio_format: manifest.audio_format.clone(),
        })?;
        self.catalog.register_pack(entry);

        Ok(())
    }

    /// Enforce installed cap & pinned reserve by LRU-evicting unpinned local media files only.
    /// Preserves SQLite `packs` + `packs_fts` metadata rows with `local_path = NULL` (and `archive_uri` intact).
    fn evict_for_install(
        &self,
        incoming_bytes: u64,
        incoming_pinned: bool,
        incoming_id: &str,
    ) -> Result<(), String> {
        let mut installed = self.load_installed_manifests();
        installed.retain(|(m, _)| m.id != incoming_id);

        // Reflect live pin toggles from SQLite `pack_index` so pinning protects Packs immediately.
        for (m, _) in &mut installed {
            if let Ok(Some(rec)) = self.pack_index.get(&m.id) {
                m.pinned = rec.pinned;
            }
        }

        let pinned_bytes: u64 = installed
            .iter()
            .filter(|(m, _)| m.pinned)
            .map(|(m, _)| m.total_bytes)
            .sum();
        let mut unpinned: Vec<(PackManifest, PathBuf)> = installed
            .into_iter()
            .filter(|(m, _)| !m.pinned)
            .collect();
        let mut unpinned_bytes: u64 = unpinned.iter().map(|(m, _)| m.total_bytes).sum();

        let max_unpinned = self
            .budget
            .installed_cap_bytes
            .saturating_sub(pinned_bytes.max(self.budget.pinned_reserve_bytes));

        if incoming_pinned {
            if pinned_bytes + incoming_bytes > self.budget.installed_cap_bytes {
                return Err(format!(
                    "installed cap exceeded by pinned packs ({} + {} > {})",
                    pinned_bytes, incoming_bytes, self.budget.installed_cap_bytes
                ));
            }
        } else if incoming_bytes > max_unpinned {
            return Err(format!(
                "unpinned pack ({incoming_bytes} B) exceeds unpinned budget ({max_unpinned} B; {} B reserved for pins)",
                self.budget.pinned_reserve_bytes
            ));
        }

        // Oldest last_used_unix first (LRU), enriched by SQLite `last_played_at` if newer.
        unpinned.sort_by_key(|(m, _)| {
            let db_ts = self
                .pack_index
                .get(&m.id)
                .ok()
                .flatten()
                .map(|r| r.last_played_at)
                .unwrap_or(0);
            m.last_used_unix.max(db_ts)
        });

        let target_total = self.budget.installed_cap_bytes;
        while (pinned_bytes + unpinned_bytes + incoming_bytes > target_total)
            || (!incoming_pinned && unpinned_bytes + incoming_bytes > max_unpinned)
        {
            if let Some((victim, path)) = unpinned.first().cloned() {
                unpinned.remove(0);
                // An approved package can be the household's only copy. Keep
                // counting its bytes but never evict it without an archive.
                let archive = self.archive_dir.as_ref().map(|dir| dir.join(&victim.id));
                if !reviewed::can_evict(&path, archive.as_deref()) {
                    continue;
                }
                std::fs::remove_dir_all(&path).map_err(|e| format!("evict sound pack: {e}"))?;
                self.catalog.remove_pack(&victim.id);
                // Preserve SQLite FTS5 metadata row + archive_uri with local_path = NULL!
                let _ = self.pack_index.mark_evicted(&victim.id);
                unpinned_bytes = unpinned_bytes.saturating_sub(victim.total_bytes);
            } else {
                return Err(format!(
                    "insufficient installed budget: pinned ({pinned_bytes} B) or unarchived reviewed packs cannot be evicted"
                ));
            }
        }
        Ok(())
    }

    pub fn load_installed_manifests(&self) -> Vec<(PackManifest, PathBuf)> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(self.installed_dir()) else {
            return out;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            if let Some(name) = p.file_name().and_then(|n| n.to_str())
                && (name.starts_with('.') || name == "staging" || name == "archive")
            {
                continue;
            }
            let manifest_path = p.join("manifest.json");
            if let Ok(raw) = std::fs::read_to_string(&manifest_path)
                && let Ok(m) = serde_json::from_str::<PackManifest>(&raw)
            {
                out.push((m, p));
                continue;
            }
            // Account for generated packs written with `pack.toml` only (stock packs with
            // `generated = false` are synced separately and excluded from the 112 MiB cache cap).
            let toml_path = p.join("pack.toml");
            if let Ok(raw) = std::fs::read_to_string(&toml_path)
                && let Ok(tm) = toml::from_str::<SoundPackTomlManifest>(&raw)
                && tm.generated
            {
                let total_bytes = dir_size_bytes(&p);
                let first_img = tm.images.first();
                let first_take = tm.takes.first();
                let last_used_unix = std::fs::metadata(&toml_path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                out.push((
                    PackManifest {
                        schema_version: 2,
                        id: if tm.id.trim().is_empty() {
                            p.file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or_default()
                                .to_string()
                        } else {
                            tm.id
                        },
                        subject: tm.subject,
                        title: tm.title,
                        qualifier: tm.qualifier,
                        generated: true,
                        pinned: tm.pinned,
                        visual_file: first_img.map(|i| i.path.clone()).unwrap_or_default(),
                        thumb_file: tm.thumb,
                        audio_file: first_take.map(|t| t.path.clone()).unwrap_or_default(),
                        visual_format: "jpg".into(),
                        audio_format: "wav".into(),
                        visual_sha256: String::new(),
                        thumb_sha256: None,
                        thumb_bytes: 0,
                        audio_sha256: String::new(),
                        width: MIN_VISUAL_WIDTH,
                        height: MIN_VISUAL_HEIGHT,
                        sample_rate: 24_000,
                        channels: 1,
                        duration_ms: first_take.map(|t| t.duration_ms).unwrap_or(0),
                        provenance_visual: first_img
                            .and_then(|i| i.provenance.clone())
                            .unwrap_or_default(),
                        provenance_audio: first_take
                            .and_then(|t| t.provenance.clone())
                            .unwrap_or_default(),
                        total_bytes,
                        last_used_unix,
                    },
                    p,
                ));
            }
        }
        out
    }
}

pub const MAX_IMAGE_DIMENSION: u32 = 12_000;
pub const MAX_IMAGE_PIXELS: u64 = 64_000_000;

/// Inspect encoded image header dimensions before decoding full pixels to block decompression bombs.
pub fn check_image_header_bounds(bytes: &[u8], label: &str) -> Result<(u32, u32), String> {
    if bytes.is_empty() {
        return Err(format!("invalid or undecodable {label}: empty image payload"));
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("unrecognized {label} header: {e}"))?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|e| format!("invalid {label} header: {e}"))?;
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION
        || height > MAX_IMAGE_DIMENSION
        || (u64::from(width) * u64::from(height)) > MAX_IMAGE_PIXELS
    {
        return Err(format!(
            "{label} dimensions {width}x{height} exceed safe bounds"
        ));
    }
    Ok((width, height))
}

pub(crate) fn resolve_safe_stage_path(stage_dir: &Path, rel: &str) -> Result<PathBuf, String> {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return Err("staged asset path must not be empty".into());
    }
    let rel_path = Path::new(trimmed);
    if rel_path.is_absolute()
        || rel_path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return Err(format!("staged asset path '{rel}' escapes stage directory"));
    }
    let canonical_stage = std::fs::canonicalize(stage_dir)
        .map_err(|e| format!("canonicalize stage dir: {e}"))?;
    let candidate = stage_dir.join(rel_path);
    let canonical_target = std::fs::canonicalize(&candidate)
        .map_err(|e| format!("resolve staged asset '{rel}': {e}"))?;
    if !canonical_target.starts_with(&canonical_stage) {
        return Err(format!(
            "staged asset path '{rel}' escapes stage directory via symlink"
        ));
    }
    Ok(canonical_target)
}

/// Validate decoded image dimensions: MUST be landscape >= 1280x800 and 16:10-compatible.
pub fn validate_visual_bytes(bytes: &[u8]) -> Result<(u32, u32), String> {
    check_image_header_bounds(bytes, "visual asset")?;
    let img = image::load_from_memory(bytes)
        .map_err(|e| format!("invalid or undecodable image asset: {e}"))?;
    let w = img.width();
    let h = img.height();
    if w < h {
        return Err(format!(
            "visual asset must be landscape, got portrait {w}x{h}"
        ));
    }
    if w < MIN_VISUAL_WIDTH || h < MIN_VISUAL_HEIGHT {
        return Err(format!(
            "visual asset {w}x{h} below minimum {MIN_VISUAL_WIDTH}x{MIN_VISUAL_HEIGHT}"
        ));
    }
    let ratio = w as f64 / h as f64;
    if !(MIN_ASPECT_RATIO..=MAX_ASPECT_RATIO).contains(&ratio) {
        return Err(format!(
            "visual asset {w}x{h} aspect ratio {ratio:.2} outside 16:10-compatible range {MIN_ASPECT_RATIO:.2}..={MAX_ASPECT_RATIO:.2}"
        ));
    }
    Ok((w, h))
}

/// Validate visual dimensions, compact PNGs into JPEG (q82), and generate a 320x200 JPEG thumbnail.
pub fn validate_and_compact_visual_with_thumb(
    bytes: &[u8],
) -> Result<(u32, u32, Vec<u8>, String, String, Vec<u8>), String> {
    let format = image::guess_format(bytes)
        .map_err(|e| format!("unknown image format: {e}"))?;
    check_image_header_bounds(bytes, "visual asset")?;
    let img = image::load_from_memory(bytes)
        .map_err(|e| format!("invalid or undecodable image asset: {e}"))?;
    let w = img.width();
    let h = img.height();
    if w < h {
        return Err(format!(
            "visual asset must be landscape, got portrait {w}x{h}"
        ));
    }
    if w < MIN_VISUAL_WIDTH || h < MIN_VISUAL_HEIGHT {
        return Err(format!(
            "visual asset {w}x{h} below minimum {MIN_VISUAL_WIDTH}x{MIN_VISUAL_HEIGHT}"
        ));
    }
    let ratio = w as f64 / h as f64;
    if !(MIN_ASPECT_RATIO..=MAX_ASPECT_RATIO).contains(&ratio) {
        return Err(format!(
            "visual asset {w}x{h} aspect ratio {ratio:.2} outside 16:10-compatible range {MIN_ASPECT_RATIO:.2}..={MAX_ASPECT_RATIO:.2}"
        ));
    }

    // Generate compact 320x200 JPEG thumbnail (~10-25 KB) using Triangle resampling.
    let thumb_rgb = img
        .resize_to_fill(THUMB_WIDTH, THUMB_HEIGHT, FilterType::Triangle)
        .to_rgb8();
    let mut thumb_out = Vec::new();
    let mut thumb_enc = JpegEncoder::new_with_quality(&mut thumb_out, 80);
    thumb_enc
        .encode(
            thumb_rgb.as_raw(),
            thumb_rgb.width(),
            thumb_rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("thumbnail jpeg encode: {e}"))?;

    match format {
        ImageFormat::WebP => Ok((w, h, bytes.to_vec(), "webp".into(), "webp".into(), thumb_out)),
        ImageFormat::Jpeg => Ok((w, h, bytes.to_vec(), "jpg".into(), "jpeg".into(), thumb_out)),
        _ => {
            let rgb = img.to_rgb8();
            let mut out = Vec::new();
            let mut enc = JpegEncoder::new_with_quality(&mut out, 82);
            enc.encode(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::Rgb8,
            )
            .map_err(|e| format!("compact jpeg encode: {e}"))?;
            Ok((w, h, out, "jpg".into(), "jpeg".into(), thumb_out))
        }
    }
}

#[derive(Default, Deserialize)]
pub(crate) struct SoundPackMeta {
    #[serde(default, deserialize_with = "deserialize_sound_focal")]
    focal: Option<[f32; 2]>,
    #[serde(default, alias = "photos")]
    images: Vec<SoundPhotoFraming>,
}

#[derive(Deserialize)]
struct SoundPhotoFraming {
    #[serde(default)]
    id: String,
    focal_x: Option<f32>,
    focal_y: Option<f32>,
}

fn deserialize_sound_focal<'de, D>(deserializer: D) -> Result<Option<[f32; 2]>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(toml::Value::deserialize(deserializer)?.try_into().ok())
}

impl SoundPackMeta {
    pub(crate) fn from_toml(raw: &str) -> Self {
        // A malformed optional framing value must not make a previously playable pack disappear.
        toml::from_str(raw).unwrap_or_default()
    }

    pub(crate) fn apply_installed(&self, pack: &mut SoundPackEntry) {
        pack.focal = self.focal.map(|coords| normalize_sound_focal(Some(coords)));
        let mut frames = BTreeMap::new();
        for (slot, frame) in self.images.iter().enumerate() {
            let id = if frame.id.trim().is_empty() {
                format!("{}-img-{}", pack.id, slot + 1)
            } else {
                frame.id.clone()
            };
            frames.entry(id).or_insert(frame);
        }
        for image in &mut pack.images {
            self.apply_framing(image, frames.get(&image.id).copied());
        }
    }

    fn apply_framing(&self, image: &mut SoundImage, frame: Option<&SoundPhotoFraming>) {
        let [x, y] = normalize_sound_focal(self.focal);
        let coordinate = |explicit: Option<f32>, fallback| {
            explicit.filter(|v| v.is_finite()).map_or(fallback, |v| v.clamp(0.0, 1.0))
        };
        image.focal_x = coordinate(frame.and_then(|f| f.focal_x), x);
        image.focal_y = coordinate(frame.and_then(|f| f.focal_y), y);
    }
}

/// Fast deterministic edge-saliency focal point estimator (`0.0..=1.0`) for portrait framing.
pub fn estimate_focal_point_from_bytes(bytes: &[u8]) -> (f32, f32) {
    if check_image_header_bounds(bytes, "focal point").is_err() {
        return (DEFAULT_SOUND_FOCAL[0], DEFAULT_SOUND_FOCAL[1]);
    }
    let Ok(img) = image::load_from_memory(bytes) else {
        return (DEFAULT_SOUND_FOCAL[0], DEFAULT_SOUND_FOCAL[1]);
    };
    let gray = img.resize_exact(64, 40, FilterType::Triangle).to_luma8();
    let (w, h) = gray.dimensions();
    let mut sum_w = 0.0f64;
    let mut sum_x = 0.0f64;
    let mut sum_y = 0.0f64;
    for y in 1..(h - 1) {
        let ny = y as f64 / (h - 1) as f64;
        // Mild upper-center prior so faces/eyes stay framed naturally.
        let y_prior = 1.0 + 0.25 * (-((ny - 0.25).powi(2)) / 0.14).exp();
        for x in 1..(w - 1) {
            let nx = x as f64 / (w - 1) as f64;
            let gx = (gray.get_pixel(x + 1, y)[0] as i32 - gray.get_pixel(x - 1, y)[0] as i32).abs();
            let gy = (gray.get_pixel(x, y + 1)[0] as i32 - gray.get_pixel(x, y - 1)[0] as i32).abs();
            let grad = (gx + gy) as f64;
            let x_prior = 1.0 + 0.15 * (-((nx - 0.50).powi(2)) / 0.18).exp();
            let weight = grad * x_prior * y_prior;
            sum_w += weight;
            sum_x += weight * nx;
            sum_y += weight * ny;
        }
    }
    if sum_w <= 1e-6 {
        return (DEFAULT_SOUND_FOCAL[0], DEFAULT_SOUND_FOCAL[1]);
    }
    let fx = (sum_x / sum_w).clamp(0.15, 0.85) as f32;
    let fy = (sum_y / sum_w).clamp(0.15, 0.85) as f32;
    (fx, fy)
}

/// Validate visual dimensions and compact PNGs into JPEG (q82) while keeping WebP/JPEG compact.
pub fn validate_and_compact_visual(
    bytes: &[u8],
) -> Result<(u32, u32, Vec<u8>, String, String), String> {
    let (w, h, compact, ext, fmt, _) = validate_and_compact_visual_with_thumb(bytes)?;
    Ok((w, h, compact, ext, fmt))
}

/// Read the exact bytes that will be decoded for playback. Repeat the
/// fingerprint check here because replay and games can outlive a disk scan.
pub fn read_sound_effect(path: &Path) -> Result<Vec<u8>, String> {
    let bytes = std::fs::read(path).map_err(|_| "missing sound recording")?;
    if crate::sound_source::known_spoken(&bytes) || crate::sound_source::blocked_file_name(path) {
        return Err(SoundCreateFailure::AudioSpeechDetected.code().into());
    }
    Ok(bytes)
}

/// Validate audio bytes supporting both compact `OggS` (Opus/Ogg) and `RIFF`/`WAVE` PCM16.
pub fn validate_audio_bytes(bytes: &[u8]) -> Result<AudioInfo, String> {
    if bytes.len() >= 4 && &bytes[0..4] == b"OggS" {
        return validate_ogg_opus_bytes(bytes);
    }
    let wav = validate_wav_bytes(bytes)?;
    Ok(AudioInfo {
        format: "wav".into(),
        extension: "wav".into(),
        sample_rate: wav.sample_rate,
        channels: wav.channels,
        duration_ms: wav.duration_ms,
    })
}

/// Validate compact Ogg/Opus container (`OggS` page capture pattern + `OpusHead` or audio payload).
pub fn validate_ogg_opus_bytes(bytes: &[u8]) -> Result<AudioInfo, String> {
    if bytes.len() < 32 || &bytes[0..4] != b"OggS" {
        return Err("invalid OggS header".into());
    }
    if bytes[4] != 0 {
        return Err(format!("unsupported Ogg version {}", bytes[4]));
    }
    let page_segments = bytes[26] as usize;
    let payload_start = 27 + page_segments;
    if page_segments == 0 || payload_start >= bytes.len() {
        return Err("truncated Ogg page segment table".into());
    }
    let payload = &bytes[payload_start..];
    // Scan the last valid OggS page granule position for accurate duration when multi-page.
    let last_granule = bytes
        .windows(4)
        .enumerate()
        .rev()
        .find_map(|(pos, w)| {
            if w == b"OggS" && pos + 14 <= bytes.len() && bytes[pos + 4] == 0 {
                let g = i64::from_le_bytes(bytes[pos + 6..pos + 14].try_into().ok()?);
                (g > 0).then_some(g as u64)
            } else {
                None
            }
        });
    if payload.len() >= 19 && &payload[0..8] == b"OpusHead" {
        let channels = payload[9].max(1) as u16;
        let pre_skip = u16::from_le_bytes(payload[10..12].try_into().unwrap()) as u64;
        let sample_rate = u32::from_le_bytes(payload[12..16].try_into().unwrap());
        let rate = if sample_rate >= 8000 { sample_rate } else { 48_000 };
        let est_ms = last_granule
            .map(|g| (g.saturating_sub(pre_skip) * 1000) / 48_000)
            .filter(|&ms| ms > 0)
            .unwrap_or_else(|| ((bytes.len() as u64 * 8) / 24).max(100));
        if est_ms > MAX_SFX_DURATION_MS {
            return Err(format!(
                "Ogg/Opus duration {est_ms} ms exceeds Nest-grade SFX ceiling ({MAX_SFX_DURATION_MS} ms)"
            ));
        }
        return Ok(AudioInfo {
            format: "opus".into(),
            extension: "ogg".into(),
            sample_rate: rate,
            channels,
            duration_ms: est_ms,
        });
    }
    let est_ms = last_granule
        .map(|g| (g * 1000) / 48_000)
        .filter(|&ms| ms > 0)
        .unwrap_or_else(|| ((bytes.len() as u64 * 8) / 24).max(100));
    if est_ms > MAX_SFX_DURATION_MS {
        return Err(format!(
            "Ogg duration {est_ms} ms exceeds Nest-grade SFX ceiling ({MAX_SFX_DURATION_MS} ms)"
        ));
    }
    Ok(AudioInfo {
        format: "ogg".into(),
        extension: "ogg".into(),
        sample_rate: 48_000,
        channels: 1,
        duration_ms: est_ms,
    })
}

/// Validate RIFF/WAVE PCM header and non-empty frames.
pub fn validate_wav_bytes(bytes: &[u8]) -> Result<WavInfo, String> {
    if bytes.len() < 44 {
        return Err("WAV payload too short (<44 bytes)".into());
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("invalid WAV magic (expected RIFF/WAVE)".into());
    }
    let mut offset = 12usize;
    let mut sample_rate = 0u32;
    let mut channels = 0u16;
    let mut bits_per_sample = 0u16;
    let mut audio_format = 0u16;
    let mut data_bytes = 0usize;
    let mut found_fmt = false;
    let mut found_data = false;

    while offset + 8 <= bytes.len() {
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_size =
            u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        offset += 8;
        if offset + chunk_size > bytes.len() {
            return Err("truncated WAV chunk".into());
        }
        if chunk_id == b"fmt " {
            if chunk_size < 16 {
                return Err("invalid WAV fmt chunk".into());
            }
            audio_format = u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap());
            channels = u16::from_le_bytes(bytes[offset + 2..offset + 4].try_into().unwrap());
            sample_rate = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap());
            bits_per_sample =
                u16::from_le_bytes(bytes[offset + 14..offset + 16].try_into().unwrap());
            found_fmt = true;
        } else if chunk_id == b"data" {
            data_bytes = chunk_size;
            found_data = true;
        }
        offset += chunk_size + (chunk_size % 2);
    }

    if !found_fmt || !found_data {
        return Err("WAV missing fmt or data chunk".into());
    }
    if audio_format != 1 {
        return Err(format!(
            "WAV must be linear PCM (format=1), got {audio_format}"
        ));
    }
    if channels == 0 || sample_rate < 8000 || bits_per_sample != 16 {
        return Err(format!(
            "unsupported WAV PCM format: rate={sample_rate}, ch={channels}, bits={bits_per_sample}"
        ));
    }
    if data_bytes == 0 || data_bytes % (channels as usize * 2) != 0 {
        return Err("WAV contains no valid PCM16 frames".into());
    }
    let bytes_per_sec = sample_rate as u64 * channels as u64 * 2;
    let duration_ms = (data_bytes as u64 * 1000) / bytes_per_sec.max(1);
    if duration_ms == 0 {
        return Err("WAV duration must be > 0 ms".into());
    }
    if duration_ms > MAX_SFX_DURATION_MS {
        return Err(format!(
            "WAV duration {duration_ms} ms exceeds Nest-grade SFX ceiling ({MAX_SFX_DURATION_MS} ms)"
        ));
    }
    Ok(WavInfo {
        sample_rate,
        channels,
        bits_per_sample,
        data_bytes,
        duration_ms,
    })
}

/// Removes a legacy v1 `manifest.json` carried into staging from an installed hybrid pack.
///
/// WHY: staging rewrites `thumb.jpg` and `pack.toml` only, so a carried-over v1 manifest keeps
/// the previous thumbnail SHA-256 and would fail verification (`sounds.different` on hybrid packs).
fn drop_stale_legacy_manifest(stage_dir: &Path) -> Result<(), String> {
    match std::fs::remove_file(stage_dir.join("manifest.json")) {
        Ok(()) => {
            log::info!(event = "sounds_legacy_manifest_dropped"; "Dropped stale legacy manifest");
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("remove stale staged manifest.json: {e}")),
    }
}

/// Verify staged Pack manifest (`pack.toml` primary, legacy `manifest.json` fallback),
/// file presence, dimensions, audio validity, and SHA-256 checksums on disk.
pub fn verify_staged_pack(stage_dir: &Path) -> Result<PackManifest, String> {
    let legacy_json = stage_dir.join("manifest.json");
    // INVARIANT: `pack.toml` wins when both exist, matching `SoundPackEntry::from_pack_dir`.
    if legacy_json.is_file() && !stage_dir.join("pack.toml").is_file() {
        let raw = std::fs::read_to_string(&legacy_json)
            .map_err(|e| format!("read staged manifest: {e}"))?;
        let manifest: PackManifest =
            serde_json::from_str(&raw).map_err(|e| format!("parse staged manifest: {e}"))?;
        if manifest.schema_version != 1 || manifest.id.is_empty() || manifest.subject.is_empty() {
            return Err("invalid pack manifest schema".into());
        }
        let visual_path = resolve_safe_stage_path(stage_dir, &manifest.visual_file)
            .map_err(|e| format!("read staged visual: {e}"))?;
        let audio_path = resolve_safe_stage_path(stage_dir, &manifest.audio_file)
            .map_err(|e| format!("read staged audio: {e}"))?;
        let visual_bytes =
            std::fs::read(&visual_path).map_err(|e| format!("read staged visual: {e}"))?;
        let audio_bytes =
            std::fs::read(&audio_path).map_err(|e| format!("read staged audio: {e}"))?;
        if sha256_hex(&visual_bytes) != manifest.visual_sha256 {
            return Err("visual SHA-256 checksum mismatch".into());
        }
        if sha256_hex(&audio_bytes) != manifest.audio_sha256 {
            return Err("audio SHA-256 checksum mismatch".into());
        }
        if let Some(ref tf) = manifest.thumb_file {
            let thumb_path = resolve_safe_stage_path(stage_dir, tf)
                .map_err(|e| format!("read staged thumb: {e}"))?;
            let tb = std::fs::read(&thumb_path).map_err(|e| format!("read staged thumb: {e}"))?;
            if let Some(ref expected_sha) = manifest.thumb_sha256
                && sha256_hex(&tb) != *expected_sha
            {
                return Err("thumbnail SHA-256 checksum mismatch".into());
            }
            check_image_header_bounds(&tb, "staged thumbnail")?;
            let timg = image::load_from_memory(&tb)
                .map_err(|e| format!("invalid staged thumbnail: {e}"))?;
            if timg.width() != THUMB_WIDTH || timg.height() != THUMB_HEIGHT {
                return Err(format!(
                    "thumbnail dimensions {}x{} do not match {THUMB_WIDTH}x{THUMB_HEIGHT}",
                    timg.width(),
                    timg.height()
                ));
            }
        }
        let (w, h) = validate_visual_bytes(&visual_bytes)?;
        if w != manifest.width || h != manifest.height {
            return Err("manifest dimensions do not match decoded visual".into());
        }
        crate::sound_source::verify_takes(stage_dir, &[])?;
        if crate::sound_source::pronunciation(&manifest.provenance_audio)
            || crate::sound_source::known_spoken(&audio_bytes)
        {
            return Err("rejected Sound Pack recording".into());
        }
        let _ = validate_audio_bytes(&audio_bytes)?;
        return Ok(manifest);
    }

    let toml_path = stage_dir.join("pack.toml");
    let raw = std::fs::read_to_string(&toml_path)
        .map_err(|e| format!("read staged pack.toml: {e}"))?;
    let parsed: SoundPackTomlManifest =
        toml::from_str(&raw).map_err(|e| format!("parse staged pack.toml: {e}"))?;
    if parsed.id.trim().is_empty() || parsed.subject.trim().is_empty() {
        return Err("invalid pack.toml schema".into());
    }
    if parsed.tags.iter().any(|tag| tag == "companion-reviewed") {
        reviewed::verify_assets(stage_dir, &raw, &parsed)?;
    }
    let visual_rel = parsed
        .images
        .first()
        .map(|i| i.path.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "pack.toml missing primary visual".to_string())?;
    let audio_rel = parsed
        .takes
        .first()
        .map(|t| t.path.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "pack.toml missing primary audio".to_string())?;
    let visual_path = resolve_safe_stage_path(stage_dir, visual_rel)
        .map_err(|e| format!("read staged visual: {e}"))?;
    let audio_path = resolve_safe_stage_path(stage_dir, audio_rel)
        .map_err(|e| format!("read staged audio: {e}"))?;
    let visual_bytes =
        std::fs::read(&visual_path).map_err(|e| format!("read staged visual: {e}"))?;
    let audio_bytes =
        std::fs::read(&audio_path).map_err(|e| format!("read staged audio: {e}"))?;
    let (width, height) = validate_visual_bytes(&visual_bytes)?;
    crate::sound_source::verify_takes(stage_dir, &parsed.takes)?;
    let audio_info = validate_audio_bytes(&audio_bytes)?;

    let mut thumb_bytes = 0u64;
    let mut thumb_sha256_actual: Option<String> = None;
    if let Some(ref tf) = parsed.thumb {
        let thumb_path = resolve_safe_stage_path(stage_dir, tf)
            .map_err(|e| format!("read staged thumb: {e}"))?;
        let tb = std::fs::read(&thumb_path).map_err(|e| format!("read staged thumb: {e}"))?;
        let actual = sha256_hex(&tb);
        if let Some(ref expected) = parsed.thumb_sha256
            && actual != *expected
        {
            return Err("thumbnail SHA-256 checksum mismatch".into());
        }
        check_image_header_bounds(&tb, "staged thumbnail")?;
        let timg = image::load_from_memory(&tb)
            .map_err(|e| format!("invalid staged thumbnail: {e}"))?;
        // The v2 stock builder writes a checksummed 360×225 WebP. Keep
        // its original artwork when extending or rehydrating those packs.
        let stock_thumbnail = parsed.schema_version == 2
            && tf == "thumb.webp"
            && parsed.thumb_sha256.is_some()
            && (timg.width(), timg.height()) == (360, 225)
            && image::guess_format(&tb).ok() == Some(ImageFormat::WebP);
        if !stock_thumbnail && (timg.width(), timg.height()) != (THUMB_WIDTH, THUMB_HEIGHT) {
            return Err(format!(
                "thumbnail dimensions {}x{} do not match {THUMB_WIDTH}x{THUMB_HEIGHT} or stock WebP",
                timg.width(),
                timg.height()
            ));
        }
        thumb_bytes = tb.len() as u64;
        thumb_sha256_actual = Some(actual);
    }

    let visual_format = Path::new(visual_rel)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("jpg")
        .to_ascii_lowercase();
    let total_bytes =
        visual_bytes.len() as u64 + audio_bytes.len() as u64 + thumb_bytes + raw.len() as u64;
    Ok(PackManifest {
        schema_version: 1,
        id: parsed.id,
        subject: parsed.subject,
        title: parsed.title,
        qualifier: parsed.qualifier,
        generated: parsed.generated,
        pinned: parsed.pinned,
        visual_file: visual_rel.to_string(),
        thumb_file: parsed.thumb,
        audio_file: audio_rel.to_string(),
        visual_format,
        audio_format: audio_info.format,
        visual_sha256: sha256_hex(&visual_bytes),
        thumb_sha256: thumb_sha256_actual,
        thumb_bytes,
        audio_sha256: sha256_hex(&audio_bytes),
        width,
        height,
        sample_rate: audio_info.sample_rate,
        channels: audio_info.channels,
        duration_ms: audio_info.duration_ms,
        provenance_visual: parsed
            .images
            .first()
            .and_then(|i| i.provenance.clone())
            .unwrap_or_default(),
        provenance_audio: parsed
            .takes
            .first()
            .and_then(|t| t.provenance.clone())
            .unwrap_or_default(),
        total_bytes,
        last_used_unix: now_unix(),
    })
}

/// Encode a solid RGB PNG of arbitrary dimensions.
pub fn encode_solid_png(width: u32, height: u32, rgb: [u8; 3]) -> Result<Vec<u8>, String> {
    let img = RgbImage::from_pixel(width, height, Rgb(rgb));
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, ImageFormat::Png)
        .map_err(|e| format!("encode png: {e}"))?;
    Ok(buf.into_inner())
}

/// Encode a compact JPEG of arbitrary dimensions at `quality` (1..=100).
pub fn encode_solid_jpeg(
    width: u32,
    height: u32,
    rgb: [u8; 3],
    quality: u8,
) -> Result<Vec<u8>, String> {
    let img = RgbImage::from_pixel(width, height, Rgb(rgb));
    let mut out = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut out, quality);
    enc.encode(
        img.as_raw(),
        width,
        height,
        image::ExtendedColorType::Rgb8,
    )
    .map_err(|e| format!("encode jpeg: {e}"))?;
    Ok(out)
}

/// Construct a minimal valid Ogg/Opus (`OggS` + `OpusHead`) fixture for compact audio tests.
pub fn encode_minimal_ogg_opus_fixture(sample_rate: u32, channels: u8, payload_len: usize) -> Vec<u8> {
    let mut opus_head = Vec::with_capacity(19);
    opus_head.extend_from_slice(b"OpusHead");
    opus_head.push(1); // version
    opus_head.push(channels.max(1));
    opus_head.extend_from_slice(&312u16.to_le_bytes()); // pre-skip
    opus_head.extend_from_slice(&sample_rate.to_le_bytes());
    opus_head.extend_from_slice(&0i16.to_le_bytes()); // output gain
    opus_head.push(0); // mapping family

    let extra_len = payload_len.max(64).min(200);
    let mut out = Vec::with_capacity(28 + opus_head.len() + extra_len);
    out.extend_from_slice(b"OggS");
    out.push(0); // version
    out.push(2); // BOS
    out.extend_from_slice(&0u64.to_le_bytes()); // granule
    out.extend_from_slice(&1u32.to_le_bytes()); // serial
    out.extend_from_slice(&0u32.to_le_bytes()); // seq
    out.extend_from_slice(&0u32.to_le_bytes()); // crc placeholder
    out.push(2); // 2 segments
    out.push(opus_head.len() as u8);
    out.push(extra_len as u8);
    out.extend_from_slice(&opus_head);
    out.resize(out.len() + extra_len, 0x55);
    let crc = crate::music_pinned::ogg_crc32(&out);
    out[22..26].copy_from_slice(&crc.to_le_bytes());
    out
}

/// Encode signed 16-bit PCM samples as a standard RIFF/WAVE file.
pub fn encode_pcm16_wav(samples: &[i16], sample_rate: u32, channels: u16) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let byte_rate = sample_rate * channels as u32 * 2;
    let block_align = channels * 2;
    let riff_size = 36 + data_bytes;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

pub fn bundle_sha256(visual_sha: &str, audio_sha: &str) -> String {
    sha256_hex(format!("{visual_sha}:{audio_sha}").as_bytes())
}

/// Directory replacement must switch two nonempty directories without an unlink window.
fn publish_archive(staged: &Path, destination: &Path) -> std::io::Result<()> {
    if !destination.try_exists()? {
        return std::fs::rename(staged, destination);
    }
    use std::ffi::{CString, c_char, c_int};
    use std::os::unix::ffi::OsStrExt;
    let src = CString::new(staged.as_os_str().as_bytes())?;
    let dst = CString::new(destination.as_os_str().as_bytes())?;
    #[cfg(target_os = "linux")]
    let rc = {
        unsafe extern "C" {
            fn renameat2(oldfd: c_int, old: *const c_char, newfd: c_int, new: *const c_char, flags: u32) -> c_int;
        }
        // AT_FDCWD and RENAME_EXCHANGE. Both C strings remain live across the syscall.
        unsafe { renameat2(-100, src.as_ptr(), -100, dst.as_ptr(), 2) }
    };
    #[cfg(target_vendor = "apple")]
    let rc = {
        unsafe extern "C" {
            fn renamex_np(old: *const c_char, new: *const c_char, flags: u32) -> c_int;
        }
        // RENAME_SWAP is Darwin's atomic directory exchange (macOS + iOS).
        unsafe { renamex_np(src.as_ptr(), dst.as_ptr(), 2) }
    };
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    return Err(std::io::ErrorKind::Unsupported.into());
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

fn copy_dir_files(src: &Path, dst: &Path) -> Result<(), String> {
    if !std::fs::symlink_metadata(src).is_ok_and(|meta| meta.is_dir()) {
        return Err("expected a real pack directory".into());
    }
    std::fs::create_dir_all(dst).map_err(|e| format!("create dir {}: {e}", dst.display()))?;
    for entry in std::fs::read_dir(src).map_err(|e| format!("read dir {}: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("read pack directory entry: {e}"))?;
        let p = entry.path();
        let meta = std::fs::symlink_metadata(&p).map_err(|e| format!("stat {}: {e}", p.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("symlink '{}' forbidden in pack directory", p.display()));
        }
        if meta.is_file() {
            std::fs::copy(&p, dst.join(entry.file_name()))
                .map_err(|e| format!("copy {}: {e}", p.display()))?;
        } else if meta.is_dir() {
            copy_dir_files(&p, &dst.join(entry.file_name()))?;
        }
    }
    Ok(())
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_dir() {
                    total = total.saturating_add(dir_size_bytes(&entry.path()));
                } else if meta.is_file() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn title_case(s: &str) -> String {
    let trimmed = s.trim();
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod credit_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    struct SlowVisualProvider(Duration);
    #[async_trait]
    impl VisualProvider for SlowVisualProvider {
        async fn fetch_visual(
            &self,
            _subject: &str,
            _qualifier: Option<&str>,
        ) -> Result<VisualAsset, String> {
            tokio::time::sleep(self.0).await;
            Ok(VisualAsset {
                bytes: encode_solid_png(1280, 800, [20, 20, 30])?,
                extension: "png".into(),
                generated: true,
                provenance: "slow-fixture".into(),
            })
        }
    }

    struct OggAudioProvider;
    #[async_trait]
    impl AudioProvider for OggAudioProvider {
        async fn fetch_audio(
            &self,
            _subject: &str,
            _qualifier: Option<&str>,
        ) -> Result<AudioAsset, String> {
            Ok(AudioAsset {
                bytes: encode_minimal_ogg_opus_fixture(48_000, 1, 128),
                generated: true,
                provenance: "fixture-ogg-opus".into(),
            })
        }
    }

    #[tokio::test]
    async fn rejects_portrait_and_small_assets_like_254x660_and_compacts_valid_png_to_jpeg() {
        let portrait = encode_solid_png(254, 660, [50, 50, 50]).unwrap();
        let err = validate_visual_bytes(&portrait).unwrap_err();
        assert!(err.contains("landscape"), "expected landscape error, got: {err}");

        let square = encode_solid_png(1280, 1280, [50, 50, 50]).unwrap();
        let err = validate_visual_bytes(&square).unwrap_err();
        assert!(err.contains("aspect ratio"), "expected aspect error, got: {err}");

        let tiny = encode_solid_png(640, 400, [50, 50, 50]).unwrap();
        let err = validate_visual_bytes(&tiny).unwrap_err();
        assert!(err.contains("below minimum"), "expected min-size error, got: {err}");

        let ok_png = encode_solid_png(1280, 800, [10, 12, 16]).unwrap();
        let (w, h, compact, ext, fmt) = validate_and_compact_visual(&ok_png).unwrap();
        assert_eq!((w, h), (1280, 800));
        assert_eq!(ext, "jpg");
        assert_eq!(fmt, "jpeg");
        assert!(!compact.is_empty());

        let ogg = encode_minimal_ogg_opus_fixture(48_000, 1, 128);
        let ainfo = validate_audio_bytes(&ogg).unwrap();
        assert_eq!(ainfo.format, "opus");
        assert_eq!(ainfo.extension, "ogg");
    }

    #[test]
    fn archive_exchange_preserves_previous_directory_on_failure() {
        let dir = tempdir().unwrap();
        let dest = dir.path().join("duck");
        let staged = dir.path().join("staged");
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(dest.join("take"), b"old").unwrap();
        assert!(publish_archive(&staged, &dest).is_err());
        assert_eq!(std::fs::read(dest.join("take")).unwrap(), b"old");
        std::fs::create_dir(&staged).unwrap();
        std::fs::write(staged.join("take"), b"new").unwrap();
        publish_archive(&staged, &dest).unwrap();
        assert_eq!(std::fs::read(dest.join("take")).unwrap(), b"new");
        assert_eq!(std::fs::read(staged.join("take")).unwrap(), b"old");
    }

    #[tokio::test]
    async fn cancelled_job_cannot_remove_retry_dedup_entry() {
        let dir = tempdir().unwrap();
        let pipeline = Arc::new(SoundsPipeline::new(
            dir.path(), None, PackBudget::default(),
            Arc::new(SlowVisualProvider(Duration::from_secs(5))), Arc::new(OggAudioProvider),
            Arc::new(SoundsCatalog::with_default_packs()), Arc::new(PackIndex::open_in_memory().unwrap()),
            Arc::new(SessionManager::default()), Arc::new(JobRegistry::new()),
        ).unwrap());
        // No yield on this current-thread runtime until both jobs have registered.
        let (a, _) = pipeline.enqueue_create("duck", None, false).unwrap();
        pipeline.job_registry.cancel(&a.job_id).unwrap();
        let (b, reused) = pipeline.enqueue_create("duck", None, false).unwrap();
        assert!(!reused);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(pipeline.job_status(&a.job_id).unwrap().state, CreateJobState::Cancelled) {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        let (c, reused) = pipeline.enqueue_create("duck", None, false).unwrap();
        assert!(reused);
        assert_eq!(b.job_id, c.job_id);
    }

    #[tokio::test]
    async fn deduplicates_pending_jobs_and_fences_ready_prompt() {
        let dir = tempdir().unwrap();
        let catalog = Arc::new(SoundsCatalog::with_default_packs());
        let pack_index = Arc::new(PackIndex::open_in_memory().unwrap());
        let sessions = Arc::new(SessionManager::default());
        let _t1 = sessions.begin_turn();
        let _p1 = sessions.begin_presentation();

        let pipeline = Arc::new(
            SoundsPipeline::new(
                dir.path(),
                None,
                PackBudget::default(),
                Arc::new(SlowVisualProvider(Duration::from_millis(80))),
                Arc::new(OggAudioProvider),
                catalog.clone(),
                pack_index.clone(),
                sessions.clone(),
                Arc::new(JobRegistry::new()),
            )
            .unwrap(),
        );

        let (j1, coalesced1) = pipeline
            .enqueue_create("duck", Some("in a cave"), false)
            .unwrap();
        let (j2, coalesced2) = pipeline
            .enqueue_create("Duck", Some("in a cave"), false)
            .unwrap();
        assert!(!coalesced1);
        assert!(coalesced2);
        assert_eq!(j1.job_id, j2.job_id);

        // Advance turn while job is in flight -> ready prompt MUST be fenced!
        let _t2 = sessions.begin_turn();
        let mut done = pipeline.job_status(&j1.job_id).unwrap();
        for _ in 0..300 {
            done = pipeline.job_status(&j1.job_id).unwrap();
            if !matches!(done.state, CreateJobState::Pending) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            matches!(done.state, CreateJobState::Installed),
            "state={:?} err={:?}",
            done.state,
            done.error
        );
        assert_eq!(
            done.ready_decision,
            Some(ReadyPromptDecision::BackgroundInstalledFenced)
        );
        assert!(catalog.find_pack("duck", Some("in a cave")).is_some());
        // Verify SQLite FTS5 indexed the newly created pack with compact formats.
        let hit = pack_index
            .search("in a cave", 5)
            .unwrap()
            .matches
            .into_iter()
            .find(|m| m.canonical_id == "duck-in-a-cave")
            .unwrap();
        assert_eq!(hit.visual_format, "jpeg");
        assert_eq!(hit.audio_format, "opus");
    }

    #[tokio::test]
    async fn lru_eviction_preserves_fts5_metadata_and_archive_rehydrates_cleanly() {
        let dir = tempdir().unwrap();
        let archive_dir = dir.path().join("archive");
        // Create an orphan staging directory to verify crash-recovery cleanup.
        std::fs::create_dir_all(dir.path().join("staging/orphan-crash")).unwrap();
        std::fs::write(dir.path().join("staging/orphan-crash/part"), b"junk").unwrap();

        let catalog = Arc::new(SoundsCatalog::with_default_packs());
        let pack_index = Arc::new(PackIndex::open(&dir.path().join("packs.db")).unwrap());
        let sessions = Arc::new(SessionManager::default());
        let _ = sessions.begin_turn();

        // Compact 1280x800 q82 JPEG (~28.5 KiB) + Ogg/Opus (~175 B) + manifest (~650 B) ≈ ~29.5 KiB per pack.
        // Budget: 100 KiB installed, 35 KiB pinned reserve -> allows 1 pinned + 2 unpinned before LRU eviction!
        let pipeline = Arc::new(
            SoundsPipeline::new(
                dir.path(),
                Some(archive_dir.clone()),
                PackBudget {
                    staging_cap_bytes: STAGING_CAP_BYTES,
                    installed_cap_bytes: 115_000,
                    pinned_reserve_bytes: 38_000,
                },
                Arc::new(FixtureVisualProvider::default()),
                Arc::new(OggAudioProvider),
                catalog.clone(),
                pack_index.clone(),
                sessions,
                Arc::new(JobRegistry::new()),
            )
            .unwrap(),
        );
        // Orphan staging dir must have been cleaned on startup.
        assert!(!dir.path().join("staging/orphan-crash").exists());

        // Install 1 pinned pack + 3 unpinned packs, forcing LRU eviction of `frog`.
        let p_pin = pipeline.create_and_wait("owl", None, true).await.unwrap();
        assert!(matches!(p_pin.state, CreateJobState::Installed), "{p_pin:?}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let p_u1 = pipeline.create_and_wait("frog", None, false).await.unwrap();
        assert!(matches!(p_u1.state, CreateJobState::Installed), "{p_u1:?}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let p_u2 = pipeline.create_and_wait("whale", None, false).await.unwrap();
        assert!(matches!(p_u2.state, CreateJobState::Installed), "{p_u2:?}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let p_u3 = pipeline.create_and_wait("wolf", None, false).await.unwrap();
        assert!(matches!(p_u3.state, CreateJobState::Installed), "{p_u3:?}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let p_u4 = pipeline.create_and_wait("alien", Some("underwater"), false).await.unwrap();
        assert!(matches!(p_u4.state, CreateJobState::Installed), "{p_u4:?}");

        let installed_ids: Vec<String> = pipeline
            .load_installed_manifests()
            .into_iter()
            .map(|(m, _)| m.id)
            .collect();
        assert!(
            installed_ids.contains(&"owl".to_string()),
            "pinned pack must never be evicted; installed={installed_ids:?}"
        );
        assert!(
            !installed_ids.contains(&"frog".to_string()),
            "oldest unpinned pack should be LRU-evicted; installed={installed_ids:?}"
        );

        // CRITICAL: SQLite FTS5 metadata row for evicted `frog` is STILL preserved with local_path = NULL!
        let frog_row = pack_index.get("frog").unwrap().unwrap();
        assert!(frog_row.local_path.is_none(), "evicted pack must have local_path = NULL");
        assert!(frog_row.archive_uri.is_some(), "archive_uri must stay intact");

        let fts_res = pack_index.search("צפרדע", 5).unwrap(); // Hebrew for frog!
        let frog_hit = fts_res
            .matches
            .iter()
            .find(|m| m.canonical_id == "frog")
            .expect("FTS5 must still find evicted pack via Hebrew alias");
        assert!(!frog_hit.local_cached);
        assert!(frog_hit.archived);

        // Re-hydrate `frog` atomically from archive without regenerating!
        let rehydrated = pipeline.rehydrate_from_archive("frog").await.unwrap();
        assert_eq!(rehydrated.id, "frog");
        let frog_after = pack_index.get("frog").unwrap().unwrap();
        assert!(frog_after.local_path.is_some(), "local_path restored after rehydration");
        assert!(catalog.get_pack("frog").is_some());
    }

    #[tokio::test]
    async fn create_over_stock_preserves_sync_and_family_pack() {
        use crate::stock_packs::{
            STOCK_PACKS_COUNT, STOCK_PACKS_SHA256, STOCK_PACKS_VERSION, stamp_local_stock_packs,
            stock_packs_status, tests::write_stock_inventory,
        };

        let dir = tempdir().unwrap();
        let packs = dir.path().join("packs");
        let pipeline = Arc::new(SoundsPipeline::new(
            &packs,
            Some(dir.path().join("archive")),
            PackBudget::default(),
            Arc::new(FixtureVisualProvider::default()),
            Arc::new(FixtureAudioProvider::default()),
            Arc::new(SoundsCatalog::empty()),
            Arc::new(PackIndex::open(&dir.path().join("packs.db")).unwrap()),
            Arc::new(SessionManager::default()),
            Arc::new(JobRegistry::new()),
        ).unwrap());
        write_stock_inventory(&packs, &["car"]);
        std::fs::write(packs.join("ATTRIBUTION.md"), "Stock attribution").unwrap();
        let stamp = || {
            stamp_local_stock_packs(&packs, STOCK_PACKS_VERSION, STOCK_PACKS_SHA256, STOCK_PACKS_COUNT)
                .unwrap();
        };
        stamp();
        // Existing installations have only a stock count and an optional shadow list.
        let path = packs.join(crate::stock_packs::STOCK_PACKS_STAMP_FILE);
        let mut legacy = stock_packs_status(&packs)["stamp"].take();
        legacy.as_object_mut().unwrap().remove("stock_ids_sha256");
        std::fs::write(path, legacy.to_string()).unwrap();
        let assert_shadow = || {
            assert!(verify_staged_pack(&packs.join("car")).unwrap().generated);
            let status = stock_packs_status(&packs);
            assert_eq!(status["synced"], true);
            assert_eq!(status["stamp"]["shadowed_user_generated"], serde_json::json!(["car"]));
        };
        let created = pipeline.create_and_wait("car", None, false).await.unwrap();
        assert!(matches!(created.state, CreateJobState::Installed), "{created:?}");
        assert_shadow();

        // Reuse the valid media to simulate a stock reinstall before each operation.
        let reinstall_stock = || {
            let path = packs.join("car/pack.toml");
            let mut manifest: SoundPackTomlManifest =
                toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            manifest.generated = false;
            std::fs::write(&path, toml::to_string(&manifest).unwrap()).unwrap();
            stamp();
        };
        reinstall_stock();
        pipeline.rehydrate_from_archive("car").await.unwrap();
        assert_shadow();

        reinstall_stock();
        let stock = SoundPackEntry::from_pack_dir(&packs.join("car")).unwrap();
        pipeline.catalog.register_pack(stock.clone());
        let remix = pipeline.remix_pack_visual(&stock, 0, "in the snow", &[]).await.unwrap();
        assert!(!remix.updated_pack.generated);
        assert!(remix.updated_pack.images.last().unwrap().generated);
        assert_eq!(stock_packs_status(&packs)["synced"], true);

        let added = pipeline.create_and_wait_with_metadata(
            "car", None, false, CreatePackMetadata { add_take: true, ..Default::default() },
        ).await.unwrap();
        assert!(matches!(added.state, CreateJobState::Installed), "{added:?}");
        assert_eq!(pipeline.catalog.get_pack("car").unwrap().takes.len(), 2);
        assert_shadow();
    }

    #[tokio::test]
    async fn two_independent_pipelines_concurrently_shadowing_stock_packs_stay_synced() {
        use crate::stock_packs::{
            STOCK_PACKS_COUNT, STOCK_PACKS_SHA256, STOCK_PACKS_VERSION, stamp_local_stock_packs,
            stock_packs_status, tests::write_stock_inventory,
        };

        let dir = tempdir().unwrap();
        let packs = dir.path().join("packs");
        let make_pipeline = |db_name: &str| {
            Arc::new(
                SoundsPipeline::new(
                    &packs,
                    Some(dir.path().join("archive")),
                    PackBudget::default(),
                    Arc::new(FixtureVisualProvider::default()),
                    Arc::new(FixtureAudioProvider::default()),
                    Arc::new(SoundsCatalog::empty()),
                    Arc::new(PackIndex::open(&dir.path().join(db_name)).unwrap()),
                    Arc::new(SessionManager::default()),
                    Arc::new(JobRegistry::new()),
                )
                .unwrap(),
            )
        };
        let p1 = make_pipeline("packs1.db");
        let p2 = make_pipeline("packs2.db");
        write_stock_inventory(&packs, &["car", "fly"]);
        std::fs::write(packs.join("ATTRIBUTION.md"), "Stock attribution").unwrap();
        stamp_local_stock_packs(&packs, STOCK_PACKS_VERSION, STOCK_PACKS_SHA256, STOCK_PACKS_COUNT)
            .unwrap();

        let (r1, r2) = tokio::join!(
            p1.create_and_wait("car", None, false),
            p2.create_and_wait("fly", None, false),
        );
        assert!(matches!(r1.unwrap().state, CreateJobState::Installed));
        assert!(matches!(r2.unwrap().state, CreateJobState::Installed));

        let status = stock_packs_status(&packs);
        assert_eq!(status["synced"], true, "concurrent pipelines must preserve sync: {status}");
        assert_eq!(status["stamp"]["pack_count"], STOCK_PACKS_COUNT - 2);
        assert_eq!(
            status["stamp"]["shadowed_user_generated"],
            serde_json::json!(["car", "fly"])
        );

        // (b) Holding the cross-process directory lock, cancelling a queued install of a stock
        // pack (`goat`), and then releasing the lock must leave `goat` untouched as stock.
        {
            let jobs = Arc::new(JobRegistry::new());
            let p_cancel = Arc::new(
                SoundsPipeline::new(
                    &packs,
                    Some(dir.path().join("archive")),
                    PackBudget::default(),
                    Arc::new(FixtureVisualProvider::default()),
                    Arc::new(FixtureAudioProvider::default()),
                    Arc::new(SoundsCatalog::empty()),
                    Arc::new(PackIndex::open(&dir.path().join("packs3.db")).unwrap()),
                    Arc::new(SessionManager::default()),
                    Arc::clone(&jobs),
                )
                .unwrap(),
            );
            let held_lock = crate::stock_packs::lock_stock_packs_dir(&packs).unwrap();
            let p_bg = Arc::clone(&p_cancel);
            let task = tokio::spawn(async move { p_bg.create_and_wait("goat", None, false).await });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            let mut job_id = None;
            while std::time::Instant::now() < deadline {
                if let Some(j) = jobs
                    .list(None, None)
                    .jobs
                    .into_iter()
                    .find(|j| !j.status.is_terminal())
                {
                    job_id = Some(j.job_id);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let jid = job_id.expect("expected active job while directory lock is held");
            let _ = jobs.cancel(&jid).expect("cancel active job");
            drop(held_lock);
            let outcome = task.await.unwrap().unwrap();
            assert!(matches!(outcome.state, CreateJobState::Cancelled), "{outcome:?}");
            assert!(
                !crate::stock_packs::is_pack_user_generated(&packs.join("goat")),
                "cancelled install must NOT overwrite stock pack on disk"
            );
            let after_cancel = stock_packs_status(&packs);
            assert_eq!(after_cancel["synced"], true);
            assert_eq!(
                after_cancel["stamp"]["shadowed_user_generated"],
                serde_json::json!(["car", "fly"])
            );
        }

        // (c) Two independent pipelines concurrently appending takes (`add_take = true`) to the
        // same 1-take pack (`car`) must serialize cleanly and produce 3 takes on disk AND archive.
        let add_meta = CreatePackMetadata {
            add_take: true,
            ..Default::default()
        };
        let (a1, a2) = tokio::join!(
            p1.create_and_wait_with_metadata("car", None, false, add_meta.clone()),
            p2.create_and_wait_with_metadata("car", None, false, add_meta),
        );
        assert!(matches!(a1.unwrap().state, CreateJobState::Installed));
        assert!(matches!(a2.unwrap().state, CreateJobState::Installed));
        let disk_entry = SoundPackEntry::from_pack_dir(&packs.join("car")).unwrap();
        assert_eq!(
            disk_entry.takes.len(),
            3,
            "concurrent add_take across independent pipelines must preserve all 3 takes on disk"
        );
        let arch_entry = SoundPackEntry::from_pack_dir(&dir.path().join("archive/car")).unwrap();
        assert_eq!(
            arch_entry.takes.len(),
            3,
            "concurrent add_take across independent pipelines must preserve all 3 takes in archive"
        );

        // (d) Commit boundary linearizes late cancellation: once `try_begin_commit` succeeds,
        // `cancel()` and `dismiss()` must fail closed so a job can never report `Cancelled`
        // while leaving a replaced stock pack on disk.
        {
            let reg = JobRegistry::new();
            let _ = reg.register("commit-job", "sounds.create", "Duck", "Installing", 0.9, 1);
            assert!(reg.try_begin_commit("commit-job"));
            assert!(reg.cancel("commit-job").is_err(), "cancel during commit must fail closed");
            assert!(reg.dismiss("commit-job").is_err(), "dismiss during commit must fail closed");
            assert!(!reg.is_cancelled("commit-job"));
            reg.mark_ready("commit-job", "duck");
            assert!(!reg.is_cancelled("commit-job"));

            // Conversely, if cancel wins before try_begin_commit, commit fails closed.
            let _ = reg.register("cancelled-job", "sounds.create", "Duck", "Staging", 0.5, 2);
            reg.cancel("cancelled-job").unwrap();
            assert!(!reg.try_begin_commit("cancelled-job"));

            // And if a post-commit failure happens, the fence stays active through `mark_failed`
            // so concurrent cancel cannot rewrite a failed publication into `Cancelled`.
            let _ = reg.register("fail-commit-job", "sounds.create", "Duck", "Installing", 0.9, 3);
            assert!(reg.try_begin_commit("fail-commit-job"));
            assert!(reg.is_committing("fail-commit-job"));
            assert!(reg.cancel("fail-commit-job").is_err());
            assert!(reg.mark_failed("fail-commit-job", "budget exceeded"));
            assert!(!reg.is_committing("fail-commit-job"));
            assert!(!reg.is_cancelled("fail-commit-job"));

            // And if cancel already won before mark_failed on a pre-commit failure, mark_failed
            // returns false so the pipeline propagates Cancelled matching the registry.
            let _ = reg.register("race-fail-job", "sounds.create", "Duck", "Validating", 0.4, 4);
            reg.cancel("race-fail-job").unwrap();
            assert!(!reg.mark_failed("race-fail-job", "validation error"));
        }

        // (e) Immediately dismissing a `Ready` job event on a concurrent subscriber must NOT
        // rewrite a committed `sounds.create` job from `Installed` to `Cancelled`.
        {
            let jobs = Arc::new(JobRegistry::new());
            let mut rx = jobs.subscribe();
            let jobs_dismiss = Arc::clone(&jobs);
            let dismisser = tokio::spawn(async move {
                while let Ok(evt) = rx.recv().await {
                    if let crate::jobs::JobEvent::Ready(rec) = evt {
                        let _ = jobs_dismiss.dismiss(&rec.job_id);
                        break;
                    }
                }
            });
            let p_ready = Arc::new(
                SoundsPipeline::new(
                    &packs,
                    Some(dir.path().join("archive")),
                    PackBudget::default(),
                    Arc::new(FixtureVisualProvider::default()),
                    Arc::new(FixtureAudioProvider::default()),
                    Arc::new(SoundsCatalog::empty()),
                    Arc::new(PackIndex::open(&dir.path().join("packs4.db")).unwrap()),
                    Arc::new(SessionManager::default()),
                    Arc::clone(&jobs),
                )
                .unwrap(),
            );
            let outcome = p_ready.create_and_wait("goat", None, false).await.unwrap();
            let _ = dismisser.await;
            assert!(
                matches!(outcome.state, CreateJobState::Installed),
                "dismissing Ready must keep Installed state, got {outcome:?}"
            );
            assert_eq!(stock_packs_status(&packs)["synced"], true);
        }
    }

    #[tokio::test]
    async fn unified_pack_dir_writes_pack_toml_emits_ready_event_and_appends_new_take() {
        let dir = tempdir().unwrap();
        let catalog = Arc::new(SoundsCatalog::empty());
        let pack_index = Arc::new(PackIndex::open(&dir.path().join("packs.db")).unwrap());
        let sessions = Arc::new(SessionManager::default());
        let pipeline = Arc::new(
            SoundsPipeline::new(
                dir.path().join("packs"),
                None,
                PackBudget::default(),
                Arc::new(FixtureVisualProvider::default()),
                Arc::new(FixtureAudioProvider::default()),
                catalog.clone(),
                pack_index.clone(),
                sessions,
                Arc::new(JobRegistry::new()),
            )
            .unwrap(),
        );

        let mut rx = pipeline.subscribe_ready();
        let mut titles = BTreeMap::new();
        titles.insert("en".into(), "Cat".into());
        titles.insert("he".into(), "חתול".into());
        titles.insert("ru".into(), "Кот".into());
        let rec = pipeline
            .create_and_wait_with_metadata(
                "cat",
                None,
                false,
                CreatePackMetadata {
                    titles,
                    aliases: BTreeMap::new(),
                    lang: Some("he".into()),
                    add_take: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(matches!(rec.state, CreateJobState::Installed), "{rec:?}");

        // Unified install directory is `<packs_dir>/<id>/` with `pack.toml` + real WAV + JPEG.
        let pack_dir = dir.path().join("packs/cat");
        assert!(pack_dir.join("pack.toml").is_file());
        assert!(pack_dir.join("visual.jpg").is_file());
        assert!(pack_dir.join("audio.wav").is_file());

        let evt = rx.try_recv().expect("PackReadyEvent broadcast");
        assert_eq!(evt.pack_id, "cat");
        assert_eq!(evt.title_for_lang("he"), "חתול");
        assert!(evt.announcement("en").contains("cat"));
        assert!(evt.announcement("he").contains("חתול"));
        assert!(pipeline.pop_ready_event().is_some());

        // Appending a new take preserves take 1 and adds take 2 + image 2.
        let rec2 = pipeline
            .create_and_wait_with_metadata(
                "cat",
                None,
                false,
                CreatePackMetadata {
                    lang: Some("en".into()),
                    add_take: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(matches!(rec2.state, CreateJobState::Installed), "{rec2:?}");
        let entry = catalog.get_pack("cat").unwrap();
        assert_eq!(entry.takes.len(), 2);
        assert_eq!(entry.images.len(), 2);
        assert_eq!(entry.title_for_lang("ru"), "Кот");
    }

    #[tokio::test]
    async fn add_take_on_legacy_hybrid_pack_drops_stale_manifest_json_and_verifies() {
        let dir = tempdir().unwrap();
        let catalog = Arc::new(SoundsCatalog::empty());
        let pack_index = Arc::new(PackIndex::open(&dir.path().join("packs.db")).unwrap());
        let pipeline = Arc::new(
            SoundsPipeline::new(
                dir.path().join("packs"),
                None,
                PackBudget::default(),
                Arc::new(FixtureVisualProvider::default()),
                Arc::new(FixtureAudioProvider::default()),
                catalog.clone(),
                pack_index,
                Arc::new(SessionManager::default()),
                Arc::new(JobRegistry::new()),
            )
            .unwrap(),
        );
        let first = pipeline
            .create_and_wait_with_metadata("cat", None, false, CreatePackMetadata::default())
            .await
            .unwrap();
        assert!(matches!(first.state, CreateJobState::Installed), "{first:?}");

        // Live hybrid layout: a v1 `manifest.json` next to v2 `pack.toml` whose thumbnail
        // SHA-256 no longer matches `thumb.jpg`.
        let pack_dir = dir.path().join("packs/cat");
        let visual = std::fs::read(pack_dir.join("visual.jpg")).unwrap();
        let audio = std::fs::read(pack_dir.join("audio.wav")).unwrap();
        let stale = PackManifest {
            schema_version: 1,
            id: "cat".into(),
            subject: "cat".into(),
            title: "Cat".into(),
            qualifier: None,
            generated: true,
            pinned: false,
            visual_file: "visual.jpg".into(),
            thumb_file: Some("thumb.jpg".into()),
            audio_file: "audio.wav".into(),
            visual_format: "jpeg".into(),
            audio_format: "wav".into(),
            visual_sha256: sha256_hex(&visual),
            thumb_sha256: Some("0".repeat(64)),
            thumb_bytes: 0,
            audio_sha256: sha256_hex(&audio),
            width: 1280,
            height: 800,
            sample_rate: 48_000,
            channels: 1,
            duration_ms: 100,
            provenance_visual: "legacy".into(),
            provenance_audio: "legacy".into(),
            total_bytes: 0,
            last_used_unix: 0,
        };
        std::fs::write(pack_dir.join("manifest.json"), serde_json::to_vec(&stale).unwrap())
            .unwrap();
        verify_staged_pack(&pack_dir).expect("pack.toml takes precedence over stale manifest.json");

        let second = pipeline
            .create_and_wait_with_metadata(
                "cat",
                None,
                false,
                CreatePackMetadata {
                    add_take: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(matches!(second.state, CreateJobState::Installed), "{second:?}");
        assert!(pack_dir.join("pack.toml").is_file());
        assert!(
            !pack_dir.join("manifest.json").exists(),
            "stale legacy manifest.json must not survive a v2 restage"
        );
        assert_eq!(catalog.get_pack("cat").unwrap().takes.len(), 2);
    }

    fn crc32_ieee(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    pub(crate) fn encode_png_header_only(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(45);
        out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        let mut ihdr = Vec::with_capacity(17);
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB, no compression/filter/interlace
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(&ihdr);
        out.extend_from_slice(&crc32_ieee(&ihdr).to_be_bytes());
        let idat = [b'I', b'D', b'A', b'T', 0x78, 0x9C];
        out.extend_from_slice(&2u32.to_be_bytes());
        out.extend_from_slice(&idat);
        out.extend_from_slice(&crc32_ieee(&idat).to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(b"IEND");
        out.extend_from_slice(&crc32_ieee(b"IEND").to_be_bytes());
        out
    }

    #[test]
    fn sound_pack_framing_prefers_photo_then_pack_then_upper_center() {
        let mut photo = SoundImage::new("photo", "photo.jpg");
        let meta = SoundPackMeta::default();
        meta.apply_framing(&mut photo, None);
        assert_eq!([photo.focal_x, photo.focal_y], [0.5, 0.25]);

        let meta = SoundPackMeta::from_toml(
            "focal = [0.7, 0.35]\n[[photos]]\nfocal_y = 0.5\n",
        );
        meta.apply_framing(&mut photo, meta.images.first());
        assert_eq!([photo.focal_x, photo.focal_y], [0.7, 0.5]);
        meta.apply_framing(&mut photo, None);
        assert_eq!([photo.focal_x, photo.focal_y], [0.7, 0.35]);

        let nonfinite = SoundPackMeta::from_toml("focal = [0.8, nan]");
        let mut pack = SoundPackEntry { images: vec![photo.clone()], ..Default::default() };
        nonfinite.apply_installed(&mut pack);
        let stage = [pack.images[0].focal_x, pack.images[0].focal_y];
        assert_eq!(stage, [0.8, 0.25]);
        assert_eq!(pack.focal, Some(stage));

        let invalid = SoundPackMeta::from_toml("focal = [0.7]\n[[images]]\nfocal_x = 0.9");
        invalid.apply_framing(&mut photo, invalid.images.first());
        assert_eq!([photo.focal_x, photo.focal_y], [0.9, 0.25]);
    }

    #[test]
    fn verify_staged_pack_rejects_traversal_and_absolute_paths() {
        let dir = tempdir().unwrap();
        let stage = dir.path().join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let visual = encode_solid_jpeg(1280, 800, [10, 20, 30], 82).unwrap();
        let audio = encode_minimal_ogg_opus_fixture(48_000, 1, 64);
        std::fs::write(dir.path().join("escape.png"), &visual).unwrap();
        std::fs::write(stage.join("audio.ogg"), &audio).unwrap();
        std::fs::write(stage.join("visual.jpg"), &visual).unwrap();

        let base_manifest = |visual_file: &str, audio_file: &str| PackManifest {
            schema_version: 1,
            id: "test-pack".into(),
            subject: "test".into(),
            title: "Test".into(),
            qualifier: None,
            generated: true,
            pinned: false,
            visual_file: visual_file.into(),
            thumb_file: None,
            audio_file: audio_file.into(),
            visual_format: "jpeg".into(),
            audio_format: "opus".into(),
            visual_sha256: sha256_hex(&visual),
            thumb_sha256: None,
            thumb_bytes: 0,
            audio_sha256: sha256_hex(&audio),
            width: 1280,
            height: 800,
            sample_rate: 48_000,
            channels: 1,
            duration_ms: 100,
            provenance_visual: "test".into(),
            provenance_audio: "test".into(),
            total_bytes: 0,
            last_used_unix: 0,
        };

        std::fs::write(
            stage.join("manifest.json"),
            serde_json::to_vec(&base_manifest("../escape.png", "audio.ogg")).unwrap(),
        )
        .unwrap();
        let err = verify_staged_pack(&stage).unwrap_err();
        assert!(err.contains("escapes stage directory"), "got: {err}");

        std::fs::write(
            stage.join("manifest.json"),
            serde_json::to_vec(&base_manifest("visual.jpg", "/etc/hosts")).unwrap(),
        )
        .unwrap();
        let err = verify_staged_pack(&stage).unwrap_err();
        assert!(err.contains("escapes stage directory"), "got: {err}");
    }

    #[test]
    fn validate_visual_bytes_rejects_oversized_png_header_before_decode() {
        let bomb = encode_png_header_only(20_000, 20_000);
        let err = validate_visual_bytes(&bomb).unwrap_err();
        assert!(
            err.contains("exceed safe bounds"),
            "expected pre-decode dimension rejection, got: {err}"
        );
    }

    #[tokio::test]
    async fn system2_sound_author_plans_fictional_vs_wide_portrait_framing() {
        let dir = tempdir().unwrap();
        let catalog = Arc::new(SoundsCatalog::empty());
        let index = Arc::new(PackIndex::open_in_memory().unwrap());
        let sessions = Arc::new(SessionManager::default());
        let jobs = Arc::new(JobRegistry::new());
        let system2 = Arc::new(System2Router::with_providers(
            vec![Arc::new(crate::system2::FixtureSystem2Provider::with_id_and_roles(
                "fixture-sound-author",
                vec![System2Role::SoundAuthor],
            ))],
            2,
            10,
        ));
        let pipeline = Arc::new(
            SoundsPipeline::new(
                dir.path().join("packs"),
                None,
                PackBudget::default(),
                Arc::new(FixtureVisualProvider::default()),
                Arc::new(FixtureAudioProvider::default()),
                catalog.clone(),
                index.clone(),
                sessions,
                jobs,
            )
            .unwrap()
            .with_system2(Some(system2)),
        );

        let rec = pipeline
            .create_and_wait("grand piano", None, false)
            .await
            .unwrap();
        assert!(matches!(rec.state, CreateJobState::Installed), "{rec:?}");
        let pack_id = rec.pack_id.unwrap();
        let entry = catalog.get_pack(&pack_id).unwrap();
        assert_eq!(entry.images[0].portrait_mode, "matte");
        assert!((0.0..=1.0).contains(&entry.images[0].focal_x));
        assert!((0.0..=1.0).contains(&entry.images[0].focal_y));

        // Verify pack.toml persisted portrait_mode & focal coordinates cleanly on disk.
        let reloaded = SoundPackEntry::from_pack_dir(&dir.path().join("packs").join(&pack_id)).unwrap();
        assert_eq!(reloaded.images[0].portrait_mode, "matte");
        let pres = catalog.play_pack_entry(99, reloaded);
        assert_eq!(pres.portrait_mode, "matte");

        // Verify per-photo `variant_label` sub-naming round-trips across play and `different`.
        let mut dog_pack = SoundPackEntry {
            id: "dog".into(),
            subject: "dog".into(),
            title: "Dog".into(),
            titles: BTreeMap::from([("en".into(), "Dog".into()), ("he".into(), "כלב".into())]),
            qualifier: None,
            generated: false,
            pinned: true,
            visual_path: "packs/dog/photo_1.webp".into(),
            images: vec![
                SoundImage {
                    variant_label: Some("Golden Retriever".into()),
                    ..SoundImage::new("dog-img-1", "packs/dog/photo_1.webp")
                },
                SoundImage {
                    variant_label: Some("Border Collie".into()),
                    ..SoundImage::new("dog-img-2", "packs/dog/photo_2.webp")
                },
            ],
            takes: vec![
                SoundTake::new("dog-take-1", "packs/dog/take_1.ogg"),
                SoundTake::new("dog-take-2", "packs/dog/take_2.ogg"),
            ],
            ..Default::default()
        };
        dog_pack.images[0].normalize_framing();
        catalog.register_pack(dog_pack.clone());
        let p1 = catalog.play_pack_entry(100, dog_pack);
        assert!(
            matches!(p1.variant_label.as_deref(), Some("Golden Retriever" | "Border Collie")),
            "unexpected initial variant {:?}",
            p1.variant_label
        );
        let (p2, needs_create) = catalog.different(101).unwrap();
        assert!(!needs_create);
        assert!(
            matches!(p2.variant_label.as_deref(), Some("Golden Retriever" | "Border Collie")),
            "unexpected alternate variant {:?}",
            p2.variant_label
        );
        assert_ne!(p2.variant_label, p1.variant_label);
    }

    #[tokio::test]
    async fn system2_sound_author_handles_hebrew_subject_with_ascii_canonical_id_and_spoken_languages() {
        let dir = tempdir().unwrap();
        let catalog = Arc::new(SoundsCatalog::empty());
        let index = Arc::new(PackIndex::open_in_memory().unwrap());
        let sessions = Arc::new(SessionManager::default());
        let jobs = Arc::new(JobRegistry::new());
        let system2 = Arc::new(System2Router::with_providers(
            vec![Arc::new(crate::system2::FixtureSystem2Provider::with_id_and_roles(
                "fixture-sound-author",
                vec![System2Role::SoundAuthor],
            ))],
            2,
            10,
        ));
        let pipeline = Arc::new(
            SoundsPipeline::new(
                dir.path().join("packs"),
                None,
                PackBudget::default(),
                Arc::new(FixtureVisualProvider::default()),
                Arc::new(FixtureAudioProvider::default()),
                catalog.clone(),
                index.clone(),
                sessions,
                jobs,
            )
            .unwrap()
            .with_system2(Some(system2)),
        );

        let rec = pipeline
            .create_and_wait_with_metadata(
                "טובה",
                None,
                false,
                CreatePackMetadata {
                    lang: Some("he".into()),
                    spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(matches!(rec.state, CreateJobState::Installed), "{rec:?}");
        assert_eq!(rec.pack_id.as_deref(), Some("tuba"));
        // Exact FTS5 lookup works immediately in Hebrew, Russian, and English!
        assert_eq!(index.resolve_for_play("טובה", None).unwrap().unwrap().canonical_id, "tuba");
        assert_eq!(index.resolve_for_play("туба", None).unwrap().unwrap().canonical_id, "tuba");
        assert_eq!(index.resolve_for_play("tuba", None).unwrap().unwrap().canonical_id, "tuba");
        let ready = pipeline.pop_ready_event().unwrap();
        assert_eq!(ready.announcement("he"), "היי, הצליל של טובה מוכן!");
        assert_eq!(ready.announcement("ru"), "Эй, звук «Туба» готов!");
    }

    #[tokio::test]
    #[ignore = "hits live Gemini + Wikimedia/Openverse/Fal cloud APIs when credentials are configured"]
    async fn live_system2_sound_author_creates_real_packs_when_env_configured() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut secrets: BTreeMap<String, String> = BTreeMap::new();
        for env_key in [
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "FAL_KEY",
            "ELEVENLABS_API_KEY",
            "FREESOUND_API_KEY",
            "OPENAI_API_KEY",
        ] {
            if let Ok(v) = std::env::var(env_key) {
                let t = v.trim();
                if !t.is_empty() {
                    secrets.insert(env_key.into(), t.into());
                }
            }
        }
        if let Ok(home) = std::env::var("HOME")
            && let Ok(raw) = std::fs::read_to_string(PathBuf::from(home).join(".config/quack/secrets.env"))
        {
            for line in raw.lines() {
                let mut s = line.trim();
                if s.is_empty() || s.starts_with('#') {
                    continue;
                }
                if let Some(rest) = s.strip_prefix("export ") {
                    s = rest.trim();
                }
                if let Some((k, v)) = s.split_once('=') {
                    let key = k.trim();
                    let val = v.trim().trim_matches('"').trim_matches('\'').trim();
                    if !val.is_empty() && !secrets.contains_key(key) {
                        secrets.insert(key.into(), val.into());
                    }
                }
            }
        }
        let gemini_key = secrets
            .get("GEMINI_API_KEY")
            .or_else(|| secrets.get("GOOGLE_API_KEY"))
            .cloned()
            .expect("GEMINI_API_KEY must be set in env or ~/.config/quack/secrets.env for live eval");

        let auth_dir = tempdir().unwrap();
        let mut providers_map = serde_json::Map::new();
        let mut add_cred = |provider: &str, key: &str| {
            providers_map.insert(
                provider.into(),
                serde_json::json!({ "credential": key, "source": "live-eval", "updated_at": 1 }),
            );
        };
        add_cred("gemini", &gemini_key);
        if let Some(k) = secrets.get("FAL_KEY") {
            add_cred("fal", k);
        }
        if let Some(k) = secrets.get("ELEVENLABS_API_KEY") {
            add_cred("elevenlabs", k);
        }
        if let Some(k) = secrets.get("FREESOUND_API_KEY") {
            add_cred("freesound", k);
        }
        if let Some(k) = secrets.get("OPENAI_API_KEY") {
            add_cred("openai", k);
        }
        let auth_path = auth_dir.path().join("ai-auth.json");
        std::fs::write(
            &auth_path,
            serde_json::to_vec(&serde_json::json!({ "providers": providers_map })).unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&auth_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let model = std::env::var("QUACK_SYSTEM2_GEMINI_MODEL")
            .unwrap_or_else(|_| "gemini-3.5-flash-lite".into());
        let out_dir = PathBuf::from(
            std::env::var("QUACK_LIVE_SOUNDS_EVAL_OUT")
                .unwrap_or_else(|_| "/tmp/quack-sounds-audit/live-s2-packs".into()),
        );
        if out_dir.exists() {
            let _ = std::fs::remove_dir_all(&out_dir);
        }
        std::fs::create_dir_all(&out_dir).unwrap();

        let cfg = crate::system2::System2Config {
            enabled: true,
            max_concurrent_jobs: 2,
            default_timeout_secs: 30,
            sources: vec![crate::system2::System2SourceConfig {
                id: "gemini-live-sound-author".into(),
                kind: "gemini".into(),
                model,
                base_url: None,
                api_key_env: Some("GEMINI_API_KEY".into()),
                roles: vec![System2Role::SoundAuthor, System2Role::Reasoning],
                priority: 1,
                timeout_secs: Some(30),
                enabled: true,
                allow_loopback: false,
                ..Default::default()
            }],
        };
        let system2 = Arc::new(
            System2Router::from_config_with_state_dir(&cfg, Some(auth_dir.path())).unwrap(),
        );
        let visual =
            Arc::new(crate::cloud_media::ChainedVisualProvider::from_state_dir(auth_dir.path()).unwrap());
        let audio =
            Arc::new(crate::cloud_media::ChainedAudioProvider::from_state_dir(auth_dir.path()).unwrap());
        let catalog = Arc::new(SoundsCatalog::empty());
        let index = Arc::new(PackIndex::open_in_memory().unwrap());
        let sessions = Arc::new(SessionManager::default());
        let jobs = Arc::new(JobRegistry::new());
        let pipeline = Arc::new(
            SoundsPipeline::new(
                out_dir.clone(),
                None,
                PackBudget::default(),
                visual,
                audio,
                catalog.clone(),
                index.clone(),
                sessions,
                jobs,
            )
            .unwrap()
            .with_system2(Some(system2)),
        );

        let raw_list = std::env::var("QUACK_LIVE_SOUNDS_EVAL_SUBJECTS")
            .unwrap_or_else(|_| "capybara:en,tuba:en,bagpipes:en,dragon:en,טובה:he".into());
        let mut results = Vec::new();
        for item in raw_list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (subj, lang) = match item.split_once(':') {
                Some((s, l)) => (s.trim(), l.trim()),
                None => (item, "en"),
            };
            let t0 = std::time::Instant::now();
            let rec = pipeline
                .create_and_wait_with_metadata(
                    subj,
                    None,
                    false,
                    CreatePackMetadata {
                        lang: Some(lang.into()),
                        spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let elapsed_ms = t0.elapsed().as_millis();
            assert!(
                matches!(rec.state, CreateJobState::Installed),
                "live System 2 failed for {subj} ({lang}): {rec:?}"
            );
            let pack_id = rec.pack_id.clone().unwrap();
            let entry = catalog.get_pack(&pack_id).unwrap();
            let exact_hit = index.resolve_for_play(subj, None).unwrap().is_some();
            assert!(exact_hit, "exact lookup missed for newly created '{subj}' ({pack_id})");
            // Hard DSP & visual invariants on real generated files.
            let audio_bytes = std::fs::read(&entry.takes[0].path).expect("read audio take");
            let audio_info = validate_audio_bytes(&audio_bytes).expect("valid audio bytes");
            assert!(
                audio_info.duration_ms <= MAX_SFX_DURATION_MS,
                "live pack '{pack_id}' exceeded Nest 4.8s cap: {} ms",
                audio_info.duration_ms
            );
            let first_2ms_peak = if audio_bytes.len() >= 44 && &audio_bytes[0..4] == b"RIFF" {
                let first_2ms_frames = (audio_info.sample_rate as usize * 2) / 1000;
                audio_bytes[44..]
                    .chunks_exact(2)
                    .take(first_2ms_frames)
                    .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
                    .max()
                    .unwrap_or(0)
            } else {
                0
            };
            assert!(
                first_2ms_peak < 300,
                "live pack '{pack_id}' start click >= 300: {first_2ms_peak}"
            );
            let vis_bytes = std::fs::read(&entry.images[0].path).expect("read visual");
            let (vis_w, vis_h) = validate_visual_bytes(&vis_bytes).expect("valid visual bytes");
            assert_eq!((vis_w, vis_h), (MIN_VISUAL_WIDTH, MIN_VISUAL_HEIGHT));
            let toml_raw = std::fs::read_to_string(
                Path::new(&entry.images[0].path).parent().unwrap().join("pack.toml"),
            )
            .expect("read pack.toml");
            let toml_parsed: crate::state::SoundPackTomlManifest =
                toml::from_str(&toml_raw).expect("parse pack.toml");
            let pack_cat = toml_parsed.category.clone().unwrap_or_default();
            assert!(
                VALID_PACK_CATEGORIES.contains(&pack_cat.as_str()),
                "invalid category '{pack_cat}' for '{pack_id}'"
            );
            let summary = serde_json::json!({
                "request_subject": subj,
                "lang": lang,
                "pack_id": pack_id,
                "category": pack_cat,
                "tags": toml_parsed.tags,
                "elapsed_ms": elapsed_ms,
                "titles": entry.titles,
                "visual_dims": [vis_w, vis_h],
                "portrait_mode": entry.images[0].portrait_mode,
                "focal_x": entry.images[0].focal_x,
                "focal_y": entry.images[0].focal_y,
                "visual_generated": entry.images[0].generated,
                "visual_provenance": entry.images[0].provenance,
                "audio_generated": entry.takes[0].generated,
                "audio_provenance": entry.takes[0].provenance,
                "audio_duration_ms": audio_info.duration_ms,
                "first_2ms_peak": first_2ms_peak,
                "exact_hit_after_install": exact_hit,
            });
            println!("LIVE_S2_PACK_JSON: {}", summary);
            results.push(summary);
        }
        // Negative controls verified alongside live run.
        assert!(crate::policy::sanitize_for_cloud_visual("explicit porn violence", &[]).is_err());
        let pii_clean = crate::policy::sanitize_for_cloud_visual(
            "red fire truck for Noa alice@ha.example",
            &["Noa".into()],
        )
        .unwrap();
        assert!(!pii_clean.contains("Noa") && !pii_clean.contains("alice@ha.example"));
        std::fs::write(
            out_dir.join("live-s2-summary.json"),
            serde_json::to_vec_pretty(&results).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn hebrew_and_english_aliases_coalesce_and_ready_events_dedupe() {
        let dir = tempdir().unwrap();
        let catalog = Arc::new(SoundsCatalog::empty());
        let pack_index = Arc::new(PackIndex::open_in_memory().unwrap());
        let sessions = Arc::new(SessionManager::default());
        let jobs = Arc::new(JobRegistry::new());
        let pipeline = Arc::new(
            SoundsPipeline::new(
                dir.path().join("packs"),
                None,
                PackBudget::default(),
                Arc::new(FixtureVisualProvider::default()),
                Arc::new(FixtureAudioProvider::default()),
                catalog,
                pack_index,
                sessions,
                jobs,
            )
            .unwrap(),
        );

        let (j_he, coalesced1) = pipeline.enqueue_create("תרנגול", None, false).unwrap();
        let (j_en, coalesced2) = pipeline.enqueue_create("rooster", None, false).unwrap();
        assert!(!coalesced1);
        assert!(coalesced2, "Hebrew and English aliases must coalesce into one job");
        assert_eq!(j_he.job_id, j_en.job_id);
        assert_eq!(j_he.subject, "rooster");

        // Duplicate PackReadyEvent for the same canonical pack/subject emits only once.
        let evt = PackReadyEvent {
            pack_id: "rooster".into(),
            subject: "rooster".into(),
            title: "Rooster".into(),
            titles: BTreeMap::from([("en".into(), "Rooster".into())]),
            lang: "en".into(),
            is_new_take: false,
        };
        pipeline.queue_ready_event(evt.clone());
        pipeline.queue_ready_event(evt);
        assert!(pipeline.pop_ready_event().is_some());
        assert!(
            pipeline.pop_ready_event().is_none(),
            "duplicate PackReadyEvent must be deduped"
        );
    }

    #[tokio::test]
    async fn archive_rehydrate_symlink_focal_bomb_and_bounded_http_guards() {
        let dir = tempdir().unwrap();
        let bomb = encode_png_header_only(20_000, 20_000);
        assert_eq!(estimate_focal_point_from_bytes(&bomb), (0.5, 0.25));

        #[cfg(unix)]
        {
            let src_dir = dir.path().join("src");
            let dst_dir = dir.path().join("dst");
            let outside_file = dir.path().join("secret.txt");
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::write(&outside_file, b"secret").unwrap();
            std::os::unix::fs::symlink(&outside_file, src_dir.join("leak.txt")).unwrap();
            let err = copy_dir_files(&src_dir, &dst_dir).unwrap_err();
            assert!(err.contains("symlink"), "{err}");
        }

        // rehydrate_from_archive rejects archive_uri escaping configured archive_dir.
        let archive_dir = dir.path().join("archive");
        let escaped_dir = dir.path().join("escaped_pack");
        std::fs::create_dir_all(&archive_dir).unwrap();
        std::fs::create_dir_all(&escaped_dir).unwrap();
        std::fs::write(escaped_dir.join("manifest.json"), "{}").unwrap();
        let catalog = Arc::new(SoundsCatalog::with_default_packs());
        let pack_index = Arc::new(PackIndex::open(&dir.path().join("packs.db")).unwrap());
        pack_index
            .upsert(&crate::pack_index::PackRecord {
                canonical_id: "escaped".into(),
                subject: "escaped".into(),
                title: "Escaped".into(),
                aliases_en: "escaped".into(),
                aliases_he: String::new(),
                aliases_ru: String::new(),
                qualifier: String::new(),
                tags: String::new(),
                generated: true,
                pinned: false,
                size_bytes: 0,
                last_played_at: 0,
                local_path: None,
                thumb_path: None,
                archive_uri: Some(format!("file://{}", escaped_dir.display())),
                visual_format: "jpeg".into(),
                audio_format: "wav".into(),
                sha256: String::new(),
                ..Default::default()
            })
            .unwrap();
        let pipeline = SoundsPipeline::new(
            dir.path().join("packs"),
            Some(archive_dir),
            PackBudget::default(),
            Arc::new(FixtureVisualProvider::default()),
            Arc::new(FixtureAudioProvider::default()),
            catalog,
            pack_index,
            Arc::new(SessionManager::default()),
            Arc::new(JobRegistry::new()),
        )
        .unwrap();
        let err = pipeline.rehydrate_from_archive("escaped").await.unwrap_err();
        assert!(err.contains("escapes"), "{err}");

        // BoundedHttpProvider enforces chunked streaming cap even without Content-Length.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut req = [0u8; 512];
                let _ = sock.read(&mut req).await;
                let resp = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n20\r\n0123456789abcdef0123456789abcdef\r\n0\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let provider = BoundedHttpProvider::new(
            format!("http://{addr}/v"),
            format!("http://{addr}/a"),
            Duration::from_secs(2),
            16,
        )
        .unwrap();
        let err = provider.fetch_visual("duck", None).await.unwrap_err();
        assert!(err.contains("exceeds max_bytes"), "{err}");
    }

    #[tokio::test]
    async fn audio_failure_surfaces_provider_readiness_diagnostics() {
        struct FailingAudioWithReadiness;
        #[async_trait]
        impl AudioProvider for FailingAudioWithReadiness {
            async fn fetch_audio(&self, subject: &str, _q: Option<&str>) -> Result<AudioAsset, String> {
                Err(format!("no free recording matched '{subject}'"))
            }

            fn readiness_diagnostics(&self) -> Option<String> {
                Some("audio chain=[openverse-audio, wikimedia-audio] (free Openverse/Wikimedia search only; set FREESOUND_API_KEY, ELEVENLABS_API_KEY, FAL_KEY for generative/broader SFX)".into())
            }
        }

        let dir = tempdir().unwrap();
        let catalog = Arc::new(SoundsCatalog::empty());
        let pack_index = Arc::new(PackIndex::open(&dir.path().join("packs.db")).unwrap());
        let pipeline = Arc::new(
            SoundsPipeline::new(
                dir.path().join("packs"),
                None,
                PackBudget::default(),
                Arc::new(FixtureVisualProvider::default()),
                Arc::new(FailingAudioWithReadiness),
                catalog,
                pack_index,
                Arc::new(SessionManager::default()),
                Arc::new(JobRegistry::new()),
            )
            .unwrap(),
        );

        let diag = pipeline
            .audio_provider_readiness()
            .expect("readiness summary present");
        assert!(diag.contains("FREESOUND_API_KEY"));

        let record = pipeline
            .create_and_wait("Portuguese Water Dog", None, false)
            .await
            .expect("failed create job returns record");
        assert!(
            matches!(record.state, CreateJobState::Failed),
            "expected Failed job state, got {record:?}"
        );
        assert_eq!(record.failure_code, Some(SoundCreateFailure::AudioNotFound));
        let err = record.error.expect("failed job error");
        assert!(
            err.contains("no free recording matched") && !err.contains("Portuguese Water Dog"),
            "expected the root cause without the request text: {err}"
        );
        assert!(
            err.contains("FREESOUND_API_KEY"),
            "audio failure must surface provider readiness diagnostics: {err}"
        );
    }

    #[test]
    fn non_sound_abstract_subjects_are_refused_and_hebrew_digit_suggests_cow() {
        assert_eq!(
            non_sound_subject_hint("digit", Some("he")),
            Some(("non_sound_abstract_number", Some("cow")))
        );
        assert_eq!(
            non_sound_subject_hint("ספרה", Some("he")),
            Some(("non_sound_abstract_number", Some("cow")))
        );
        assert_eq!(
            non_sound_subject_hint("סִפְרָה", Some("he")),
            Some(("non_sound_abstract_number", Some("cow")))
        );
        assert_eq!(
            non_sound_subject_hint("7", Some("en")),
            Some(("non_sound_abstract_number", None))
        );
        assert_eq!(
            non_sound_subject_hint("digit", Some("en")),
            Some(("non_sound_abstract_number", None))
        );
        for (plush, lang) in [
            ("teddy bear", Some("en")),
            ("דובי", Some("he")),
            ("плюшевый мишка", Some("ru")),
        ] {
            assert_eq!(
                non_sound_subject_hint(plush, lang),
                Some(("non_sound_plush_toy", Some("bear"))),
                "{plush}"
            );
        }
        for toy in ["doll", "stuffed animal", "plushie", "בובה", "צעצוע", "кукла", "игрушка"] {
            assert_eq!(
                non_sound_subject_hint(toy, Some("en")),
                Some(("non_sound_abstract_toy", None)),
                "{toy}"
            );
        }
        for blocked in [
            "number", "letter", "color", "shape", "מספר", "цифра", "צבע", "42", "٧",
            "number 7", "digit 7", "number seven", "ספרה 7", "מספר 5", "цифра 7",
        ] {
            assert!(non_sound_subject_hint(blocked, Some("en")).is_some(), "{blocked}");
        }
        for allowed in ["cow", "sheep", "thunder", "clock", "bell", "triangle", "פרה", "כבשה"] {
            assert!(non_sound_subject_hint(allowed, Some("he")).is_none(), "{allowed}");
        }

        let dir = tempfile::tempdir().unwrap();
        let catalog = Arc::new(SoundsCatalog::empty());
        let pack_index = Arc::new(PackIndex::open_in_memory().unwrap());
        let pipeline = Arc::new(
            SoundsPipeline::new(
                dir.path().join("packs"),
                None,
                PackBudget::default(),
                Arc::new(FixtureVisualProvider::default()),
                Arc::new(FixtureAudioProvider::default()),
                catalog,
                pack_index,
                Arc::new(SessionManager::default()),
                Arc::new(JobRegistry::new()),
            )
            .unwrap(),
        );
        let err = pipeline
            .enqueue_create("digit", None, false)
            .expect_err("non-sound subject 'digit' must be refused before creating a job");
        assert!(err.contains("non_sound_subject"), "{err}");
        let add_take_err = pipeline
            .enqueue_create_with_metadata(
                "digit",
                None,
                false,
                CreatePackMetadata {
                    add_take: true,
                    ..Default::default()
                },
            )
            .expect_err("add_take=true must not bypass non_sound_subject when no pack exists");
        assert!(add_take_err.contains("non_sound_subject"), "{add_take_err}");
    }

    #[tokio::test]
    async fn sounds_create_for_variant_label_never_collides_onto_parent_pack() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = Arc::new(SoundsCatalog::empty());
        let pack_index = Arc::new(PackIndex::open_in_memory().unwrap());
        pack_index
            .upsert(&crate::pack_index::PackRecord {
                canonical_id: "dog".into(),
                subject: "dog".into(),
                title: "Dog".into(),
                variant_labels: "Border Collie, Golden Retriever".into(),
                local_path: Some("packs/dog".into()),
                ..Default::default()
            })
            .unwrap();
        let pipeline = Arc::new(
            SoundsPipeline::new(
                dir.path().join("packs"),
                None,
                PackBudget::default(),
                Arc::new(FixtureVisualProvider::default()),
                Arc::new(FixtureAudioProvider::default()),
                catalog,
                pack_index,
                Arc::new(SessionManager::default()),
                Arc::new(JobRegistry::new()),
            )
            .unwrap(),
        );
        let (j_breed, _) = pipeline.enqueue_create("Golden Retriever", None, false).unwrap();
        assert_eq!(j_breed.subject, "Golden Retriever");
        assert_eq!(j_breed.qualifier, None);
        assert_eq!(j_breed.dedupe_key, "golden-retriever");

        let (j_qual, _) = pipeline
            .enqueue_create("dog", Some("Golden Retriever"), false)
            .unwrap();
        assert_eq!(j_qual.subject, "dog");
        assert_eq!(j_qual.qualifier.as_deref(), Some("Golden Retriever"));
        assert_eq!(j_qual.dedupe_key, "dog::golden-retriever");

        let (j_cross, _) = pipeline
            .enqueue_create("cat", Some("Golden Retriever"), false)
            .unwrap();
        assert_eq!(j_cross.subject, "cat");
        assert_eq!(j_cross.qualifier.as_deref(), Some("Golden Retriever"));
        assert_eq!(j_cross.dedupe_key, "cat::golden-retriever");
    }
}

#[cfg(test)]
pub(crate) use tests::encode_png_header_only;
