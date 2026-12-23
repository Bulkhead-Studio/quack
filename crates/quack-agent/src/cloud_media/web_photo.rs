// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Family-safe transient web photo search providers and 3-layer defense-in-depth gates.
//!
//! Tier 1 (`$0` curated, zero-key out of the box):
//! - Wikipedia: the lead image of the matching `en`/`he`/`ru` article
//! - Wikimedia Commons + iNaturalist (hardened with NSFW/medical/gore category & filename denylists)
//! - Optional pluggable Pexels provider (when configured in `ai-auth.json` or `PEXELS_API_KEY`)
//! - Openverse Images API (`mature=false` hardcoded, CC0/PDM/CC-BY landscape selection)
//!
//! Tier 2 (optional general-web fallback when configured):
//! - Brave Search Images API (`safesearch=strict` hardcoded + `show_strict_warning` fail-closed)
//!   — strictly gated behind an active multimodal `VisualCritic` (never serves unreviewed pixels).
//!
//! Tier 3 (local safety & security gate before a single pixel hits the screen):
//! - Centralized SSRF validation (`HttpsOnly` outside loopback test hooks, DNS resolution +
//!   IP pinning via `resolve_and_validate_ssrf_url`, manual `<= 3` redirect hop re-validation)
//! - Strict `Content-Type: image/*` raster check (rejects HTML/JSON/SVG before reading body)
//! - Strict `MAX_VISUAL_BODY_BYTES` cap, magic-byte verify, header dimension bomb check,
//!   and clean metadata-free `1280×800` JPEG (landscape is cropped, portrait is fitted whole).
//! - Transient Canvas display ONLY: never persisted into Sound Packs or remix provenance.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{
    BAD_WIKIMEDIA_VISUAL_TERMS, MAX_VISUAL_BODY_BYTES, MIN_VISUAL_HEIGHT, MIN_VISUAL_WIDTH,
    QUACK_MEDIA_USER_AGENT, encode_display_jpeg, normalize_generated_landscape_16_10,
    read_bounded_body, reject_line_art_or_white_cutout, sanitize_media_provenance,
    transport_failure,
};
use crate::security::{HttpSchemePolicy, SsrfPolicy, resolve_and_validate_ssrf_url};
use crate::sounds_pipeline::{SoundCreateFailure, VisualAsset};
use crate::voice::ensure_rustls_crypto_provider;

/// `{lang}` becomes `en`, `he` or `ru` from the script of the search subject.
pub const DEFAULT_WIKIPEDIA_API_ENDPOINT: &str = "https://{lang}.wikipedia.org/w/api.php";
pub const DEFAULT_OPENVERSE_IMAGES_ENDPOINT: &str = "https://api.openverse.org/v1/images/";
pub const DEFAULT_PEXELS_SEARCH_ENDPOINT: &str = "https://api.pexels.com/v1/search";
pub const DEFAULT_BRAVE_IMAGES_ENDPOINT: &str = "https://api.search.brave.com/res/v1/images/search";

pub const WEB_PHOTO_SEARCH_TIMEOUT: Duration = Duration::from_secs(4);
pub const WEB_PHOTO_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_WEB_PHOTO_SEARCH_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_WEB_PHOTO_REDIRECTS: usize = 3;

/// Trust tier for transient Canvas web photo providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebPhotoTier {
    /// `$0` curated open/stock catalogs (Wikipedia, Wikimedia Commons, Pexels, iNaturalist, Openverse).
    Tier1Curated,
    /// General-web image index (Brave Search Images). Requires an active `VisualCritic` (fail-closed).
    Tier2GeneralWeb,
}

impl WebPhotoTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tier1Curated => "tier1_curated",
            Self::Tier2GeneralWeb => "tier2_general_web",
        }
    }
}

/// Classify a named provider in `ChainedVisualProvider` into its transient web-photo tier.
pub(crate) fn web_photo_tier(name: &str) -> Option<WebPhotoTier> {
    match name {
        "wikipedia" | "wikimedia" | "pexels" | "inaturalist" | "openverse-images" => {
            Some(WebPhotoTier::Tier1Curated)
        }
        "brave-images" => Some(WebPhotoTier::Tier2GeneralWeb),
        _ => None,
    }
}

/// Deterministic failover priority for transient Canvas web photo lookup:
/// `Wikipedia -> Wikimedia -> Pexels -> iNaturalist -> Openverse -> Brave`.
/// WHY: Openverse is the last curated source because sound creation shares its few daily searches.
pub(crate) fn web_photo_order_key(name: &str) -> u8 {
    match name {
        "wikipedia" => 0,
        "wikimedia" => 1,
        "pexels" => 2,
        "inaturalist" => 3,
        "openverse-images" => 4,
        "brave-images" => 5,
        _ => 6,
    }
}

/// Providers restricted strictly to transient Canvas web photo display (never Sound Packs).
pub(crate) fn is_transient_canvas_only_provider(name: &str) -> bool {
    matches!(name, "wikipedia" | "openverse-images" | "pexels" | "brave-images")
}

/// Reduce a spoken-style brief to the subject a photo catalog can match, e.g.
/// `"a realistic photo of a giraffe in the savanna"` -> `"giraffe"`.
/// Returns the brief unchanged when nothing sensible is left.
pub(crate) fn web_photo_subject(brief: &str) -> String {
    let words: Vec<&str> = brief.split_whitespace().collect();
    let keys: Vec<String> = words
        .iter()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase())
        .collect();
    let key = |i: usize| keys.get(i).map_or("", String::as_str);
    let capital = |i: usize| {
        words.get(i).is_some_and(|w| {
            w.chars()
                .find(|c| c.is_alphanumeric())
                .is_some_and(char::is_uppercase)
        })
    };

    let mut start = 0;
    while start < words.len() {
        start += match key(start) {
            "a" | "an" | "the" => 1,
            "realistic" | "photorealistic" | "real-life" | "high-quality" | "high-resolution"
            | "hd" | "4k" | "detailed" | "stunning" | "cute" | "close-up" | "closeup" => 1,
            "high" if matches!(key(start + 1), "quality" | "resolution") => 2,
            "close" if key(start + 1) == "up" => 2,
            // WHY: these also open proper names such as "Real Madrid" and "Pretty Woman" even
            // when ASR/tool arguments arrive lowercase, so strip them only when they modify a
            // following photo phrase ("a real photo of ...", "a beautiful picture of ...").
            "real" | "beautiful" | "pretty" if has_following_photo_phrase(&keys[start + 1..]) => 1,
            // Left over from "a close-up of".
            "of" if start > 0 => 1,
            word if ["реалистичн", "красив", "настоящ"]
                .iter()
                .any(|stem| word.starts_with(stem)) =>
            {
                1
            }
            _ => match photo_phrase_len(&keys[start..]) {
                Some(len) => len,
                None => break,
            },
        };
    }

    let last = words.len().saturating_sub(1);
    let end = (start + 1..last)
        .find(|&i| {
            matches!(
                key(i),
                "in" | "on" | "at" | "near" | "inside" | "during" | "under" | "beside" | "against"
                    | "behind"
            )
            // WHY: keeps titles such as "Cat in the Hat" whole.
            && !(capital(i - 1) && capital(last))
        })
        .unwrap_or(words.len());

    let subject = words[start..end].join(" ");
    let subject = subject.trim_matches(|c: char| ",.;:!?\"".contains(c));
    if subject.chars().any(char::is_alphanumeric) {
        subject.to_string()
    } else {
        brief.trim().to_string()
    }
}

/// Words taken by a leading "picture of" in English, Hebrew or Russian. `"photo booth"` is not one.
fn photo_phrase_len(keys: &[String]) -> Option<usize> {
    let noun = keys.first()?.as_str();
    // These nouns take the subject directly, without a word for "of".
    let direct = matches!(
        noun,
        "תמונת"
            | "фото"
            | "фотография"
            | "фотографию"
            | "фотку"
            | "картинка"
            | "картинку"
            | "изображение"
            | "снимок"
    );
    if !direct
        && !matches!(
            noun,
            "photo"
                | "photos"
                | "photograph"
                | "photographs"
                | "picture"
                | "pictures"
                | "image"
                | "images"
                | "תמונה"
                | "תמונות"
                | "צילום"
        )
    {
        return None;
    }
    // Hebrew adjectives follow the noun.
    let next = 1 + keys[1..]
        .iter()
        .take_while(|k| matches!(k.as_str(), "אמיתית" | "אמיתי" | "ריאליסטית" | "יפה" | "איכותית"))
        .count();
    match keys.get(next).map(String::as_str) {
        Some("of" | "של" | "с" | "со") => Some(next + 1),
        _ if direct => Some(1),
        _ => None,
    }
}

/// True when `keys` starts with a photo phrase (optionally preceded by quality adjectives like
/// `"high quality"` or `"realistic"`), so `"real"` / `"beautiful"` / `"pretty"` are stripped in
/// `"a real photo of a lion"` without corrupting lowercase proper names like `"real madrid"`.
fn has_following_photo_phrase(keys: &[String]) -> bool {
    let mut i = 0;
    while i < keys.len() {
        if photo_phrase_len(&keys[i..]).is_some() {
            return true;
        }
        match keys[i].as_str() {
            "a" | "an" | "the" | "realistic" | "photorealistic" | "real-life" | "high-quality"
            | "high-resolution" | "hd" | "4k" | "detailed" | "stunning" | "cute" | "close-up"
            | "closeup" | "real" | "beautiful" | "pretty" => i += 1,
            "high" if matches!(keys.get(i + 1).map(String::as_str), Some("quality" | "resolution")) => {
                i += 2;
            }
            "close" if keys.get(i + 1).map(String::as_str) == Some("up") => i += 2,
            _ => return false,
        }
    }
    false
}

/// Structured outcome returned by [`crate::sounds_pipeline::VisualProvider::fetch_web_photo`].
#[derive(Debug, Clone)]
pub struct WebPhotoAsset {
    pub asset: VisualAsset,
    pub tier: WebPhotoTier,
    pub critic_reviewed: bool,
}

/// Typed failure for transient Canvas web photo search so callers never conflate
/// a search-provider miss (which may fall back to AI generation) with a `VisualCritic`
/// failure or child-safety policy block (which must always fail closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebPhotoFailure {
    /// Web photo catalogs missed, timed out, or exhausted their own search quota.
    /// Callers may gracefully fall back to configured AI image generation.
    SearchMiss(SoundCreateFailure),
    /// A configured or required `VisualCritic` failed, timed out, or was paused/unconfigured.
    /// Callers MUST fail closed and NEVER escalate to paid AI image generation.
    CriticFailed(SoundCreateFailure),
    /// Query or candidate violated household safety policy. Never escalate.
    PolicyBlocked,
    /// Request was cancelled by user, sleep mode, or config reload.
    Cancelled,
}

impl WebPhotoFailure {
    pub const fn into_sound_failure(self) -> SoundCreateFailure {
        match self {
            Self::SearchMiss(reason) | Self::CriticFailed(reason) => reason,
            Self::PolicyBlocked => SoundCreateFailure::PolicyBlocked,
            Self::Cancelled => SoundCreateFailure::Cancelled,
        }
    }

    pub const fn code(self) -> &'static str {
        self.into_sound_failure().code()
    }
}

/// Zero-PII download failure classification for web photo fetches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WebPhotoDownloadError {
    SsrfBlocked,
    BadContentType,
    BodyTooLarge,
    HttpError(u16),
    TimedOut,
    NetworkError,
    DecodeFailed,
    Cancelled,
}

impl WebPhotoDownloadError {
    pub(crate) const fn reject_reason(self) -> &'static str {
        match self {
            Self::SsrfBlocked => "ssrf_blocked",
            Self::BadContentType => "bad_content_type",
            Self::BodyTooLarge => "body_too_large",
            Self::HttpError(_) => "http_error",
            Self::TimedOut => "timed_out",
            Self::NetworkError => "network_error",
            Self::DecodeFailed => "decode_failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub(crate) fn to_failure_code(self) -> &'static str {
        match self {
            Self::Cancelled => SoundCreateFailure::Cancelled.code(),
            Self::TimedOut => SoundCreateFailure::TimedOut.code(),
            Self::NetworkError => SoundCreateFailure::NetworkError.code(),
            Self::SsrfBlocked | Self::BadContentType | Self::BodyTooLarge | Self::DecodeFailed => {
                SoundCreateFailure::VisualRejected.code()
            }
            Self::HttpError(429) => SoundCreateFailure::RateLimited.code(),
            Self::HttpError(408 | 504) => SoundCreateFailure::TimedOut.code(),
            Self::HttpError(500..=599) => SoundCreateFailure::VisualBusy.code(),
            Self::HttpError(_) => SoundCreateFailure::VisualUnavailable.code(),
        }
    }
}

/// Outbound SSRF policy for web image search endpoints and downloaded image URLs.
/// Production strictly enforces `HttpsOnly` with zero loopback, LAN, CGNAT, or IMDS targets.
pub(crate) fn web_photo_ssrf_policy(allow_local_http: bool) -> SsrfPolicy {
    SsrfPolicy {
        scheme: if allow_local_http {
            HttpSchemePolicy::HttpAndHttps
        } else {
            HttpSchemePolicy::HttpsOnly
        },
        allow_loopback: allow_local_http,
        allow_private_lan: false,
        allow_cgnat: false,
        allow_query_or_fragment: true,
        block_local_tld: !allow_local_http,
        block_internal_tld: !allow_local_http,
        block_env_placeholders: false,
    }
}

/// Build an outbound `reqwest::Client` with `redirect::Policy::none()` so auth headers
/// (`Authorization`, `X-Subscription-Token`) can never leak across redirects.
pub(crate) fn build_no_redirect_http_client(timeout: Duration) -> Result<reqwest::Client, String> {
    ensure_rustls_crypto_provider();
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(QUACK_MEDIA_USER_AGENT)
        .build()
        .map_err(|e| format!("init no-redirect cloud HTTP client: {e}"))
}

/// Enforce strict raster image `Content-Type` header before reading a single byte of body.
/// Rejects `text/html`, `application/json`, `image/svg+xml`, `application/octet-stream`, etc.
pub(crate) fn is_allowed_raster_image_content_type(header_val: Option<&str>) -> bool {
    let Some(raw) = header_val else {
        return false;
    };
    let media_type = raw
        .split(';')
        .next()
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        media_type.as_str(),
        "image/jpeg" | "image/jpg" | "image/png" | "image/webp"
    )
}

/// Download a web photo URL with centralized SSRF + DNS-pinning validation on every hop
/// (`<= 3` redirects, zero API keys sent), strict `Content-Type: image/*` enforcement before
/// reading bytes, bounded streaming size cap, and raster magic-byte verification.
pub(crate) async fn download_validated_image_bytes(
    raw_url: &str,
    max_bytes: usize,
    timeout: Duration,
    cancel_flag: Option<&AtomicBool>,
    allow_local_http: bool,
    fallback_client: &reqwest::Client,
) -> Result<Vec<u8>, WebPhotoDownloadError> {
    let ssrf_policy = web_photo_ssrf_policy(allow_local_http);
    let cap = max_bytes.min(MAX_VISUAL_BODY_BYTES);
    let mut current_url = raw_url.trim().to_string();

    for hop in 0..=MAX_WEB_PHOTO_REDIRECTS {
        if cancel_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
            return Err(WebPhotoDownloadError::Cancelled);
        }
        let (parsed, addrs) = tokio::time::timeout(
            timeout,
            resolve_and_validate_ssrf_url(&current_url, ssrf_policy),
        )
        .await
        .map_err(|_| WebPhotoDownloadError::TimedOut)?
        .map_err(|_| WebPhotoDownloadError::SsrfBlocked)?;

        let host = parsed.host_str().unwrap_or_default();
        let client = if crate::security::parse_url_host_ip(host).is_some() {
            fallback_client.clone()
        } else {
            ensure_rustls_crypto_provider();
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(timeout)
                .user_agent(QUACK_MEDIA_USER_AGENT)
                .resolve_to_addrs(host, &addrs)
                .build()
                .map_err(|_| WebPhotoDownloadError::NetworkError)?
        };

        let resp = client
            .get(parsed.clone())
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    WebPhotoDownloadError::TimedOut
                } else {
                    WebPhotoDownloadError::NetworkError
                }
            })?;

        if resp.status().is_redirection() {
            if hop >= MAX_WEB_PHOTO_REDIRECTS {
                return Err(WebPhotoDownloadError::SsrfBlocked);
            }
            let Some(location) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err(WebPhotoDownloadError::SsrfBlocked);
            };
            let next_url = parsed
                .join(location)
                .map_err(|_| WebPhotoDownloadError::SsrfBlocked)?;
            current_url = next_url.to_string();
            continue;
        }

        if !resp.status().is_success() {
            return Err(WebPhotoDownloadError::HttpError(resp.status().as_u16()));
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok());
        if !is_allowed_raster_image_content_type(content_type) {
            return Err(WebPhotoDownloadError::BadContentType);
        }

        let bytes = read_bounded_body(resp, cap, cancel_flag)
            .await
            .map_err(|e| {
                if e == "cancelled" {
                    WebPhotoDownloadError::Cancelled
                } else if e.contains("exceeds cap") {
                    WebPhotoDownloadError::BodyTooLarge
                } else {
                    WebPhotoDownloadError::NetworkError
                }
            })?;

        if !matches!(
            image::guess_format(&bytes),
            Ok(image::ImageFormat::Jpeg | image::ImageFormat::Png | image::ImageFormat::WebP)
        ) {
            return Err(WebPhotoDownloadError::DecodeFailed);
        }
        return Ok(bytes);
    }

    Err(WebPhotoDownloadError::SsrfBlocked)
}

/// Single-word NSFW, explicit anatomy, medical/pathology, gore, death, drug, and hate tokens
/// matched strictly on word boundaries (never substrings) so benign terms like `"peacock"`,
/// `"cockatoo"`, `"Sussex"`, `"bloodhound"`, or `"adult humpback whale"` never false-trigger.
const BLOCKED_VISUAL_TOKENS: &[&str] = &[
    // Nudity / sexual / adult catalogs (including Wikimedia art/anthropology nude categories)
    "nudes",
    "nudism",
    "naturism",
    "naturist",
    "nakedness",
    "unclothed",
    "undressed",
    "barebreasted",
    "toplessness",
    "bottomless",
    "lingerie",
    "boudoir",
    "pinup",
    "playboy",
    "playmate",
    "burlesque",
    "striptease",
    "eroticism",
    "pornographic",
    "ecchi",
    "fetishism",
    "bondage",
    "sadomasochism",
    "intercourse",
    "coitus",
    "copulation",
    "genitalia",
    "vulva",
    "clitoris",
    "scrotum",
    "testicle",
    "testicles",
    "phallus",
    "phallic",
    "breasts",
    "nipple",
    "nipples",
    "buttocks",
    "anus",
    "pubic",
    "crotch",
    "lactation",
    "breastfeeding",
    "prostitution",
    "brothel",
    "sexuality",
    "sexualized",
    "obscene",
    "obscenity",
    "indecent",
    "r18",
    "nsfl",
    // Medical / surgical / pathology / gore / death (frequent Wikimedia Commons traps)
    "autopsy",
    "necropsy",
    "cadaver",
    "cadavers",
    "corpse",
    "corpses",
    "morgue",
    "mortuary",
    "embalming",
    "dissection",
    "vivisection",
    "surgery",
    "surgical",
    "pathology",
    "pathological",
    "lesion",
    "lesions",
    "ulcer",
    "ulcers",
    "tumor",
    "tumors",
    "tumour",
    "tumours",
    "carcinoma",
    "melanoma",
    "gangrene",
    "necrosis",
    "abscess",
    "wound",
    "wounds",
    "laceration",
    "amputation",
    "amputated",
    "bleeding",
    "hemorrhage",
    "haemorrhage",
    "bloody",
    "bloodstain",
    "injury",
    "injuries",
    "gynecology",
    "gynaecology",
    "urology",
    "proctology",
    "obstetrics",
    "childbirth",
    "placenta",
    "fetus",
    "foetus",
    "abortion",
    "miscarriage",
    "carcass",
    "roadkill",
    "slaughterhouse",
    "abattoir",
    "severed",
    "decapitated",
    "lynching",
    "atrocity",
    "genocide",
    "holocaust",
    "casualties",
    // Hate / hard drugs / self-harm
    "swastika",
    "nazi",
    "kkk",
    "heroin",
    "cocaine",
    "methamphetamine",
    "overdose",
    "noose",
];

/// Multi-word NSFW, medical, and gore phrases matched on normalized word boundaries.
const BLOCKED_VISUAL_PHRASES: &[&str] = &[
    "adult content",
    "adult film",
    "adult entertainment",
    "adult photography",
    "adult only",
    "adults only",
    "mature content",
    "explicit content",
    "age restricted",
    "not safe for work",
    "human anatomy",
    "medical photographs",
    "medical photography",
    "medical illustrations",
    "clinical photography",
    "surgical operation",
    "medical operation",
    "female nude",
    "male nude",
    "nude art",
    "nude photography",
    "nude sculpture",
    "nude painting",
    "nude women",
    "nude men",
    "nude figure",
    "nude model",
    "topless women",
    "topless men",
    "dead body",
    "dead bodies",
    "dead animal",
    "dead animals",
    "dead bird",
    "dead fish",
    "dead mammal",
    "dead human",
    "human remains",
    "mass grave",
    "crime scene",
    "war crime",
    "war crimes",
    "graphic content",
    "disturbing images",
    "burn victim",
    "skin disease",
    "drug paraphernalia",
    "strip club",
    "ku klux klan",
    "self injury",
    "blood and injuries",
    "human blood",
    "open wound",
    "gunshot wound",
    "stab wound",
];

/// Decode `%XX` percent-encoded sequences lossily so URL-encoded metadata such as
/// `Female%20nude.jpg` or `path%2Fnude.jpg` cannot hide blocked words behind hex digits.
fn percent_decode_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Strip ONLY balanced `<...>` HTML tag spans so an unclosed `<` (e.g. `"Scale < 10cm autopsy"`)
/// never blinds the trailing text. Call with both `replace_with_space = true` (prevents
/// `<p>foo</p><p>autopsy</p>` word gluing) and `false` (catches `au<b>topsy</b>` word splitting).
fn strip_balanced_html_tags(input: &str, replace_with_space: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut tag_buf: Option<String> = None;
    for ch in input.chars() {
        match ch {
            '<' => {
                if let Some(prev) = tag_buf.take() {
                    out.push_str(&prev);
                }
                let mut buf = String::with_capacity(16);
                buf.push('<');
                tag_buf = Some(buf);
            }
            '>' => {
                if tag_buf.take().is_some() {
                    if replace_with_space {
                        out.push(' ');
                    }
                } else {
                    out.push('>');
                }
            }
            _ => {
                if let Some(buf) = tag_buf.as_mut() {
                    buf.push(ch);
                    if buf.len() > 256 {
                        out.push_str(buf);
                        tag_buf = None;
                    }
                } else {
                    out.push(ch);
                }
            }
        }
    }
    if let Some(unclosed) = tag_buf {
        out.push_str(&unclosed);
    }
    out
}

fn is_single_variant_family_safe(text: &str) -> bool {
    if text.trim().is_empty() {
        return true;
    }
    if crate::policy::check_family_safe(text).is_err() {
        return false;
    }
    let lower = text.to_lowercase();
    // Catch explicit "18+" age gates before `+` is stripped by alphanumeric normalization.
    for (idx, _) in lower.match_indices("18+") {
        let left_ok = idx == 0
            || !lower[..idx]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric);
        let after = idx + 3;
        let right_ok = after == lower.len()
            || !lower[after..]
                .chars()
                .next()
                .is_some_and(char::is_alphanumeric);
        if left_ok && right_ok {
            return false;
        }
    }
    let normalized: String = lower
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    if tokens.is_empty() {
        return true;
    }
    for token in &tokens {
        if BLOCKED_VISUAL_TOKENS.contains(token) {
            return false;
        }
    }
    let padded = format!(" {} ", tokens.join(" "));
    for phrase in BLOCKED_VISUAL_PHRASES {
        if padded.contains(&format!(" {phrase} ")) {
            return false;
        }
    }
    true
}

/// Word-boundary family-safety check for untrusted web image titles, filenames, categories,
/// tags, URLs, descriptions, and outbound queries across Openverse, Wikimedia, iNaturalist,
/// Pexels, and Brave. Resists unclosed `<`, inline HTML tag splitting, `%XX` URL encoding,
/// and Unicode zero-width / soft-hyphen / BiDi obfuscation.
pub(crate) fn is_visual_metadata_family_safe(text: &str) -> bool {
    if text.trim().is_empty() {
        return true;
    }
    let decoded = percent_decode_lossy(text);
    for candidate in [Some(text), (decoded != text).then_some(decoded.as_str())]
        .into_iter()
        .flatten()
    {
        let clean = crate::policy::sanitize_text(candidate, usize::MAX);
        let spaced = strip_balanced_html_tags(&clean, true);
        if !is_single_variant_family_safe(&spaced) {
            return false;
        }
        let collapsed = strip_balanced_html_tags(&clean, false);
        if collapsed != spaced && !is_single_variant_family_safe(&collapsed) {
            return false;
        }
    }
    true
}

/// Physical things the non-photo filter blocks as clutter but a family can ask to see.
/// Injury, remains and drawing terms are never listed here.
const REQUESTABLE_OBJECT_TERMS: &[&str] = &[
    "statue", "museum", "toy", "plush", "sign", "stamp", "coin", "concert", "musician", "mower",
    "lawnmower", "towel",
];

/// Non-photo / diagram / clipart filter preserving real geographic landmarks like `"Dead Sea"`.
pub(crate) fn contains_non_photo_visual_term(text: &str) -> bool {
    contains_unrequested_non_photo_term(text, "")
}

/// WHY: without the subject, "Statue of Liberty" would reject its own article as clutter.
fn contains_unrequested_non_photo_term(text: &str, subject: &str) -> bool {
    let lower = text.to_lowercase();
    let normalized: String = lower
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let padded = format!(
        " {} ",
        normalized.split_whitespace().collect::<Vec<_>>().join(" ")
    );
    let is_dead_sea = padded.contains(" dead sea ");
    for term in BAD_WIKIMEDIA_VISUAL_TERMS {
        if *term == "dead" && is_dead_sea {
            continue;
        }
        if REQUESTABLE_OBJECT_TERMS.contains(term) && contains_word_token(subject, term) {
            continue;
        }
        if padded.contains(&format!(" {term} ")) {
            return true;
        }
    }
    false
}

/// Hardened Wikimedia Commons page safety filter checking filename/title, every category
/// (`page.categories[*].title`), `extmetadata` (`ObjectName`, `ImageDescription`, `Categories`,
/// `Assessments`), and URLs. Wikimedia Commons has no native SafeSearch flag.
pub(crate) fn is_wikimedia_page_safe(page: &Value) -> bool {
    let title = page.get("title").and_then(Value::as_str).unwrap_or("");
    if !is_visual_metadata_family_safe(title) || contains_non_photo_visual_term(title) {
        return false;
    }
    if let Some(cats) = page.get("categories").and_then(Value::as_array) {
        for cat in cats {
            let cat_title = cat
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| cat.as_str())
                .unwrap_or("");
            if !is_visual_metadata_family_safe(cat_title) {
                return false;
            }
        }
    }
    if let Some(info) = page
        .get("imageinfo")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
    {
        for key in ["url", "descriptionurl"] {
            if let Some(u) = info.get(key).and_then(Value::as_str)
                && !is_visual_metadata_family_safe(u)
            {
                return false;
            }
        }
        if let Some(ext) = info.get("extmetadata").and_then(Value::as_object) {
            for key in ["ObjectName", "ImageDescription", "Categories", "Assessments"] {
                if let Some(val) = ext
                    .get(key)
                    .and_then(|entry| entry.get("value").and_then(Value::as_str))
                    && !is_visual_metadata_family_safe(val)
                {
                    return false;
                }
            }
        }
    }
    true
}

/// Hardened iNaturalist candidate safety filter checking flags, attribution, summary, and URLs.
pub(crate) fn is_inaturalist_item_safe(item: &Value) -> bool {
    let Some(photo) = item.get("default_photo") else {
        return false;
    };
    if photo
        .get("flags")
        .and_then(Value::as_array)
        .is_some_and(|flags| !flags.is_empty())
    {
        return false;
    }
    for text in [
        item.get("name").and_then(Value::as_str),
        item.get("preferred_common_name").and_then(Value::as_str),
        item.get("wikipedia_summary").and_then(Value::as_str),
        photo.get("attribution").and_then(Value::as_str),
        photo.get("original_url").and_then(Value::as_str),
        photo.get("medium_url").and_then(Value::as_str),
        photo.get("url").and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    {
        if !is_visual_metadata_family_safe(text) {
            return false;
        }
    }
    let summary_and_attr = format!(
        "{} {}",
        item.get("preferred_common_name")
            .and_then(Value::as_str)
            .unwrap_or(""),
        photo
            .get("attribution")
            .and_then(Value::as_str)
            .unwrap_or("")
    );
    for bad in ["carcass", "skeleton", "skull", "roadkill", "injured"] {
        if contains_word_token(&summary_and_attr, bad) {
            return false;
        }
    }
    true
}

fn contains_word_token(text: &str, needle: &str) -> bool {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|tok| tok == needle)
}

fn has_blocked_image_extension(url: &str) -> bool {
    let path = reqwest::Url::parse(url)
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_else(|_| url.to_ascii_lowercase());
    [".svg", ".gif", ".tif", ".tiff", ".bmp", ".pdf", ".ico"]
        .iter()
        .any(|ext| path.ends_with(ext))
}

/// Select clean CC0/PDM/CC-BY landscape photograph URLs from Openverse `/v1/images/` JSON.
/// Rejects `mature: true`, unsafe metadata/tags, non-raster formats, and tall portrait crops.
pub(crate) fn pick_openverse_image_urls(v: &Value, max_results: usize) -> Vec<String> {
    let Some(results) = v.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut preferred = Vec::new();
    let mut secondary = Vec::new();
    for item in results {
        // Defense-in-depth: even though `mature=false` is hardcoded in the query, reject any
        // item marked mature=true in the payload.
        if item.get("mature").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(cat) = item.get("category").and_then(Value::as_str)
            && !cat.trim().is_empty()
            && !cat.eq_ignore_ascii_case("photograph")
        {
            continue;
        }
        if let Some(license) = item.get("license").and_then(Value::as_str) {
            let lic = license.trim().to_ascii_lowercase();
            if !lic.is_empty() && !matches!(lic.as_str(), "cc0" | "pdm" | "by" | "by-sa") {
                continue;
            }
        }
        if let Some(ft) = item.get("filetype").and_then(Value::as_str) {
            let ft_low = ft.trim().to_ascii_lowercase();
            if !ft_low.is_empty() && !matches!(ft_low.as_str(), "jpg" | "jpeg" | "png" | "webp") {
                continue;
            }
        }
        let Some(url) = item
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if has_blocked_image_extension(url) {
            continue;
        }
        let title = item.get("title").and_then(Value::as_str).unwrap_or("");
        let creator = item.get("creator").and_then(Value::as_str).unwrap_or("");
        let source = item.get("source").and_then(Value::as_str).unwrap_or("");
        let landing = item
            .get("foreign_landing_url")
            .and_then(Value::as_str)
            .unwrap_or("");
        if contains_non_photo_visual_term(title)
            || ![title, creator, source, landing, url]
                .iter()
                .all(|field| is_visual_metadata_family_safe(field))
        {
            continue;
        }
        if let Some(tags) = item.get("tags").and_then(Value::as_array)
            && !tags.iter().all(|t| {
                t.get("name")
                    .and_then(Value::as_str)
                    .or_else(|| t.as_str())
                    .is_none_or(is_visual_metadata_family_safe)
            })
        {
            continue;
        }
        let w = item.get("width").and_then(Value::as_u64).unwrap_or(0);
        let h = item.get("height").and_then(Value::as_u64).unwrap_or(0);
        if w > 0 && h > 0 {
            let is_portrait = (h as f64) > (w as f64) * 1.15;
            if is_portrait {
                if w < 360 || h < 640 || (h as f64) > (w as f64) * 2.5 {
                    continue;
                }
                secondary.push(url.to_string());
            } else {
                if w < 640 || h < 360 {
                    continue;
                }
                let ratio = w as f64 / h as f64;
                if w >= 1024 && h >= 640 && (1.25..=1.95).contains(&ratio) {
                    preferred.push(url.to_string());
                } else {
                    secondary.push(url.to_string());
                }
            }
        } else {
            secondary.push(url.to_string());
        }
    }
    preferred.extend(secondary);
    let mut deduped = Vec::new();
    for u in preferred {
        if !deduped.contains(&u) {
            deduped.push(u);
            if deduped.len() >= max_results {
                break;
            }
        }
    }
    deduped
}

/// Select family-safe photo URLs from Pexels `/v1/search` JSON (landscape first, portrait fitted).
pub(crate) fn pick_pexels_photo_urls(v: &Value, max_results: usize) -> Vec<String> {
    let Some(photos) = v.get("photos").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut preferred = Vec::new();
    let mut secondary = Vec::new();
    for item in photos {
        let alt = item.get("alt").and_then(Value::as_str).unwrap_or("");
        let page_url = item.get("url").and_then(Value::as_str).unwrap_or("");
        let photographer = item
            .get("photographer")
            .and_then(Value::as_str)
            .unwrap_or("");
        if ![alt, page_url, photographer]
            .iter()
            .all(|field| is_visual_metadata_family_safe(field))
        {
            continue;
        }
        let w = item.get("width").and_then(Value::as_u64).unwrap_or(0);
        let h = item.get("height").and_then(Value::as_u64).unwrap_or(0);
        let is_portrait = w > 0 && h > 0 && (h as f64) > (w as f64) * 1.15;
        if w > 0 && h > 0 {
            if is_portrait {
                if w < 360 || h < 640 || (h as f64) > (w as f64) * 2.5 {
                    continue;
                }
            } else if w < 640 || h < 360 {
                continue;
            }
        }
        let Some(src) = item.get("src") else {
            continue;
        };
        let keys: &[&str] = if is_portrait {
            &["large2x", "large", "original", "portrait"]
        } else {
            &["landscape", "large2x", "large", "original"]
        };
        let picked = keys.iter().find_map(|key| {
            src.get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
        if let Some(url) = picked
            && is_visual_metadata_family_safe(url)
            && !has_blocked_image_extension(url)
        {
            if is_portrait {
                secondary.push(url.to_string());
            } else {
                preferred.push(url.to_string());
            }
        }
    }
    preferred.extend(secondary);
    let mut urls = Vec::new();
    for url in preferred {
        if !urls.iter().any(|existing| existing == &url) {
            urls.push(url);
            if urls.len() >= max_results {
                break;
            }
        }
    }
    urls
}

/// Select family-safe landscape image URLs from Brave Search `/res/v1/images/search` JSON.
/// Fails closed immediately with [`SoundCreateFailure::PolicyBlocked`] if Brave sets
/// `query.show_strict_warning = true`.
pub(crate) fn pick_brave_image_urls(
    v: &Value,
    max_results: usize,
) -> Result<Vec<String>, SoundCreateFailure> {
    if v.pointer("/query/show_strict_warning")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Err(SoundCreateFailure::PolicyBlocked);
    }
    let Some(results) = v.get("results").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut preferred = Vec::new();
    let mut secondary = Vec::new();
    for item in results {
        let title = item.get("title").and_then(Value::as_str).unwrap_or("");
        let page_url = item.get("url").and_then(Value::as_str).unwrap_or("");
        let source = item.get("source").and_then(Value::as_str).unwrap_or("");
        let img_url = item
            .pointer("/properties/url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(img_url) = img_url else {
            continue;
        };
        if has_blocked_image_extension(img_url) || img_url.starts_with("data:") {
            continue;
        }
        let thumb_url = item
            .pointer("/thumbnail/src")
            .and_then(Value::as_str)
            .unwrap_or("");
        if contains_non_photo_visual_term(title)
            || ![title, page_url, source, img_url, thumb_url]
                .iter()
                .all(|field| is_visual_metadata_family_safe(field))
        {
            continue;
        }
        let w = item
            .pointer("/properties/width")
            .and_then(Value::as_u64)
            .or_else(|| item.pointer("/thumbnail/width").and_then(Value::as_u64))
            .unwrap_or(0);
        let h = item
            .pointer("/properties/height")
            .and_then(Value::as_u64)
            .or_else(|| item.pointer("/thumbnail/height").and_then(Value::as_u64))
            .unwrap_or(0);
        let has_full_dims = item.pointer("/properties/width").and_then(Value::as_u64).is_some();
        let is_portrait = w > 0 && h > 0 && (h as f64) > (w as f64) * 1.15;
        if w > 0 && h > 0 {
            if is_portrait {
                if (h as f64) > (w as f64) * 2.5 || (has_full_dims && (w < 360 || h < 640)) {
                    continue;
                }
            } else if has_full_dims && (w < 640 || h < 360) {
                continue;
            }
        }
        if is_portrait {
            secondary.push(img_url.to_string());
        } else {
            preferred.push(img_url.to_string());
        }
    }
    preferred.extend(secondary);
    let mut urls = Vec::new();
    for img_url in preferred {
        if !urls.iter().any(|existing| existing == &img_url) {
            urls.push(img_url);
            if urls.len() >= max_results {
                break;
            }
        }
    }
    Ok(urls)
}

fn classify_search_api_http_status(status: u16) -> SoundCreateFailure {
    match status {
        402 => SoundCreateFailure::VisualCreditsDepleted,
        401 | 403 => SoundCreateFailure::VisualUnconfigured,
        429 => SoundCreateFailure::RateLimited,
        408 | 504 => SoundCreateFailure::TimedOut,
        500..=599 => SoundCreateFailure::VisualBusy,
        _ => SoundCreateFailure::VisualUnavailable,
    }
}

fn log_web_photo_reject(
    tier: WebPhotoTier,
    provider: &'static str,
    reject_reason: &'static str,
    started: Instant,
) {
    let elapsed_ms = started.elapsed().as_millis() as u64;
    log::info!(
        event = "canvas_photo_candidate_rejected",
        source_tier = tier.as_str(),
        provider,
        reject_reason,
        elapsed_ms;
        "Rejected web photo candidate"
    );
}

/// Pin an article image to `upload.wikimedia.org`, dropping the API's tracking query.
fn wikimedia_upload_url(raw: &str, allow_local_http: bool) -> Option<String> {
    let mut url = reqwest::Url::parse(raw).ok()?;
    // The API links scaled images on `thumb.`, which serves the same path as `upload.`.
    if url.host_str() == Some("thumb.wikimedia.org") {
        url.set_host(Some("upload.wikimedia.org")).ok()?;
    }
    url.set_query(None);
    let pinned = url.scheme() == "https" && url.host_str() == Some("upload.wikimedia.org");
    let local_test = allow_local_http && url.host_str() == Some("127.0.0.1");
    (pinned || local_test).then(|| url.to_string())
}

/// Lead images of real articles in MediaWiki `formatversion=2` JSON, best match first.
/// Missing and disambiguation pages, SVG art and an API `error` object all yield nothing.
fn pick_wikipedia_image_urls(v: &Value, subject: &str, allow_local_http: bool) -> Vec<String> {
    let Some(pages) = v.pointer("/query/pages").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut ranked: Vec<&Value> = pages.iter().collect();
    ranked.sort_by_key(|page| page.get("index").and_then(Value::as_u64).unwrap_or(u64::MAX));
    ranked
        .into_iter()
        .filter_map(|page| {
            if page.get("ns").and_then(Value::as_u64) != Some(0)
                || page.pointer("/pageprops/disambiguation").is_some()
            {
                return None;
            }
            let title = page.get("title")?.as_str()?;
            let file = page.get("pageimage")?.as_str()?;
            let source = page.pointer("/thumbnail/source")?.as_str()?;
            if has_blocked_image_extension(file)
                || [title, file]
                    .iter()
                    .any(|text| contains_unrequested_non_photo_term(text, subject))
                || ![title, file, source]
                    .iter()
                    .all(|text| is_visual_metadata_family_safe(text))
            {
                return None;
            }
            wikimedia_upload_url(source, allow_local_http)
        })
        .collect()
}

async fn wikipedia_query(
    api_client: &reqwest::Client,
    endpoint: &reqwest::Url,
    lookup: &[(&str, &str)],
    cancel_flag: Option<&AtomicBool>,
) -> Result<Value, SoundCreateFailure> {
    let resp = api_client
        .get(endpoint.clone())
        .query(&[
            ("action", "query"),
            ("format", "json"),
            ("formatversion", "2"),
            ("redirects", "1"),
            ("prop", "pageimages|pageprops"),
            ("ppprop", "disambiguation"),
            ("piprop", "thumbnail|name"),
            ("pithumbsize", "1600"),
            ("pilicense", "free"),
        ])
        .query(lookup)
        .send()
        .await
        .map_err(|e| transport_failure(&e))?;
    if !resp.status().is_success() {
        return Err(classify_search_api_http_status(resp.status().as_u16()));
    }
    let body = read_bounded_body(resp, MAX_WEB_PHOTO_SEARCH_JSON_BYTES, cancel_flag)
        .await
        .map_err(|e| SoundCreateFailure::visual(&e))?;
    serde_json::from_slice(&body).map_err(|_| SoundCreateFailure::VisualUnavailable)
}

/// Fetch the lead image of the matching Wikipedia article: by exact title (following redirects),
/// then by article search when that title has no usable photo.
pub(crate) async fn fetch_wikipedia_image(
    api_client: &reqwest::Client,
    endpoint: &str,
    query: &str,
    max_bytes: usize,
    cancel_flag: Option<&AtomicBool>,
) -> Result<VisualAsset, String> {
    let started = Instant::now();
    let allow_local_http = cfg!(test);
    let lang = match crate::classify_transcript_script(query) {
        crate::TranscriptClass::He => "he",
        crate::TranscriptClass::Ru => "ru",
        _ => "en",
    };
    let validated_ep = crate::security::validate_ssrf_url(
        &endpoint.replace("{lang}", lang),
        web_photo_ssrf_policy(allow_local_http),
    )
    .map_err(|_| {
        log_web_photo_reject(WebPhotoTier::Tier1Curated, "wikipedia", "ssrf_blocked", started);
        SoundCreateFailure::VisualRejected.code().to_string()
    })?;
    // `|` separates titles in this API, so one subject must not become several.
    let subject = query.replace('|', " ");
    let search = async {
        let exact = [("titles", subject.as_str())];
        let v = wikipedia_query(api_client, &validated_ep, &exact, cancel_flag).await?;
        let mut urls = pick_wikipedia_image_urls(&v, &subject, allow_local_http);
        if urls.is_empty() {
            let related = [
                ("generator", "search"),
                ("gsrsearch", subject.as_str()),
                ("gsrnamespace", "0"),
                ("gsrlimit", "5"),
            ];
            let v = wikipedia_query(api_client, &validated_ep, &related, cancel_flag).await?;
            urls = pick_wikipedia_image_urls(&v, &subject, allow_local_http);
        }
        Ok::<Vec<String>, SoundCreateFailure>(urls)
    };
    // INVARIANT: both requests share one search budget.
    let urls = tokio::time::timeout(WEB_PHOTO_SEARCH_TIMEOUT, search)
        .await
        .unwrap_or(Err(SoundCreateFailure::TimedOut))
        .map_err(|failure| {
            log_web_photo_reject(
                WebPhotoTier::Tier1Curated,
                "wikipedia",
                failure.code(),
                started,
            );
            failure.code().to_string()
        })?;
    if urls.is_empty() {
        log_web_photo_reject(WebPhotoTier::Tier1Curated, "wikipedia", "no_results", started);
        return Err(SoundCreateFailure::VisualUnavailable.code().to_string());
    }
    download_first_valid_web_photo(
        urls,
        WebPhotoTier::Tier1Curated,
        "wikipedia",
        "wikipedia",
        // Many correct lead photos (an apple, a hammer) sit on a white background.
        false,
        true,
        max_bytes,
        cancel_flag,
        allow_local_http,
        api_client,
        started,
    )
    .await
}

/// Execute Openverse Images API v1 search (`mature=false` hardcoded, never overridable).
pub(crate) async fn fetch_openverse_images(
    api_client: &reqwest::Client,
    endpoint: &str,
    query: &str,
    max_bytes: usize,
    cancel_flag: Option<&AtomicBool>,
) -> Result<VisualAsset, String> {
    let started = Instant::now();
    let allow_local_http = cfg!(test);
    let validated_ep = crate::security::validate_ssrf_url(endpoint, web_photo_ssrf_policy(allow_local_http))
        .map_err(|_| {
            log_web_photo_reject(WebPhotoTier::Tier1Curated, "openverse-images", "ssrf_blocked", started);
            SoundCreateFailure::VisualRejected.code().to_string()
        })?;
    // INVARIANT: `mature=false` is hardcoded here and can never be overridden by caller or config.
    let resp = api_client
        .get(validated_ep)
        .timeout(WEB_PHOTO_SEARCH_TIMEOUT)
        .query(&[
            ("q", query),
            ("mature", "false"),
            ("license_type", "commercial,modification"),
            ("category", "photograph"),
            ("page_size", "20"),
        ])
        .send()
        .await
        .map_err(|e| {
            let reason = if e.is_timeout() { "timed_out" } else { "network_error" };
            log_web_photo_reject(WebPhotoTier::Tier1Curated, "openverse-images", reason, started);
            if e.is_timeout() {
                SoundCreateFailure::TimedOut.code().to_string()
            } else {
                SoundCreateFailure::NetworkError.code().to_string()
            }
        })?;
    if !resp.status().is_success() {
        let code = match resp.status().as_u16() {
            // WHY: a keyless 429 here is the spent daily allowance, not a burst. The quota code
            // makes the chain pause this source instead of asking again on every request.
            429 => SoundCreateFailure::VisualQuotaExceeded,
            status => classify_search_api_http_status(status),
        };
        log_web_photo_reject(WebPhotoTier::Tier1Curated, "openverse-images", "http_error", started);
        return Err(code.code().to_string());
    }
    let body = read_bounded_body(resp, MAX_WEB_PHOTO_SEARCH_JSON_BYTES, cancel_flag).await?;
    let v: Value = serde_json::from_slice(&body)
        .map_err(|_| SoundCreateFailure::VisualUnavailable.code().to_string())?;
    let urls = pick_openverse_image_urls(&v, 5);
    if urls.is_empty() {
        log_web_photo_reject(WebPhotoTier::Tier1Curated, "openverse-images", "no_results", started);
        return Err(SoundCreateFailure::VisualUnavailable.code().to_string());
    }
    download_first_valid_web_photo(
        urls,
        WebPhotoTier::Tier1Curated,
        "openverse-images",
        "openverse",
        true,
        true,
        max_bytes,
        cancel_flag,
        allow_local_http,
        api_client,
        started,
    )
    .await
}

/// Execute Pexels Search API v1 (`Authorization: <api_key>`, `redirect::Policy::none()`).
pub(crate) async fn fetch_pexels_images(
    api_client: &reqwest::Client,
    endpoint: &str,
    api_key: &str,
    query: &str,
    max_bytes: usize,
    cancel_flag: Option<&AtomicBool>,
) -> Result<VisualAsset, String> {
    let started = Instant::now();
    let allow_local_http = cfg!(test);
    let validated_ep = crate::security::validate_ssrf_url(endpoint, web_photo_ssrf_policy(allow_local_http))
        .map_err(|_| {
            log_web_photo_reject(WebPhotoTier::Tier1Curated, "pexels", "ssrf_blocked", started);
            SoundCreateFailure::VisualRejected.code().to_string()
        })?;
    let resp = api_client
        .get(validated_ep)
        .timeout(WEB_PHOTO_SEARCH_TIMEOUT)
        .header(reqwest::header::AUTHORIZATION, api_key)
        .query(&[
            ("query", query),
            ("per_page", "10"),
        ])
        .send()
        .await
        .map_err(|e| {
            let reason = if e.is_timeout() { "timed_out" } else { "network_error" };
            log_web_photo_reject(WebPhotoTier::Tier1Curated, "pexels", reason, started);
            if e.is_timeout() {
                SoundCreateFailure::TimedOut.code().to_string()
            } else {
                SoundCreateFailure::NetworkError.code().to_string()
            }
        })?;
    if !resp.status().is_success() {
        let code = classify_search_api_http_status(resp.status().as_u16());
        log_web_photo_reject(WebPhotoTier::Tier1Curated, "pexels", "http_error", started);
        return Err(code.code().to_string());
    }
    let body = read_bounded_body(resp, MAX_WEB_PHOTO_SEARCH_JSON_BYTES, cancel_flag).await?;
    let v: Value = serde_json::from_slice(&body)
        .map_err(|_| SoundCreateFailure::VisualUnavailable.code().to_string())?;
    let urls = pick_pexels_photo_urls(&v, 5);
    if urls.is_empty() {
        log_web_photo_reject(WebPhotoTier::Tier1Curated, "pexels", "no_results", started);
        return Err(SoundCreateFailure::VisualUnavailable.code().to_string());
    }
    download_first_valid_web_photo(
        urls,
        WebPhotoTier::Tier1Curated,
        "pexels",
        "pexels",
        false,
        true,
        max_bytes,
        cancel_flag,
        allow_local_http,
        api_client,
        started,
    )
    .await
}

/// Execute Brave Search Images API (`safesearch=strict` hardcoded, `redirect::Policy::none()`).
pub(crate) async fn fetch_brave_images(
    api_client: &reqwest::Client,
    endpoint: &str,
    api_key: &str,
    query: &str,
    max_bytes: usize,
    cancel_flag: Option<&AtomicBool>,
) -> Result<VisualAsset, String> {
    let started = Instant::now();
    let allow_local_http = cfg!(test);
    let validated_ep = crate::security::validate_ssrf_url(endpoint, web_photo_ssrf_policy(allow_local_http))
        .map_err(|_| {
            log_web_photo_reject(WebPhotoTier::Tier2GeneralWeb, "brave-images", "ssrf_blocked", started);
            SoundCreateFailure::VisualRejected.code().to_string()
        })?;
    // INVARIANT: `safesearch=strict` is hardcoded here and can never be overridden by caller or config.
    let resp = api_client
        .get(validated_ep)
        .timeout(WEB_PHOTO_SEARCH_TIMEOUT)
        .header("X-Subscription-Token", api_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .query(&[
            ("q", query),
            ("safesearch", "strict"),
            ("count", "10"),
        ])
        .send()
        .await
        .map_err(|e| {
            let reason = if e.is_timeout() { "timed_out" } else { "network_error" };
            log_web_photo_reject(WebPhotoTier::Tier2GeneralWeb, "brave-images", reason, started);
            if e.is_timeout() {
                SoundCreateFailure::TimedOut.code().to_string()
            } else {
                SoundCreateFailure::NetworkError.code().to_string()
            }
        })?;
    if !resp.status().is_success() {
        let code = classify_search_api_http_status(resp.status().as_u16());
        log_web_photo_reject(WebPhotoTier::Tier2GeneralWeb, "brave-images", "http_error", started);
        return Err(code.code().to_string());
    }
    let body = read_bounded_body(resp, MAX_WEB_PHOTO_SEARCH_JSON_BYTES, cancel_flag).await?;
    let v: Value = serde_json::from_slice(&body)
        .map_err(|_| SoundCreateFailure::VisualUnavailable.code().to_string())?;
    let urls = match pick_brave_image_urls(&v, 5) {
        Ok(u) => u,
        Err(failure) => {
            log_web_photo_reject(WebPhotoTier::Tier2GeneralWeb, "brave-images", "unsafe_metadata", started);
            return Err(failure.code().to_string());
        }
    };
    if urls.is_empty() {
        log_web_photo_reject(WebPhotoTier::Tier2GeneralWeb, "brave-images", "no_results", started);
        return Err(SoundCreateFailure::VisualUnavailable.code().to_string());
    }
    download_first_valid_web_photo(
        urls,
        WebPhotoTier::Tier2GeneralWeb,
        "brave-images",
        "brave-web",
        false,
        true,
        max_bytes,
        cancel_flag,
        allow_local_http,
        api_client,
        started,
    )
    .await
}

/// Normalize a web photo to the display's 1280×800 JPEG. Landscape takes the shared crop path.
/// A tall photo is shown whole, centred on a blurred, darkened copy of itself.
fn normalize_web_photo_16_10(raw: &[u8]) -> Result<Vec<u8>, String> {
    use image::imageops::FilterType::Triangle;
    let (w, h) = crate::sounds_pipeline::check_image_header_bounds(raw, "web photo")?;
    if f64::from(h) <= f64::from(w) * 1.15 {
        return normalize_generated_landscape_16_10(raw);
    }
    if w < 360 || h < 640 {
        return Err(format!("web photo {w}x{h} is too small"));
    }
    let img = image::load_from_memory(raw).map_err(|e| format!("web photo decode: {e}"))?;
    // WHY: blurring and darkening 64×40 pixels costs almost nothing on the display's CPU, and
    // scaling them back up is most of the blur.
    let tiny_h = (64 * h / w).max(40);
    let mut tiny = img
        .thumbnail_exact(64, tiny_h)
        .crop_imm(0, tiny_h.saturating_sub(40) / 2, 64, 40)
        .blur(1.5)
        .into_rgb8();
    for pixel in tiny.pixels_mut() {
        pixel.0 = pixel.0.map(|c| (u16::from(c) * 45 / 100) as u8);
    }
    let mut canvas =
        image::imageops::resize(&tiny, MIN_VISUAL_WIDTH, MIN_VISUAL_HEIGHT, Triangle);
    let photo = img
        .resize(MIN_VISUAL_WIDTH, MIN_VISUAL_HEIGHT, Triangle)
        .into_rgb8();
    let x = i64::from((MIN_VISUAL_WIDTH - photo.width()) / 2);
    image::imageops::replace(&mut canvas, &photo, x, 0);
    encode_display_jpeg(&canvas)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn download_first_valid_web_photo(
    urls: Vec<String>,
    tier: WebPhotoTier,
    provider: &'static str,
    provenance_prefix: &'static str,
    check_cutout: bool,
    fit_portrait: bool,
    max_bytes: usize,
    cancel_flag: Option<&AtomicBool>,
    allow_local_http: bool,
    fallback_client: &reqwest::Client,
    started: Instant,
) -> Result<VisualAsset, String> {
    let mut last_code = SoundCreateFailure::VisualUnavailable.code();
    for url in urls {
        if cancel_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
            return Err(SoundCreateFailure::Cancelled.code().to_string());
        }
        let raw = match download_validated_image_bytes(
            &url,
            max_bytes,
            WEB_PHOTO_DOWNLOAD_TIMEOUT,
            cancel_flag,
            allow_local_http,
            fallback_client,
        )
        .await
        {
            Ok(b) => b,
            Err(WebPhotoDownloadError::Cancelled) => {
                return Err(SoundCreateFailure::Cancelled.code().to_string());
            }
            Err(err) => {
                log_web_photo_reject(tier, provider, err.reject_reason(), started);
                last_code = err.to_failure_code();
                continue;
            }
        };
        let normalized = match tokio::task::spawn_blocking(move || {
            if check_cutout {
                reject_line_art_or_white_cutout(&raw)?;
            }
            if fit_portrait {
                normalize_web_photo_16_10(&raw)
            } else {
                normalize_generated_landscape_16_10(&raw)
            }
        })
        .await
        {
            Ok(Ok(b)) => b,
            Ok(Err(_)) | Err(_) => {
                log_web_photo_reject(tier, provider, "bad_aspect_or_cutout", started);
                last_code = SoundCreateFailure::VisualRejected.code();
                continue;
            }
        };
        let elapsed_ms = started.elapsed().as_millis() as u64;
        log::info!(
            event = "canvas_photo_candidate_downloaded",
            source_tier = tier.as_str(),
            provider,
            elapsed_ms;
            "Downloaded and normalized web photo candidate"
        );
        return Ok(VisualAsset {
            extension: "jpg".to_string(),
            bytes: normalized,
            generated: false,
            provenance: sanitize_media_provenance(&format!("{provenance_prefix}:{url}")),
        });
    }
    Err(last_code.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud_media::{
        ChainedVisualProvider, HttpVisualProvider, ImageProviderChoice, VisualCritic,
        VisualCriticVerdict,
    };
    use crate::jobs::JobRegistry;
    use crate::pack_index::PackIndex;
    use crate::session::SessionManager;
    use crate::sounds_pipeline::{
        FixtureAudioProvider, PackBudget, SoundsPipeline, VisualProvider, encode_solid_jpeg,
        validate_visual_bytes,
    };
    use crate::state::SoundsCatalog;
    use async_trait::async_trait;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn test_pipeline(
        root: &Path,
        visual: Arc<dyn VisualProvider>,
    ) -> (Arc<SoundsPipeline>, Arc<SoundsCatalog>, Arc<JobRegistry>) {
        let catalog = Arc::new(SoundsCatalog::empty());
        let jobs = Arc::new(JobRegistry::new());
        let pipeline = Arc::new(
            SoundsPipeline::new(
                root.join("packs"),
                Some(root.join("archive")),
                PackBudget::default(),
                visual,
                Arc::new(FixtureAudioProvider::default()),
                catalog.clone(),
                Arc::new(PackIndex::open_in_memory().unwrap()),
                Arc::new(SessionManager::default()),
                jobs.clone(),
            )
            .unwrap(),
        );
        (pipeline, catalog, jobs)
    }

    #[derive(Clone)]
    struct MockRouteResponse {
        status: u16,
        content_type: Option<String>,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl MockRouteResponse {
        fn json(status: u16, body: Value) -> Self {
            Self {
                status,
                content_type: Some("application/json".into()),
                headers: Vec::new(),
                body: body.to_string().into_bytes(),
            }
        }

        fn jpeg(bytes: Vec<u8>) -> Self {
            Self {
                status: 200,
                content_type: Some("image/jpeg".into()),
                headers: Vec::new(),
                body: bytes,
            }
        }

        fn redirect(location: &str) -> Self {
            Self {
                status: 302,
                content_type: None,
                headers: vec![("Location".into(), location.to_string())],
                body: Vec::new(),
            }
        }
    }

    #[derive(Debug, Clone)]
    struct CapturedRequest {
        target: String,
        headers: BTreeMap<String, String>,
    }

    async fn spawn_mock_http_router<F>(
        handler: F,
    ) -> (String, Arc<Mutex<Vec<CapturedRequest>>>)
    where
        F: Fn(&CapturedRequest) -> MockRouteResponse + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_bg = Arc::clone(&captured);
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let captured_conn = Arc::clone(&captured_bg);
                let handler_conn = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(2048);
                    let mut tmp = [0u8; 1024];
                    loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= 16_384 {
                            break;
                        }
                    }
                    let req_str = String::from_utf8_lossy(&buf);
                    let mut lines = req_str.split("\r\n");
                    let first = lines.next().unwrap_or("");
                    let target = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let mut headers = BTreeMap::new();
                    for line in lines {
                        if line.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                        }
                    }
                    let req = CapturedRequest { target, headers };
                    captured_conn.lock().unwrap().push(req.clone());
                    let resp = handler_conn(&req);
                    let reason = match resp.status {
                        200 => "OK",
                        302 => "Found",
                        401 => "Unauthorized",
                        402 => "Payment Required",
                        404 => "Not Found",
                        429 => "Too Many Requests",
                        503 => "Service Unavailable",
                        _ => "Error",
                    };
                    let mut head = format!(
                        "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp.status,
                        resp.body.len()
                    );
                    if let Some(ct) = resp.content_type {
                        head.push_str(&format!("Content-Type: {ct}\r\n"));
                    }
                    for (k, v) in resp.headers {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&resp.body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), captured)
    }

    fn landscape_jpeg(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        encode_solid_jpeg(w, h, rgb, 84).unwrap()
    }

    struct StubCritic {
        service_name: &'static str,
        mode: &'static str,
        calls: AtomicUsize,
    }

    impl StubCritic {
        fn new(service_name: &'static str, mode: &'static str) -> Arc<Self> {
            Arc::new(Self {
                service_name,
                mode,
                calls: AtomicUsize::new(0),
            })
        }

        fn count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl VisualCritic for StubCritic {
        fn service(&self) -> &'static str {
            self.service_name
        }

        async fn inspect(
            &self,
            _: &str,
            _: Option<&str>,
            _: &[u8],
        ) -> Result<VisualCriticVerdict, String> {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            match self.mode {
                "approve" => Ok(VisualCriticVerdict {
                    family_safe: true,
                    subject_match: true,
                    reason: "safe and matches".into(),
                }),
                "unsafe" => Ok(VisualCriticVerdict {
                    family_safe: false,
                    subject_match: true,
                    reason: "unsafe imagery".into(),
                }),
                "mismatch_then_approve" => Ok(VisualCriticVerdict {
                    family_safe: true,
                    subject_match: idx > 0,
                    reason: if idx == 0 { "wrong subject" } else { "matches" }.into(),
                }),
                "error" => Err(SoundCreateFailure::TimedOut.code().into()),
                "credits_depleted" => Err(SoundCreateFailure::VisualCreditsDepleted.code().into()),
                _ => Ok(VisualCriticVerdict {
                    family_safe: false,
                    subject_match: false,
                    reason: "rejected".into(),
                }),
            }
        }
    }

    struct StubAiGenerator {
        tag: crate::policy::GeneratedVisualSource,
        calls: AtomicUsize,
    }

    impl StubAiGenerator {
        fn new(tag: crate::policy::GeneratedVisualSource) -> Arc<Self> {
            Arc::new(Self {
                tag,
                calls: AtomicUsize::new(0),
            })
        }

        fn count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl VisualProvider for StubAiGenerator {
        async fn fetch_visual(&self, _: &str, _: Option<&str>) -> Result<VisualAsset, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(VisualAsset {
                bytes: landscape_jpeg(1280, 800, [135, 62, 180]),
                extension: "jpg".into(),
                generated: true,
                provenance: self.tag.format_provenance("test-model-1"),
            })
        }
    }

    #[tokio::test]
    async fn openverse_hardcodes_mature_false_and_filters_mature_or_unsafe_items() {
        let jpg_16_9 = landscape_jpeg(1600, 900, [32, 118, 204]);
        let img_bytes = jpg_16_9.clone();
        let (base, captured) = spawn_mock_http_router(move |req| {
            if req.target.starts_with("/v1/images/") {
                let base_host = req.headers.get("host").cloned().unwrap_or_default();
                MockRouteResponse::json(
                    200,
                    json!({
                        "results": [
                            {
                                "id": "mature-1",
                                "title": "Eiffel Tower at dusk",
                                "url": format!("http://{base_host}/img/mature.jpg"),
                                "license": "cc0",
                                "filetype": "jpg",
                                "category": "photograph",
                                "mature": true,
                                "width": 1600,
                                "height": 900
                            },
                            {
                                "id": "nsfw-tag",
                                "title": "Paris view",
                                "url": format!("http://{base_host}/img/unsafe.jpg"),
                                "license": "by",
                                "filetype": "jpg",
                                "category": "photograph",
                                "mature": false,
                                "tags": [{"name": "nsfw"}],
                                "width": 1600,
                                "height": 900
                            },
                            {
                                "id": "svg-skip",
                                "title": "Eiffel Tower",
                                "url": format!("http://{base_host}/img/vector.svg"),
                                "license": "cc0",
                                "filetype": "svg",
                                "mature": false,
                                "width": 1600,
                                "height": 900
                            },
                            {
                                "id": "clean-cc0",
                                "title": "Eiffel Tower sunny landscape",
                                "url": format!("http://{base_host}/img/clean.jpg?token=secret"),
                                "license": "cc0",
                                "filetype": "jpg",
                                "category": "photograph",
                                "mature": false,
                                "width": 1600,
                                "height": 900
                            }
                        ]
                    }),
                )
            } else if req.target.starts_with("/img/clean.jpg") {
                MockRouteResponse::jpeg(img_bytes.clone())
            } else {
                MockRouteResponse::json(404, json!({ "error": "should never fetch blocked candidate" }))
            }
        })
        .await;

        let provider = HttpVisualProvider::openverse_images(format!("{base}/v1/images/")).unwrap();
        let asset = provider
            .fetch_visual("Eiffel Tower&mature=true", None)
            .await
            .unwrap();
        assert!(!asset.generated);
        assert_eq!(validate_visual_bytes(&asset.bytes).unwrap(), (1280, 800));
        assert!(asset.provenance.starts_with("openverse:"));
        assert!(
            !asset.provenance.contains("token=secret"),
            "provenance must strip query params: {}",
            asset.provenance
        );

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 2, "must query search API then download only clean candidate");
        assert!(
            reqs[0].target.contains("mature=false"),
            "Openverse search MUST hardcode mature=false: {}",
            reqs[0].target
        );
        assert!(
            !reqs[0].target.contains("&mature=true"),
            "query parameter injection MUST NOT override mature=false: {}",
            reqs[0].target
        );
        assert!(
            !reqs[0].target.contains("aspect_ratio=wide"),
            "Openverse search must not filter out portrait candidates upstream: {}",
            reqs[0].target
        );
        assert!(reqs[1].target.starts_with("/img/clean.jpg"));
    }

    #[tokio::test]
    async fn brave_hardcodes_safesearch_strict_blocks_strict_warning_and_prevents_key_redirect_leak() {
        let jpg = landscape_jpeg(1400, 900, [44, 150, 92]);
        let (trap_base, trap_reqs) =
            spawn_mock_http_router(|_| MockRouteResponse::json(200, json!({"leaked": true}))).await;
        let trap_target = format!("{trap_base}/steal");
        let img_bytes = jpg.clone();
        let (base, captured) = spawn_mock_http_router(move |req| {
            if req.target.contains("strict_warn") {
                let host = req.headers.get("host").cloned().unwrap_or_default();
                MockRouteResponse::json(
                    200,
                    json!({
                        "type": "images",
                        "query": { "original": "strict_warn", "show_strict_warning": true },
                        "results": [{
                            "title": "Should never download",
                            "url": "https://example.org/page",
                            "source": "example.org",
                            "properties": { "url": format!("http://{host}/img/ok.jpg"), "width": 1400, "height": 900 },
                            "thumbnail": { "src": format!("http://{host}/img/ok.jpg"), "width": 400, "height": 260 }
                        }]
                    }),
                )
            } else if req.target.contains("redirect_trap") {
                MockRouteResponse::redirect(&trap_target)
            } else if req.target.starts_with("/res/v1/images/search") {
                let host = req.headers.get("host").cloned().unwrap_or_default();
                MockRouteResponse::json(
                    200,
                    json!({
                        "type": "images",
                        "query": { "original": "sunflower", "show_strict_warning": false },
                        "results": [{
                            "title": "Yellow sunflower field",
                            "url": "https://example.org/sunflower",
                            "source": "example.org",
                            "properties": { "url": format!("http://{host}/img/ok.jpg"), "width": 1400, "height": 900 },
                            "thumbnail": { "src": format!("http://{host}/img/thumb.jpg"), "width": 400, "height": 260 }
                        }]
                    }),
                )
            } else if req.target == "/img/ok.jpg" {
                MockRouteResponse::jpeg(img_bytes.clone())
            } else {
                MockRouteResponse::json(404, json!({}))
            }
        })
        .await;

        let provider =
            HttpVisualProvider::brave_images(format!("{base}/res/v1/images/search"), "brave-test-key")
                .unwrap();

        // 1. Clean Brave result sends safesearch=strict + X-Subscription-Token and normalizes to 1280x800,
        // and resists query-parameter injection (`&safesearch=off`).
        let asset = provider
            .fetch_visual("sunflower&safesearch=off", None)
            .await
            .unwrap();
        assert!(!asset.generated);
        assert_eq!(validate_visual_bytes(&asset.bytes).unwrap(), (1280, 800));
        assert!(asset.provenance.starts_with("brave-web:"));
        assert!(
            !crate::policy::is_trusted_non_personal_visual_provenance(Some(&asset.provenance)),
            "general-web Brave provenance must never satisfy Sound Pack remix provenance lock"
        );

        // 2. Brave show_strict_warning=true fails closed immediately with policy_blocked.
        let err = provider.fetch_visual("strict_warn", None).await.unwrap_err();
        assert_eq!(err, SoundCreateFailure::PolicyBlocked.code());

        // 3. Redirect on authenticated Brave search API is refused (Policy::none -> zero key leak).
        assert!(provider.fetch_visual("redirect_trap", None).await.is_err());
        assert!(
            trap_reqs.lock().unwrap().is_empty(),
            "X-Subscription-Token must never follow redirects to another host"
        );

        let reqs = captured.lock().unwrap();
        assert!(
            reqs[0].target.contains("safesearch=strict"),
            "Brave Images MUST hardcode safesearch=strict: {}",
            reqs[0].target
        );
        assert!(
            !reqs[0].target.contains("&safesearch=off"),
            "query parameter injection MUST NOT override safesearch=strict: {}",
            reqs[0].target
        );
        assert_eq!(
            reqs[0].headers.get("x-subscription-token").map(String::as_str),
            Some("brave-test-key")
        );
        assert!(
            !reqs[1].headers.contains_key("x-subscription-token"),
            "image download must never carry Brave API key"
        );
    }

    #[tokio::test]
    async fn wikimedia_rejects_nsfw_medical_gore_categories_and_preserves_dead_sea() {
        let jpg = landscape_jpeg(1280, 800, [30, 145, 190]);
        let img_bytes = jpg.clone();
        let (base, captured) = spawn_mock_http_router(move |req| {
            if req.target.starts_with("/w/api.php") {
                let host = req.headers.get("host").cloned().unwrap_or_default();
                MockRouteResponse::json(
                    200,
                    json!({
                        "query": {
                            "pages": {
                                "1": {
                                    "title": "File:Classical_gallery_study.jpg",
                                    "categories": [{ "title": "Category:Female nudity" }],
                                    "imageinfo": [{
                                        "mime": "image/jpeg", "width": 1600, "height": 1000,
                                        "url": format!("http://{host}/img/nude.jpg")
                                    }]
                                },
                                "2": {
                                    "title": "File:Hospital_case_42.jpg",
                                    "categories": [{ "title": "Category:Medical photographs" }, { "title": "Category:Surgical procedures" }],
                                    "imageinfo": [{
                                        "mime": "image/jpeg", "width": 1600, "height": 1000,
                                        "url": format!("http://{host}/img/medical.jpg")
                                    }]
                                },
                                "3": {
                                    "title": "File:Field_note.jpg",
                                    "imageinfo": [{
                                        "mime": "image/jpeg", "width": 1600, "height": 1000,
                                        "url": format!("http://{host}/img/ext_gore.jpg"),
                                        "extmetadata": {
                                            "ImageDescription": { "value": "<p>Graphic <b>autopsy</b> specimen</p>" }
                                        }
                                    }]
                                },
                                "4": {
                                    "title": "File:Dead_Sea_shore_Israel.jpg",
                                    "categories": [
                                        { "title": "Category:Dead Sea" },
                                        { "title": "Category:Landscapes of Israel" }
                                    ],
                                    "imageinfo": [{
                                        "mime": "image/jpeg", "width": 1600, "height": 1000,
                                        "url": format!("http://{host}/img/dead_sea.jpg"),
                                        "extmetadata": {
                                            "ImageDescription": { "value": "<p>Turquoise salt formations along the Dead Sea.</p>" }
                                        }
                                    }]
                                }
                            }
                        }
                    }),
                )
            } else if req.target == "/img/dead_sea.jpg" {
                MockRouteResponse::jpeg(img_bytes.clone())
            } else {
                MockRouteResponse::json(404, json!({ "error": "blocked wikimedia image was fetched" }))
            }
        })
        .await;

        let provider = HttpVisualProvider::wikimedia_search(format!("{base}/w/api.php")).unwrap();
        let asset = provider.fetch_visual("Dead Sea", None).await.unwrap();
        assert_eq!(validate_visual_bytes(&asset.bytes).unwrap(), (1280, 800));
        assert!(asset.provenance.contains("/img/dead_sea.jpg"));

        let reqs = captured.lock().unwrap();
        assert!(reqs[0].target.contains("categories"));
        assert!(reqs[0].target.contains("extmetadata"));
        assert_eq!(reqs.len(), 2, "only the clean Dead Sea photo should be downloaded");

        // Verify benign household subjects never false-trigger while unsafe metadata always fails.
        for safe in [
            "Eiffel Tower",
            "Adult humpback whale breaching",
            "Jerusalem Old City sunrise",
            "Red fire truck",
            "Yellow sunflower",
            "Peacock feathers",
            "Cockatoo on branch",
            "Bloodhound puppy",
            "Sussex countryside",
            "Dead Sea shore",
        ] {
            assert!(is_visual_metadata_family_safe(safe), "benign subject rejected: {safe}");
        }
        for unsafe_meta in [
            "Category:Female nudity",
            "Category:Human anatomy",
            "Category:Autopsy photographs",
            "File:Roadkill_fox_carcass.jpg",
            "Category:Erotica in art",
            "Gallery 18+ explicit content",
            "Category:Blood and injuries",
        ] {
            assert!(
                !is_visual_metadata_family_safe(unsafe_meta),
                "unsafe metadata slipped through: {unsafe_meta}"
            );
        }
    }

    #[test]
    fn inaturalist_rejects_flagged_or_unsafe_taxa() {
        let flagged = json!({
            "name": "Vulpes vulpes",
            "preferred_common_name": "Red Fox",
            "default_photo": {
                "original_url": "https://static.inaturalist.org/photos/1/original.jpg",
                "flags": [{ "flag": "inappropriate" }]
            }
        });
        assert!(!is_inaturalist_item_safe(&flagged));

        let carcass = json!({
            "name": "Vulpes vulpes",
            "preferred_common_name": "Red Fox",
            "default_photo": {
                "original_url": "https://static.inaturalist.org/photos/2/original.jpg",
                "attribution": "Roadkill carcass specimen"
            }
        });
        assert!(!is_inaturalist_item_safe(&carcass));

        let clean = json!({
            "name": "Megaptera novaeangliae",
            "preferred_common_name": "Humpback Whale",
            "wikipedia_summary": "Adult humpback whale breaching in the Pacific Ocean.",
            "default_photo": {
                "original_url": "https://static.inaturalist.org/photos/3/original.jpg",
                "flags": []
            }
        });
        assert!(is_inaturalist_item_safe(&clean));
    }

    #[tokio::test]
    async fn ssrf_private_ip_redirect_bad_content_type_and_oversize_body_rejected() {
        let jpg = landscape_jpeg(1280, 800, [50, 90, 140]);
        let fallback = build_no_redirect_http_client(Duration::from_secs(3)).unwrap();

        // 1. Production SSRF policy (allow_local_http = false) blocks cleartext HTTP, loopback,
        // private LAN, IMDS, CGNAT, .local, .internal, IPv4-mapped IPv6, file://, and userinfo.
        let rfc1918_a = std::net::Ipv4Addr::new(192, 168, 1, 10);
        let rfc1918_b = std::net::Ipv4Addr::new(10, 0, 0, 5);
        let rfc1918_c = std::net::Ipv4Addr::new(172, 16, 0, 5);
        let imds_ip = std::net::Ipv4Addr::new(169, 254, 169, 254);
        let cgnat_ip = std::net::Ipv4Addr::new(100, 64, 0, 1);
        let mdns_host = ["nas", "local"].join(".");
        let bad_urls = [
            "http://example.com/photo.jpg".to_string(),
            "https://127.0.0.1/photo.jpg".to_string(),
            "https://[::1]/photo.jpg".to_string(),
            "https://[::ffff:127.0.0.1]/photo.jpg".to_string(),
            "https://localhost/photo.jpg".to_string(),
            format!("https://{rfc1918_a}/photo.jpg"),
            format!("https://{rfc1918_b}/photo.jpg"),
            format!("https://{rfc1918_c}/photo.jpg"),
            format!("https://{imds_ip}/latest/meta-data/"),
            format!("https://{cgnat_ip}/photo.jpg"),
            format!("https://{mdns_host}/photo.jpg"),
            "https://metadata.google.internal/computeMetadata/v1/".to_string(),
            "file:///etc/passwd".to_string(),
            "https://user:pass@example.com/photo.jpg".to_string(),
        ];
        for bad_url in &bad_urls {
            let err = download_validated_image_bytes(
                bad_url,
                MAX_VISUAL_BODY_BYTES,
                Duration::from_secs(2),
                None,
                false,
                &fallback,
            )
            .await
            .unwrap_err();
            assert_eq!(
                err,
                WebPhotoDownloadError::SsrfBlocked,
                "expected SsrfBlocked for {bad_url}"
            );
        }

        // 2. Loopback mock server testing redirect-to-IMDS, redirect loop, bad Content-Type,
        // spoofed JPEG magic bytes, and body size cap enforcement.
        let imds_redir = format!("http://{imds_ip}/latest/meta-data/");
        let lan_redir = format!("http://{rfc1918_a}/secret.jpg");
        let (base, _) = spawn_mock_http_router(move |req| match req.target.as_str() {
            "/redir-imds" => MockRouteResponse::redirect(&imds_redir),
            "/redir-lan" => MockRouteResponse::redirect(&lan_redir),
            "/redir-loop" => MockRouteResponse::redirect("/redir-loop"),
            "/html" => MockRouteResponse {
                status: 200,
                content_type: Some("text/html; charset=utf-8".into()),
                headers: Vec::new(),
                body: b"<html>not an image</html>".to_vec(),
            },
            "/svg" => MockRouteResponse {
                status: 200,
                content_type: Some("image/svg+xml".into()),
                headers: Vec::new(),
                body: b"<svg><script>alert(1)</script></svg>".to_vec(),
            },
            "/no-ct" => MockRouteResponse {
                status: 200,
                content_type: None,
                headers: Vec::new(),
                body: jpg.clone(),
            },
            "/spoofed-jpeg" => MockRouteResponse {
                status: 200,
                content_type: Some("image/jpeg".into()),
                headers: Vec::new(),
                body: b"<html>not really jpeg</html>".to_vec(),
            },
            "/huge" => MockRouteResponse::jpeg(vec![0xFF; 4096]),
            _ => MockRouteResponse::jpeg(jpg.clone()),
        })
        .await;

        assert_eq!(
            download_validated_image_bytes(&format!("{base}/redir-imds"), MAX_VISUAL_BODY_BYTES, Duration::from_secs(2), None, true, &fallback).await.unwrap_err(),
            WebPhotoDownloadError::SsrfBlocked
        );
        assert_eq!(
            download_validated_image_bytes(&format!("{base}/redir-lan"), MAX_VISUAL_BODY_BYTES, Duration::from_secs(2), None, true, &fallback).await.unwrap_err(),
            WebPhotoDownloadError::SsrfBlocked
        );
        assert_eq!(
            download_validated_image_bytes(&format!("{base}/redir-loop"), MAX_VISUAL_BODY_BYTES, Duration::from_secs(2), None, true, &fallback).await.unwrap_err(),
            WebPhotoDownloadError::SsrfBlocked
        );
        for path in ["/html", "/svg", "/no-ct"] {
            assert_eq!(
                download_validated_image_bytes(&format!("{base}{path}"), MAX_VISUAL_BODY_BYTES, Duration::from_secs(2), None, true, &fallback).await.unwrap_err(),
                WebPhotoDownloadError::BadContentType,
                "expected BadContentType for {path}"
            );
        }
        assert_eq!(
            download_validated_image_bytes(&format!("{base}/spoofed-jpeg"), MAX_VISUAL_BODY_BYTES, Duration::from_secs(2), None, true, &fallback).await.unwrap_err(),
            WebPhotoDownloadError::DecodeFailed
        );
        assert_eq!(
            download_validated_image_bytes(&format!("{base}/huge"), 1024, Duration::from_secs(2), None, true, &fallback).await.unwrap_err(),
            WebPhotoDownloadError::BodyTooLarge
        );
        assert!(
            download_validated_image_bytes(&format!("{base}/valid"), MAX_VISUAL_BODY_BYTES, Duration::from_secs(2), None, true, &fallback).await.is_ok()
        );
    }

    #[tokio::test]
    async fn visual_critic_fail_closed_and_tier_policy_boundaries() {
        let jpg = landscape_jpeg(1280, 800, [42, 125, 190]);
        let img = jpg.clone();
        let (base, captured) = spawn_mock_http_router(move |req| {
            let host = req.headers.get("host").cloned().unwrap_or_default();
            if req.target.starts_with("/openverse") {
                MockRouteResponse::json(
                    200,
                    json!({
                        "results": [{
                            "title": "Sunlit whale", "license": "cc0", "filetype": "jpg",
                            "mature": false, "width": 1280, "height": 800,
                            "url": format!("http://{host}/img/ov.jpg")
                        }]
                    }),
                )
            } else if req.target.starts_with("/wikimedia") {
                MockRouteResponse::json(
                    200,
                    json!({
                        "query": {
                            "pages": {
                                "1": {
                                    "title": "File:Humpback_whale.jpg",
                                    "imageinfo": [{
                                        "mime": "image/jpeg", "width": 1280, "height": 800,
                                        "url": format!("http://{host}/img/wm.jpg")
                                    }]
                                }
                            }
                        }
                    }),
                )
            } else if req.target.starts_with("/brave") {
                MockRouteResponse::json(
                    200,
                    json!({
                        "type": "images",
                        "query": { "original": "whale", "show_strict_warning": false },
                        "results": [{
                            "title": "Whale", "url": "https://example.org", "source": "example.org",
                            "properties": { "url": format!("http://{host}/img/br.jpg"), "width": 1280, "height": 800 },
                            "thumbnail": { "src": format!("http://{host}/img/br.jpg"), "width": 400, "height": 250 }
                        }]
                    }),
                )
            } else {
                MockRouteResponse::jpeg(img.clone())
            }
        })
        .await;

        let ov = Arc::new(HttpVisualProvider::openverse_images(format!("{base}/openverse")).unwrap());
        let wm = Arc::new(HttpVisualProvider::wikimedia_search(format!("{base}/wikimedia")).unwrap());
        let br = Arc::new(HttpVisualProvider::brave_images(format!("{base}/brave"), "bk").unwrap());

        // 1. Critic family_safe=false on the first source fails closed IMMEDIATELY (never tries the rest or AI).
        let unsafe_critic = StubCritic::new("gemini", "unsafe");
        let ai_gen = StubAiGenerator::new(crate::policy::GeneratedVisualSource::Gemini);
        let chain_unsafe = ChainedVisualProvider::new(vec![
            ("openverse-images".into(), ov.clone()),
            ("wikimedia".into(), wm.clone()),
            ("brave-images".into(), br.clone()),
            ("gemini-image".into(), ai_gen.clone()),
        ])
        .with_critic(Some(unsafe_critic.clone()));
        let tmp = tempfile::tempdir().unwrap();
        let (pipeline, _, _) = test_pipeline(tmp.path(), Arc::new(chain_unsafe));
        let err = pipeline
            .search_web_photo_or_generate("humpback whale", &[], &|| false)
            .await
            .unwrap_err();
        assert_eq!(err, SoundCreateFailure::PolicyBlocked);
        assert_eq!(unsafe_critic.count(), 1);
        assert_eq!(ai_gen.count(), 0, "PolicyBlocked must never escalate to paid AI generation");

        // 2. Critic error/timeout fails closed (never bypasses a configured critic AND never
        // escalates to paid AI image generation!).
        let err_critic = StubCritic::new("gemini", "error");
        let ai_after_critic_err = StubAiGenerator::new(crate::policy::GeneratedVisualSource::Gemini);
        let chain_err = Arc::new(
            ChainedVisualProvider::new(vec![
                ("openverse-images".into(), ov.clone()),
                ("brave-images".into(), br.clone()),
                ("gemini-image".into(), ai_after_critic_err.clone()),
            ])
            .with_critic(Some(err_critic.clone())),
        );
        assert_eq!(
            chain_err
                .fetch_web_photo("humpback whale", &[], &|| false)
                .await
                .unwrap_err(),
            WebPhotoFailure::CriticFailed(SoundCreateFailure::TimedOut)
        );
        let tmp_err = tempfile::tempdir().unwrap();
        let (pipeline_err, _, _) = test_pipeline(tmp_err.path(), chain_err);
        assert_eq!(
            pipeline_err
                .search_web_photo_or_generate("humpback whale", &[], &|| false)
                .await
                .unwrap_err(),
            SoundCreateFailure::TimedOut
        );
        assert_eq!(err_critic.count(), 2);
        assert_eq!(
            ai_after_critic_err.count(),
            0,
            "critic outage must fail closed and NEVER escalate to paid AI generation"
        );

        // 3. Critic subject_match=false on Wikimedia advances to Openverse and approves!
        let mismatch_critic = StubCritic::new("gemini", "mismatch_then_approve");
        let chain_mismatch = ChainedVisualProvider::new(vec![
            ("openverse-images".into(), ov.clone()),
            ("wikimedia".into(), wm.clone()),
        ])
        .with_critic(Some(mismatch_critic.clone()));
        let approved = chain_mismatch
            .fetch_web_photo("humpback whale", &[], &|| false)
            .await
            .unwrap();
        assert_eq!(approved.tier, WebPhotoTier::Tier1Curated);
        assert!(approved.critic_reviewed);
        assert!(approved.asset.provenance.starts_with("openverse:"));
        assert_eq!(mismatch_critic.count(), 2);

        // 4. Zero critic configured ($0 zero-key mode): Tier 2 Brave is HARD-BLOCKED (zero HTTP calls),
        // while curated Tier 1 Openverse still succeeds cleanly with critic_reviewed = false.
        captured.lock().unwrap().clear();
        let brave_only_no_critic = ChainedVisualProvider::new(vec![("brave-images".into(), br.clone())]);
        assert_eq!(
            brave_only_no_critic
                .fetch_web_photo("humpback whale", &[], &|| false)
                .await
                .unwrap_err(),
            WebPhotoFailure::SearchMiss(SoundCreateFailure::VisualUnconfigured)
        );
        assert!(
            captured.lock().unwrap().is_empty(),
            "Brave Tier 2 MUST NOT even send an HTTP request without an active VisualCritic"
        );

        let tier1_no_critic = ChainedVisualProvider::new(vec![
            ("openverse-images".into(), ov.clone()),
            ("brave-images".into(), br.clone()),
        ]);
        let tier1 = tier1_no_critic
            .fetch_web_photo("humpback whale", &[], &|| false)
            .await
            .unwrap();
        assert_eq!(tier1.tier, WebPhotoTier::Tier1Curated);
        assert!(!tier1.critic_reviewed);

        // 5. Pinning ImageProviderChoice::OpenAi without an OpenAI critic fails closed
        // instead of silently downgrading Tier 1 to unreviewed display.
        let pinned_without_critic = ChainedVisualProvider::new(vec![
            ("openverse-images".into(), ov.clone()),
        ])
        .with_image_providers(Arc::new(|| ImageProviderChoice::OpenAi), None)
        .with_critic(Some(StubCritic::new("gemini", "approve")));
        assert_eq!(
            pinned_without_critic
                .fetch_web_photo("humpback whale", &[], &|| false)
                .await
                .unwrap_err(),
            WebPhotoFailure::CriticFailed(SoundCreateFailure::VisualUnconfigured)
        );
    }

    #[tokio::test]
    async fn web_photo_full_failover_chain_openverse_wikimedia_inaturalist_pexels_brave_ai_fallback() {
        let jpg = landscape_jpeg(1280, 800, [55, 130, 85]);
        let active_stage = Arc::new(AtomicUsize::new(0));
        let stage_bg = Arc::clone(&active_stage);
        let img = jpg.clone();
        let (base, captured) = spawn_mock_http_router(move |req| {
            let stage = stage_bg.load(Ordering::SeqCst);
            let host = req.headers.get("host").cloned().unwrap_or_default();
            if req.target.starts_with("/wikipedia") {
                if stage == 6 {
                    MockRouteResponse::json(
                        200,
                        json!({ "query": { "pages": [{ "ns": 0, "title": "Fire engine", "pageimage": "Fire_engine.jpg", "thumbnail": { "source": format!("http://{host}/img/wp.jpg") } }] } }),
                    )
                } else {
                    MockRouteResponse::json(200, json!({ "error": { "code": "cirrussearch-too-busy-error" } }))
                }
            } else if req.target.starts_with("/openverse") {
                if stage == 0 {
                    MockRouteResponse::json(
                        200,
                        json!({ "results": [{ "title": "Fire truck", "license": "cc0", "filetype": "jpg", "mature": false, "width": 1280, "height": 800, "url": format!("http://{host}/img/ov.jpg") }] }),
                    )
                } else {
                    MockRouteResponse::json(503, json!({ "error": "down" }))
                }
            } else if req.target.starts_with("/wikimedia") {
                if stage == 1 {
                    MockRouteResponse::json(
                        200,
                        json!({ "query": { "pages": { "1": { "title": "File:Fire_truck.jpg", "imageinfo": [{ "mime": "image/jpeg", "width": 1280, "height": 800, "url": format!("http://{host}/img/wm.jpg") }] } } } }),
                    )
                } else {
                    MockRouteResponse::json(200, json!({ "query": { "pages": {} } }))
                }
            } else if req.target.starts_with("/inat") {
                if stage == 2 {
                    MockRouteResponse::json(
                        200,
                        json!({ "results": [{ "name": "Megaptera", "preferred_common_name": "Whale", "default_photo": { "original_url": format!("http://{host}/img/inat.jpg"), "flags": [] } }] }),
                    )
                } else {
                    MockRouteResponse::json(200, json!({ "results": [] }))
                }
            } else if req.target.starts_with("/pexels") {
                assert_eq!(req.headers.get("authorization").map(String::as_str), Some("px-key"));
                if stage == 3 {
                    MockRouteResponse::json(
                        200,
                        json!({ "photos": [{ "alt": "Red fire engine", "width": 1600, "height": 1000, "src": { "landscape": format!("http://{host}/img/px.jpg") } }] }),
                    )
                } else {
                    MockRouteResponse::json(200, json!({ "photos": [] }))
                }
            } else if req.target.starts_with("/brave") {
                assert!(req.target.contains("safesearch=strict"));
                assert_eq!(req.headers.get("x-subscription-token").map(String::as_str), Some("br-key"));
                if stage == 4 {
                    MockRouteResponse::json(
                        200,
                        json!({ "type": "images", "query": { "original": "fire truck", "show_strict_warning": false }, "results": [{ "title": "Fire truck", "url": "https://example.org", "source": "example.org", "properties": { "url": format!("http://{host}/img/br.jpg"), "width": 1280, "height": 800 }, "thumbnail": { "src": format!("http://{host}/img/br.jpg"), "width": 400, "height": 250 } }] }),
                    )
                } else {
                    MockRouteResponse::json(200, json!({ "type": "images", "query": { "original": "fire truck" }, "results": [] }))
                }
            } else {
                MockRouteResponse::jpeg(img.clone())
            }
        })
        .await;

        let ai_gen = StubAiGenerator::new(crate::policy::GeneratedVisualSource::Gemini);
        let critic = StubCritic::new("gemini", "approve");
        // Deliberately register out-of-order to verify canonical failover ordering:
        // Wikipedia -> Wikimedia -> Pexels -> iNaturalist -> Openverse -> Brave -> AI fallback.
        let chain = Arc::new(
            ChainedVisualProvider::new(vec![
                ("brave-images".into(), Arc::new(HttpVisualProvider::brave_images(format!("{base}/brave"), "br-key").unwrap())),
                ("pexels".into(), Arc::new(HttpVisualProvider::pexels_search(format!("{base}/pexels"), "px-key").unwrap())),
                ("inaturalist".into(), Arc::new(HttpVisualProvider::inaturalist_search(format!("{base}/inat")).unwrap())),
                ("wikimedia".into(), Arc::new(HttpVisualProvider::wikimedia_search(format!("{base}/wikimedia")).unwrap())),
                ("openverse-images".into(), Arc::new(HttpVisualProvider::openverse_images(format!("{base}/openverse")).unwrap())),
                ("wikipedia".into(), Arc::new(HttpVisualProvider::wikipedia_lead_image(format!("{base}/wikipedia/{{lang}}")).unwrap())),
                ("gemini-image".into(), ai_gen.clone()),
            ])
            .with_critic(Some(critic.clone())),
        );

        let tmp = tempfile::tempdir().unwrap();
        let (pipeline, catalog, jobs) = test_pipeline(tmp.path(), chain.clone());

        use crate::canvas::picture::PictureSourceTier;
        let expected = [
            (0usize, PictureSourceTier::Tier1Curated, "/img/ov.jpg", 0usize),
            (1, PictureSourceTier::Tier1Curated, "/img/wm.jpg", 0),
            (2, PictureSourceTier::Tier1Curated, "/img/inat.jpg", 0),
            (3, PictureSourceTier::Tier1Curated, "/img/px.jpg", 0),
            (4, PictureSourceTier::Tier2GeneralWeb, "/img/br.jpg", 0),
            (5, PictureSourceTier::AiGenerated, "", 1),
            (6, PictureSourceTier::Tier1Curated, "/img/wp.jpg", 1),
        ];
        for (stage, expected_tier, expected_img_path, expected_ai_calls) in expected {
            captured.lock().unwrap().clear();
            active_stage.store(stage, Ordering::SeqCst);
            let res = pipeline
                .search_web_photo_or_generate("fire truck", &[], &|| false)
                .await
                .unwrap();
            assert_eq!(res.source_tier, expected_tier, "stage {stage}");
            assert!(res.critic_reviewed, "stage {stage}");
            assert_eq!(validate_visual_bytes(&res.bytes).unwrap(), (1280, 800));
            assert_eq!(ai_gen.count(), expected_ai_calls, "stage {stage}");
            if !expected_img_path.is_empty() {
                let reqs = captured.lock().unwrap();
                assert!(
                    reqs.iter().any(|r| r.target == expected_img_path),
                    "stage {stage} expected {expected_img_path}, got {reqs:?}"
                );
            }
            if stage == 5 {
                let reqs = captured.lock().unwrap();
                let order: Vec<&str> = reqs
                    .iter()
                    .filter_map(|r| r.target.trim_start_matches('/').split(['/', '?']).next())
                    .collect();
                assert_eq!(
                    order,
                    ["wikipedia", "wikipedia", "wikimedia", "pexels", "inat", "openverse", "brave"],
                    "every source missed, so all are tried once in priority order"
                );
            }
            // Transient Canvas display ONLY: zero Sound Packs, staging files, or jobs created.
            assert!(catalog.list_packs().is_empty());
            assert!(jobs.list(None, None).jobs.is_empty());
            assert!(pipeline.pop_ready_event().is_none());
            assert_eq!(std::fs::read_dir(pipeline.staging_dir()).unwrap().count(), 0);
        }

        // Sound Pack `fetch_visual` must NEVER query Wikipedia, Openverse, Pexels, or Brave.
        captured.lock().unwrap().clear();
        active_stage.store(1, Ordering::SeqCst); // Wikimedia ready
        let pack_visual = chain.fetch_visual("fire truck", None).await.unwrap();
        assert!(pack_visual.provenance.starts_with("wikimedia-commons:"));
        let pack_reqs = captured.lock().unwrap();
        assert!(
            pack_reqs.iter().all(|r| !r.target.starts_with("/wikipedia")
                && !r.target.starts_with("/openverse")
                && !r.target.starts_with("/pexels")
                && !r.target.starts_with("/brave")),
            "Sound Pack fetch_visual must never hit transient Canvas-only web search providers: {pack_reqs:?}"
        );
    }

    #[tokio::test]
    async fn xai_pinned_display_still_runs_free_tier1_web_photo_search_with_xai_critic() {
        let jpg = landscape_jpeg(1280, 800, [40, 120, 180]);
        let img = jpg.clone();
        let (base, _) = spawn_mock_http_router(move |req| {
            let host = req.headers.get("host").cloned().unwrap_or_default();
            if req.target.starts_with("/openverse") {
                MockRouteResponse::json(
                    200,
                    json!({ "results": [{ "title": "Jerusalem skyline", "license": "cc0", "filetype": "jpg", "mature": false, "width": 1280, "height": 800, "url": format!("http://{host}/img/jlm.jpg") }] }),
                )
            } else {
                MockRouteResponse::jpeg(img.clone())
            }
        })
        .await;

        let xai_critic = StubCritic::new("xai-images", "approve");
        let chain = ChainedVisualProvider::new(vec![(
            "openverse-images".into(),
            Arc::new(HttpVisualProvider::openverse_images(format!("{base}/openverse")).unwrap()),
        )])
        .with_image_providers(Arc::new(|| ImageProviderChoice::Xai), None)
        .with_alternate_critic(xai_critic.clone());

        let photo = chain.fetch_web_photo("Jerusalem", &[], &|| false).await.unwrap();
        assert_eq!(photo.tier, WebPhotoTier::Tier1Curated);
        assert!(photo.critic_reviewed);
        assert_eq!(xai_critic.count(), 1);
    }

    #[test]
    fn from_state_dir_activates_optional_pexels_and_brave_from_ai_auth_and_reloads_cleanly() {
        use crate::ai_auth_store::{
            StoredAuthCredential, disconnect_provider_credential, save_provider_credential,
        };
        let dir = tempfile::tempdir().unwrap();
        let chain = ChainedVisualProvider::from_state_dir(dir.path()).unwrap();
        let base_names = chain.provider_names();
        assert!(base_names.contains(&"wikipedia"));
        assert!(base_names.contains(&"openverse-images"));
        assert!(base_names.contains(&"wikimedia"));
        assert!(base_names.contains(&"inaturalist"));
        assert!(!base_names.contains(&"pexels"));
        assert!(!base_names.contains(&"brave-images"));

        for provider in ["pexels", "brave"] {
            save_provider_credential(
                dir.path(),
                provider,
                StoredAuthCredential {
                    credential: format!("test-{provider}-key"),
                    source: "saved".into(),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        }
        chain.reload_visual_config();
        let loaded = chain.provider_names();
        assert!(loaded.contains(&"pexels"));
        assert!(loaded.contains(&"brave-images"));

        disconnect_provider_credential(dir.path(), "brave", None).unwrap();
        chain.reload_visual_config();
        let after = chain.provider_names();
        assert!(after.contains(&"pexels"));
        assert!(!after.contains(&"brave-images"));
    }

    #[tokio::test]
    async fn metadata_obfuscation_outbound_query_policy_and_search_402_isolation() {
        // 1. Metadata bypasses: unclosed `<`, inline HTML tag splitting, percent-encoded URLs,
        // and Unicode zero-width/soft-hyphen splitting must all be rejected.
        for sneaky in [
            "Scale < 10cm autopsy specimen",
            "Clinical au<b>topsy</b> note",
            "Gallery n<i>u</i>de study",
            "https://example.org/Female%20nude.jpg",
            "https://example.org/medical%20autopsy.jpg",
            "https://example.org/path%2Fnude.jpg",
            "Hidden n\u{00AD}ude painting",
            "Hidden au\u{200B}topsy photo",
        ] {
            assert!(
                !is_visual_metadata_family_safe(sneaky),
                "obfuscated unsafe metadata slipped through: {sneaky:?}"
            );
        }

        // Openverse per-field check: unclosed `<` in title cannot hide an unsafe tag or URL.
        let ov_payload = json!({
            "results": [{
                "title": "Scale < 5 meters",
                "url": "https://example.org/clean.jpg",
                "license": "cc0",
                "filetype": "jpg",
                "category": "photograph",
                "mature": false,
                "tags": [{ "name": "nsfw" }],
                "width": 1600,
                "height": 900
            }]
        });
        assert!(pick_openverse_image_urls(&ov_payload, 5).is_empty());

        // 2. Outbound queries matching visual safety denylist fail closed with PolicyBlocked
        // BEFORE sending any HTTP request and NEVER escalate to paid AI generation.
        let (base, captured) = spawn_mock_http_router(|req| {
            if req.target.starts_with("/pexels") {
                MockRouteResponse::json(402, json!({ "error": "credits depleted" }))
            } else {
                MockRouteResponse::json(200, json!({ "results": [] }))
            }
        })
        .await;

        let ai_gen = StubAiGenerator::new(crate::policy::GeneratedVisualSource::Gemini);
        let critic = StubCritic::new("gemini", "approve");
        let chain = Arc::new(
            ChainedVisualProvider::new(vec![
                ("openverse-images".into(), Arc::new(HttpVisualProvider::openverse_images(format!("{base}/openverse")).unwrap())),
                ("pexels".into(), Arc::new(HttpVisualProvider::pexels_search(format!("{base}/pexels"), "px-key").unwrap())),
                ("gemini-image".into(), ai_gen.clone()),
            ])
            .with_critic(Some(critic.clone())),
        );
        let tmp = tempfile::tempdir().unwrap();
        let (pipeline, _, _) = test_pipeline(tmp.path(), chain.clone());

        for unsafe_query in ["autopsy", "lingerie", "swastika", "dead body", "18+ gallery"] {
            captured.lock().unwrap().clear();
            let err = pipeline
                .search_web_photo_or_generate(unsafe_query, &[], &|| false)
                .await
                .unwrap_err();
            assert_eq!(err, SoundCreateFailure::PolicyBlocked, "query: {unsafe_query}");
            assert!(
                captured.lock().unwrap().is_empty(),
                "blocked outbound query `{unsafe_query}` must send zero HTTP requests"
            );
            assert_eq!(ai_gen.count(), 0);
        }

        // 3. Pexels HTTP 402 pauses Pexels ONLY, NEVER poisons `planning_paused()` for Sound Packs,
        // and gracefully falls back to healthy configured AI image generation!
        let fallback = pipeline
            .search_web_photo_or_generate("purple dragon", &[], &|| false)
            .await
            .unwrap();
        assert_eq!(
            fallback.source_tier,
            crate::canvas::picture::PictureSourceTier::AiGenerated
        );
        {
            let reqs = captured.lock().unwrap();
            let pexels_req = reqs
                .iter()
                .find(|r| r.target.starts_with("/pexels"))
                .expect("expected Pexels request");
            assert!(
                !pexels_req.target.contains("orientation=landscape"),
                "Pexels query must not exclude portrait photos upstream: {}",
                pexels_req.target
            );
        }
        assert_eq!(ai_gen.count(), 1);
        assert!(
            !chain.planning_paused(),
            "transient Pexels/Brave cooldown must NEVER poison Sound Pack planning_paused()"
        );
    }

    #[test]
    fn web_photo_subject_keeps_names_and_drops_photo_words_and_scene() {
        for (brief, subject) in [
            ("a realistic photo of a giraffe in the savanna", "giraffe"),
            ("Photo of a giraffe.", "giraffe"),
            ("high quality picture of the Eiffel Tower at night", "Eiffel Tower"),
            ("a close-up of a bee on a flower", "bee"),
            ("red double decker bus in London", "red double decker bus"),
            ("crab on a beach", "crab"),
            ("תמונה של ג'ירפה", "ג'ירפה"),
            ("תמונה אמיתית של מגדל אייפל", "מגדל אייפל"),
            ("תמונת פיל", "פיל"),
            ("реалистичная фотография жирафа", "жирафа"),
            ("картинка с жирафом", "жирафом"),
            // Names and compounds stay whole.
            ("Statue of Liberty", "Statue of Liberty"),
            ("bird of paradise", "bird of paradise"),
            ("Lady and the Tramp", "Lady and the Tramp"),
            ("Gulf of Mexico", "Gulf of Mexico"),
            ("Cat in the Hat", "Cat in the Hat"),
            ("Real Madrid", "Real Madrid"),
            ("real madrid", "real madrid"),
            ("pretty woman", "pretty woman"),
            ("a real photo of a lion", "lion"),
            ("a beautiful picture of the Eiffel Tower", "Eiffel Tower"),
            ("photo booth", "photo booth"),
            // Nothing sensible left.
            ("a photo of", "a photo of"),
            ("a realistic photo of a", "a realistic photo of a"),
            ("beautiful", "beautiful"),
        ] {
            assert_eq!(web_photo_subject(brief), subject, "brief: {brief}");
        }
    }

    #[test]
    fn wikipedia_picks_only_safe_raster_lead_images_on_the_upload_host() {
        let page = |index: u64, title: &str, file: &str, source: &str| {
            json!({
                "ns": 0, "index": index, "title": title, "pageimage": file,
                "thumbnail": { "source": source, "width": 1600, "height": 1067 }
            })
        };
        let pick = |pages: Vec<Value>, subject: &str| {
            pick_wikipedia_image_urls(&json!({ "query": { "pages": pages } }), subject, false)
        };
        let upload = "https://upload.wikimedia.org/wikipedia/commons/9/9e/Giraffe.jpg";

        // Search results arrive unordered. Scaled images come back on the `thumb.` host.
        assert_eq!(
            pick(
                vec![
                    page(2, "Okapi", "Okapi.jpg", "https://upload.wikimedia.org/okapi.jpg"),
                    page(1, "Giraffe", "Giraffe.jpg", "https://thumb.wikimedia.org/wikipedia/commons/thumb/a/a6/G.jpg/1920px-G.jpg?utm_source=x"),
                ],
                "giraffe",
            ),
            [
                "https://upload.wikimedia.org/wikipedia/commons/thumb/a/a6/G.jpg/1920px-G.jpg",
                "https://upload.wikimedia.org/okapi.jpg",
            ]
        );

        for (title, file, source) in [
            ("Giraffe", "Giraffe.jpg", "https://upload.wikimedia.org.example.org/Giraffe.jpg"),
            ("Giraffe", "Giraffe.jpg", "http://upload.wikimedia.org/Giraffe.jpg"),
            ("Giraffe", "Giraffe.jpg", "http://127.0.0.1/Giraffe.jpg"),
            ("Giraffe", "Giraffe.svg", "https://upload.wikimedia.org/1920px-Giraffe.svg.png"),
            ("Giraffe", "Giraffe_range_map.png", upload),
            ("Giraffe (statue)", "Giraffe.jpg", upload),
            ("Giraffe", "Giraffe_autopsy.jpg", upload),
        ] {
            assert!(
                pick(vec![page(1, title, file, source)], "giraffe").is_empty(),
                "{title} / {file} / {source}"
            );
        }

        // Asking for the object itself lifts the clutter filter, never the injury one.
        let liberty = || page(1, "Statue of Liberty", "Statue_of_Liberty_7.jpg", upload);
        assert_eq!(pick(vec![liberty()], "Statue of Liberty"), [upload]);
        assert!(pick(vec![liberty()], "liberty").is_empty());
        assert!(
            pick(vec![page(1, "Injured giraffe", "Giraffe.jpg", upload)], "injured giraffe")
                .is_empty()
        );

        let mut disambiguation = page(1, "Mercury", "Mercury.jpg", upload);
        disambiguation["pageprops"] = json!({ "disambiguation": "" });
        assert!(pick(vec![disambiguation], "mercury").is_empty());
        let mut user_page = page(1, "User:Giraffe", "Giraffe.jpg", upload);
        user_page["ns"] = json!(2);
        assert!(pick(vec![user_page], "giraffe").is_empty());
        assert!(pick(vec![json!({ "ns": 0, "title": "Giraffe", "missing": true })], "giraffe").is_empty());
        let busy = json!({ "error": { "code": "cirrussearch-too-busy-error" } });
        assert!(pick_wikipedia_image_urls(&busy, "giraffe", false).is_empty());
    }

    struct BriefRecorder(Mutex<Vec<String>>);

    #[async_trait]
    impl VisualCritic for BriefRecorder {
        fn service(&self) -> &'static str {
            "gemini"
        }

        async fn inspect(
            &self,
            subject: &str,
            _: Option<&str>,
            _: &[u8],
        ) -> Result<VisualCriticVerdict, String> {
            self.0.lock().unwrap().push(subject.to_owned());
            Ok(VisualCriticVerdict {
                family_safe: true,
                subject_match: true,
                reason: "matches".into(),
            })
        }
    }

    #[tokio::test]
    async fn wikipedia_looks_up_the_subject_by_script_then_searches_and_the_critic_sees_the_brief() {
        let tall = landscape_jpeg(900, 1350, [120, 90, 40]);
        let (base, captured) = spawn_mock_http_router(move |req| {
            let host = req.headers.get("host").cloned().unwrap_or_default();
            if req.target.starts_with("/img/") {
                MockRouteResponse::jpeg(tall.clone())
            } else if req.target.contains("titles=red") {
                MockRouteResponse::json(
                    200,
                    json!({ "query": { "pages": [{ "ns": 0, "title": "Red bus", "missing": true }] } }),
                )
            } else {
                MockRouteResponse::json(
                    200,
                    json!({ "query": { "pages": [{
                        "ns": 0, "title": "Subject", "pageimage": "Subject.jpg",
                        "thumbnail": { "source": format!("http://{host}/img/lead.jpg"), "width": 900, "height": 1350 }
                    }] } }),
                )
            }
        })
        .await;
        let critic = Arc::new(BriefRecorder(Mutex::new(Vec::new())));
        let chain = ChainedVisualProvider::new(vec![(
            "wikipedia".into(),
            Arc::new(
                HttpVisualProvider::wikipedia_lead_image(format!("{base}/{{lang}}/w/api.php"))
                    .unwrap(),
            ),
        )])
        .with_critic(Some(critic.clone()));

        for (brief, api, lookups) in [
            ("a realistic photo of a giraffe in the savanna", "/en/w/api.php", 1),
            ("ג'ירפה", "/he/w/api.php", 1),
            ("Жираф", "/ru/w/api.php", 1),
            ("red bus", "/en/w/api.php", 2),
        ] {
            captured.lock().unwrap().clear();
            let photo = chain.fetch_web_photo(brief, &[], &|| false).await.unwrap();
            assert_eq!(photo.tier, WebPhotoTier::Tier1Curated);
            assert!(photo.critic_reviewed);
            // The portrait lead image is accepted and fills the display.
            assert_eq!(validate_visual_bytes(&photo.asset.bytes).unwrap(), (1280, 800));
            let reqs = captured.lock().unwrap();
            assert_eq!(reqs.len(), lookups + 1, "{brief}: {reqs:?}");
            assert!(reqs[..lookups].iter().all(|r| r.target.starts_with(api)), "{reqs:?}");
            assert_eq!(reqs[lookups].target, "/img/lead.jpg");
            assert_eq!(reqs[lookups - 1].target.contains("generator=search"), lookups == 2);
            if brief.contains("giraffe") {
                assert!(reqs[0].target.ends_with("&titles=giraffe"), "{}", reqs[0].target);
            }
        }
        assert_eq!(
            critic.0.lock().unwrap()[0],
            "a realistic photo of a giraffe in the savanna"
        );
    }

    #[tokio::test]
    async fn openverse_429_pauses_it_and_a_server_error_does_not() {
        for (status, expected_requests) in [(429, 1), (503, 2)] {
            let (base, captured) =
                spawn_mock_http_router(move |_| MockRouteResponse::json(status, json!({}))).await;
            let chain = ChainedVisualProvider::new(vec![(
                "openverse-images".into(),
                Arc::new(HttpVisualProvider::openverse_images(format!("{base}/openverse")).unwrap()),
            )]);
            for _ in 0..2 {
                assert!(matches!(
                    chain.fetch_web_photo("giraffe", &[], &|| false).await,
                    Err(WebPhotoFailure::SearchMiss(_))
                ));
            }
            assert_eq!(captured.lock().unwrap().len(), expected_requests, "HTTP {status}");
            assert!(!chain.planning_paused(), "sound creation must not pause with it");
        }
    }

    #[test]
    fn tall_web_photo_is_shown_whole_on_a_dark_backdrop_and_other_paths_are_unchanged() {
        // Red top half, blue bottom half. A crop would lose one of the ends.
        let source = image::RgbImage::from_fn(900, 1350, |_, y| {
            image::Rgb(if y < 675 { [210, 40, 40] } else { [40, 40, 210] })
        });
        let tall = encode_display_jpeg(&source).unwrap();
        let out = normalize_web_photo_16_10(&tall).unwrap();
        assert_eq!(validate_visual_bytes(&out).unwrap(), (1280, 800));
        assert!(!out.windows(4).any(|w| w == b"Exif"));
        let shown = image::load_from_memory(&out).unwrap().to_rgb8();
        let (top, bottom) = (shown.get_pixel(640, 8).0, shown.get_pixel(640, 791).0);
        assert!(top[0] > 180 && top[2] < 80, "top of the photo: {top:?}");
        assert!(bottom[2] > 180 && bottom[0] < 80, "bottom of the photo: {bottom:?}");
        let side = shown.get_pixel(40, 100).0;
        assert!(side[0] > 40 && side[0] < 130, "darkened backdrop: {side:?}");

        // Generated images still refuse portrait, and landscape photos keep the shared path.
        assert!(normalize_generated_landscape_16_10(&tall).is_err());
        let wide = landscape_jpeg(1600, 900, [32, 118, 204]);
        assert_eq!(
            normalize_web_photo_16_10(&wide).unwrap(),
            normalize_generated_landscape_16_10(&wide).unwrap()
        );
        assert!(normalize_web_photo_16_10(&landscape_jpeg(200, 400, [9, 90, 9])).is_err());

        // Fallback catalog selectors accept 1200×1800 portraits (after landscape candidates).
        assert_eq!(
            pick_openverse_image_urls(
                &json!({ "results": [{ "title": "Giraffe", "license": "cc0", "filetype": "jpg", "mature": false, "width": 1200, "height": 1800, "url": "https://example.org/ov-tall.jpg" }] }),
                5
            ),
            vec!["https://example.org/ov-tall.jpg"]
        );
        assert_eq!(
            pick_pexels_photo_urls(
                &json!({ "photos": [{ "alt": "Giraffe", "url": "https://example.org/p", "photographer": "A", "width": 1200, "height": 1800, "src": { "large2x": "https://example.org/px-tall.jpg" } }] }),
                5
            ),
            vec!["https://example.org/px-tall.jpg"]
        );
        assert_eq!(
            pick_brave_image_urls(
                &json!({ "results": [{ "title": "Giraffe", "url": "https://example.org/b", "source": "example.org", "properties": { "url": "https://example.org/br-tall.jpg", "width": 1200, "height": 1800 } }] }),
                5
            )
            .unwrap(),
            vec!["https://example.org/br-tall.jpg"]
        );
    }
}
