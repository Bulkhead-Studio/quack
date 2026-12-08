// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! YouTube playback enrichment: WebVTT caption cleaning/parsing, uploader & zero-LLM TF-IDF
//! auto-chapters, multilingual moment search, Innertube `/player` + `/next` metadata extractors,
//! and privacy-preserving SponsorBlock / DeArrow HTTP helpers.
//!
//! Security & privacy invariants:
//! - Every outbound HTTP fetch enforces centralized [`SsrfPolicy`] (`HttpsOnly` in production,
//!   loopback allowed only for deterministic tests via explicit base URL override),
//!   `redirect::Policy::none()`, bounded response reads, and fail-open timeouts (`2 s` on
//!   SponsorBlock / DeArrow).
//! - WebVTT caption URLs are restricted to `*.youtube.com` / `*.googlevideo.com` (unless
//!   loopback override is active) and `tlang` is strictly validated against `^[a-z]{2,3}$`.
//! - All untrusted chapter titles, caption cues, and DeArrow titles are scrubbed through
//!   [`redact_live_context_text`] before storage or `# Live Device State` injection.
//! - Tracing telemetry emits counts and booleans only (zero raw video IDs, titles, URLs,
//!   queries, or caption text).

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::policy::{redact_live_context_text, sanitize_text};
use crate::security::{
    HttpSchemePolicy, SsrfPolicy, is_loopback_host, sha256_hex, validate_parsed_ssrf_url,
    validate_ssrf_url,
};
use crate::youtube::{
    extract_innertube_text, is_valid_youtube_video_id, read_bounded_bytes,
    validate_parsed_ssrf_url_with_dns,
};

pub const DEFAULT_SPONSORBLOCK_BASE_URL: &str = "https://sponsor.ajay.app";
pub const SPONSORBLOCK_TIMEOUT: Duration = Duration::from_secs(2);
pub const MAX_VTT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_SPONSORBLOCK_JSON_BYTES: usize = 128 * 1024;
pub const AUTO_CHAPTER_MIN_DURATION_SECS: u64 = 360;
pub const MAX_CHAPTER_TITLE_CHARS: usize = 48;
pub const MAX_DEARROW_TITLE_CHARS: usize = 120;
pub const MAX_CAPTION_CUE_CHARS: usize = 200;
const MAX_SHORT_DESCRIPTION_CHARS: usize = 8_192;
const MAX_CAPTION_TRACKS: usize = 32;
const MAX_CAPTION_CUES: usize = 12_000;
const MAX_CHAPTERS: usize = 64;
const MAX_SPONSOR_SEGMENTS: usize = 32;
const MAX_NEXT_JSON_DEPTH: usize = 48;

const SPONSORBLOCK_CATEGORIES_JSON: &str =
    r#"["sponsor","selfpromo","intro","music_offtopic","poi_highlight"]"#;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct YouTubeChapter {
    pub start_secs: u64,
    pub title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct YouTubeCaptionTrack {
    pub lang_code: String,
    pub name: String,
    pub base_url: String,
    pub is_auto: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct YouTubeCaptionCue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SponsorSkipSegment {
    pub start_secs: u64,
    pub end_secs: u64,
    pub category: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SponsorBlockResult {
    pub skip_segments: Vec<SponsorSkipSegment>,
    pub highlight_secs: Option<u64>,
}

pub(crate) fn enrichment_ssrf_policy(allow_loopback: bool) -> SsrfPolicy {
    SsrfPolicy {
        scheme: if allow_loopback {
            HttpSchemePolicy::HttpsOrLoopbackHttp
        } else {
            HttpSchemePolicy::HttpsOnly
        },
        allow_loopback,
        allow_private_lan: false,
        allow_cgnat: false,
        allow_query_or_fragment: true,
        block_local_tld: true,
        block_internal_tld: true,
        block_env_placeholders: true,
    }
}

/// Strictly validate a caption / `tlang` code against `^[a-z]{2,3}$`.
pub fn is_valid_caption_lang(lang: &str) -> bool {
    let bytes = lang.as_bytes();
    (2..=3).contains(&bytes.len()) && bytes.iter().all(|b| b.is_ascii_lowercase())
}

/// Normalize spoken language names (EN/HE/RU) or BCP-47 tags (e.g. `en-US`, `iw`) to a
/// validated `^[a-z]{2,3}$` ISO-639 code for voice/tool callers.
pub fn normalize_caption_lang_input(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_lowercase();
    let mapped = match lower.as_str() {
        "english" | "אנגלית" | "английский" | "англ" => "en",
        "hebrew" | "ivrit" | "iw" | "עברית" | "иврит" => "he",
        "russian" | "רוסית" | "русский" | "рус" => "ru",
        "arabic" | "ערבית" | "العربية" | "арабский" => "ar",
        "spanish" | "español" | "espanol" | "ספרדית" | "испанский" => "es",
        "french" | "français" | "francais" | "צרפתית" | "французский" => "fr",
        "german" | "deutsch" | "גרמנית" | "немецкий" => "de",
        "italian" | "italiano" | "איטלקית" | "итальянский" => "it",
        "portuguese" | "português" | "portugues" | "פורטוגזית" => "pt",
        "japanese" | "日本語" | "יפנית" | "японский" => "ja",
        "korean" | "한국어" | "קוריאנית" | "корейский" => "ko",
        "chinese" | "中文" | "סינית" | "китайский" => "zh",
        _ => {
            if let Some(primary) = lower.split(['-', '_']).next() {
                if primary == "iw" {
                    "he"
                } else if is_valid_caption_lang(primary)
                    && lower
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    return Some(primary.to_string());
                } else {
                    return None;
                }
            } else {
                return None;
            }
        }
    };
    is_valid_caption_lang(mapped).then(|| mapped.to_string())
}

/// Host allowlist for outbound WebVTT caption fetches (`*.youtube.com` / `*.googlevideo.com`,
/// plus loopback strictly when `allow_loopback` is enabled for tests).
pub fn is_allowed_vtt_host(url: &reqwest::Url, allow_loopback: bool) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    lower == "youtube.com"
        || lower.ends_with(".youtube.com")
        || lower == "googlevideo.com"
        || lower.ends_with(".googlevideo.com")
        || (allow_loopback && is_loopback_host(&lower))
}

/// Build and validate a WebVTT caption fetch URL with `fmt=vtt` and optional `tlang` (`^[a-z]{2,3}$`).
pub fn build_validated_vtt_url(
    base_url: &str,
    tlang: Option<&str>,
    allow_loopback: bool,
) -> Result<reqwest::Url, String> {
    if let Some(tl) = tlang
        && !is_valid_caption_lang(tl)
    {
        return Err(format!("invalid tlang '{tl}'"));
    }
    let policy = enrichment_ssrf_policy(allow_loopback);
    let mut url = validate_ssrf_url(base_url, policy).map_err(|e| e.to_string())?;
    if !is_allowed_vtt_host(&url, allow_loopback) {
        return Err("caption URL host outside YouTube/googlevideo allowlist".to_string());
    }
    let existing: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .filter(|(k, _)| k != "fmt" && (tlang.is_none() || k != "tlang"))
        .collect();
    {
        let mut qp = url.query_pairs_mut();
        qp.clear();
        for (k, v) in existing {
            qp.append_pair(&k, &v);
        }
        qp.append_pair("fmt", "vtt");
        if let Some(tl) = tlang {
            qp.append_pair("tlang", tl);
        }
    }
    validate_parsed_ssrf_url(&url, policy).map_err(|e| e.to_string())?;
    Ok(url)
}

/// Compute the privacy-preserving 4-hex-character SHA-256 prefix for SponsorBlock / DeArrow.
pub fn sponsorblock_hash_prefix(video_id: &str) -> String {
    let hex = sha256_hex(video_id.as_bytes());
    hex[..4].to_string()
}

fn strip_vtt_inline_tags(input: &str) -> String {
    if !input.contains('<') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(lt_idx) = rest.find('<') {
        out.push_str(&rest[..lt_idx]);
        let after_lt = &rest[lt_idx + 1..];
        let mut stripped = false;
        if let Some(gt_idx) = after_lt.find('>') {
            let inner = &after_lt[..gt_idx];
            let first = inner.as_bytes().first().copied();
            let looks_like_tag = !inner.is_empty()
                && inner.len() <= 80
                && !inner.contains('<')
                && first.is_some_and(|b| b.is_ascii_alphabetic() || b.is_ascii_digit() || b == b'/');
            if looks_like_tag {
                rest = &after_lt[gt_idx + 1..];
                stripped = true;
            }
        }
        if !stripped {
            out.push('<');
            rest = after_lt;
        }
    }
    out.push_str(rest);
    out
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx + 1..];
        let mut decoded = false;
        if let Some(semi_idx) = after_amp.find(';')
            && semi_idx > 0
            && semi_idx <= 10
        {
            let entity = &after_amp[..semi_idx];
            let replacement: Option<char> = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                s if s.starts_with("#x") || s.starts_with("#X") => u32::from_str_radix(&s[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                    .filter(|c| !c.is_control()),
                s if s.starts_with('#') => s[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .filter(|c| !c.is_control()),
                _ => None,
            };
            if let Some(ch) = replacement {
                out.push(ch);
                rest = &after_amp[semi_idx + 1..];
                decoded = true;
            }
        }
        if !decoded {
            out.push('&');
            rest = after_amp;
        }
    }
    out.push_str(rest);
    out
}

fn parse_vtt_timestamp_ms(raw: &str) -> Option<u64> {
    let clean = raw.trim().replace(',', ".");
    let parts: Vec<&str> = clean.split(':').collect();
    let (h, m, sec_part) = match parts.as_slice() {
        [mm, ss] => (0u64, mm.parse::<u64>().ok()?, *ss),
        [hh, mm, ss] => {
            let h = hh.parse::<u64>().ok()?;
            let m = mm.parse::<u64>().ok()?;
            if m >= 60 {
                return None;
            }
            (h, m, *ss)
        }
        _ => return None,
    };
    let (s_str, ms_str) = match sec_part.split_once('.') {
        Some((s, f)) => (s, f),
        None => (sec_part, "0"),
    };
    let s = s_str.parse::<u64>().ok()?;
    if s >= 60 {
        return None;
    }
    if !ms_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms = match ms_str.len() {
        0 => 0,
        1 => ms_str.parse::<u64>().ok()? * 100,
        2 => ms_str.parse::<u64>().ok()? * 10,
        _ => ms_str[..3].parse::<u64>().ok()?,
    };
    let total_secs = h
        .saturating_mul(3600)
        .saturating_add(m.saturating_mul(60))
        .saturating_add(s);
    Some(total_secs.saturating_mul(1000).saturating_add(ms))
}

fn parse_vtt_timing_line(line: &str) -> Option<(u64, u64)> {
    let (left, right) = line.split_once("-->")?;
    let start_tok = left.split_whitespace().last()?;
    let end_tok = right.split_whitespace().next()?;
    let start_ms = parse_vtt_timestamp_ms(start_tok)?;
    let end_ms = parse_vtt_timestamp_ms(end_tok)?;
    (end_ms > start_ms).then_some((start_ms, end_ms))
}

/// Clean and parse YouTube WebVTT captions into monotonic, rolling-duplicate-free cues.
pub fn parse_vtt_captions(raw: &str) -> Vec<YouTubeCaptionCue> {
    let normalized = raw
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let mut i = 0usize;

    // Skip WEBVTT header and Kind:/Language: metadata lines.
    while i < lines.len() && lines[i].trim().is_empty() {
        i += 1;
    }
    if i < lines.len() && lines[i].trim().starts_with("WEBVTT") {
        i += 1;
        while i < lines.len() {
            let trimmed = lines[i].trim();
            if trimmed.is_empty() {
                i += 1;
                break;
            }
            if trimmed.contains("-->") {
                break;
            }
            i += 1;
        }
    }

    let mut raw_cues: Vec<(u64, u64, Vec<String>)> = Vec::new();
    while i < lines.len() && raw_cues.len() < MAX_CAPTION_CUES * 2 {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        // Skip NOTE / STYLE / REGION blocks and stray header metadata lines.
        if trimmed == "NOTE"
            || trimmed.starts_with("NOTE ")
            || trimmed.starts_with("NOTE\t")
            || trimmed == "STYLE"
            || trimmed == "REGION"
        {
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() {
                i += 1;
            }
            continue;
        }
        if trimmed.starts_with("Kind:") || trimmed.starts_with("Language:") {
            i += 1;
            continue;
        }
        if trimmed.contains("-->") {
            let timing = parse_vtt_timing_line(trimmed);
            i += 1;
            let mut cue_lines: Vec<String> = Vec::new();
            while i < lines.len() {
                let payload = lines[i].trim();
                if payload.is_empty() {
                    i += 1;
                    break;
                }
                if payload.contains("-->") {
                    break;
                }
                let stripped = strip_vtt_inline_tags(payload);
                let decoded = decode_html_entities(&stripped);
                let cleaned = redact_live_context_text(&decoded, MAX_CAPTION_CUE_CHARS);
                if !cleaned.is_empty() && cue_lines.last().is_none_or(|prev| prev != &cleaned) {
                    cue_lines.push(cleaned);
                }
                i += 1;
            }
            if let Some((start_ms, end_ms)) = timing
                && !cue_lines.is_empty()
            {
                raw_cues.push((start_ms, end_ms, cue_lines));
            }
            continue;
        }
        // Optional cue identifier line before a timing line.
        i += 1;
    }

    // Ensure chronological order before deduplicating rolling lines.
    raw_cues.sort_by_key(|(start_ms, end_ms, _)| (*start_ms, *end_ms));

    let mut out: Vec<YouTubeCaptionCue> = Vec::with_capacity(raw_cues.len().min(MAX_CAPTION_CUES));
    let mut prev_tail_line: Option<String> = None;

    for (start_ms, end_ms, mut cue_lines) in raw_cues {
        if out.len() >= MAX_CAPTION_CUES {
            break;
        }
        // Collapse consecutive rolling duplicate lines emitted by YouTube auto-captions.
        if let Some(ref tail) = prev_tail_line {
            while cue_lines.first().is_some_and(|first| first == tail) {
                cue_lines.remove(0);
            }
        }
        if cue_lines.is_empty() {
            // Identical rolling freeze frame (e.g. 10 ms transition cue): extend previous cue.
            if let Some(prev) = out.last_mut()
                && end_ms > prev.end_ms
            {
                prev.end_ms = end_ms;
            }
            continue;
        }
        let next_tail = cue_lines.last().cloned();
        let joined = redact_live_context_text(&cue_lines.join(" "), MAX_CAPTION_CUE_CHARS);
        if joined.is_empty() {
            continue;
        }
        if let Some(prev) = out.last_mut()
            && prev.text == joined
        {
            prev.end_ms = prev.end_ms.max(end_ms);
            prev_tail_line = next_tail;
            continue;
        }
        if let Some(prev) = out.last_mut()
            && prev.end_ms > start_ms
            && start_ms > prev.start_ms
        {
            prev.end_ms = start_ms;
        }
        if end_ms > start_ms {
            out.push(YouTubeCaptionCue {
                start_ms,
                end_ms,
                text: joined,
            });
            prev_tail_line = next_tail;
        }
    }

    out
}

/// Binary-search the active cleaned caption line for `position_ms` (`[start_ms, end_ms)`).
pub fn active_caption_line_from_cues(
    cues: &[YouTubeCaptionCue],
    position_ms: u64,
) -> Option<String> {
    if cues.is_empty() {
        return None;
    }
    let idx = cues.partition_point(|c| c.start_ms <= position_ms);
    if idx == 0 {
        return None;
    }
    let cue = &cues[idx - 1];
    (position_ms >= cue.start_ms && position_ms < cue.end_ms).then(|| cue.text.clone())
}

fn parse_chapter_timestamp_token(raw: &str) -> Option<u64> {
    let trimmed = raw
        .trim()
        .trim_start_matches(['(', '['])
        .trim_end_matches([')', ']', ':']);
    let parts: Vec<&str> = trimmed.split(':').collect();
    match parts.as_slice() {
        [mins, secs] => {
            if mins.is_empty()
                || mins.len() > 3
                || secs.len() != 2
                || !mins.bytes().all(|b| b.is_ascii_digit())
                || !secs.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let m: u64 = mins.parse().ok()?;
            let s: u64 = secs.parse().ok()?;
            if s >= 60 {
                return None;
            }
            Some(m.saturating_mul(60).saturating_add(s))
        }
        [hours, mins, secs] => {
            if hours.is_empty()
                || hours.len() > 2
                || mins.len() != 2
                || secs.len() != 2
                || !hours.bytes().all(|b| b.is_ascii_digit())
                || !mins.bytes().all(|b| b.is_ascii_digit())
                || !secs.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let h: u64 = hours.parse().ok()?;
            let m: u64 = mins.parse().ok()?;
            let s: u64 = secs.parse().ok()?;
            if m >= 60 || s >= 60 {
                return None;
            }
            Some(
                h.saturating_mul(3600)
                    .saturating_add(m.saturating_mul(60))
                    .saturating_add(s),
            )
        }
        _ => None,
    }
}

fn clean_chapter_title(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| {
            c.is_whitespace() || matches!(c, '-' | '–' | '—' | ':' | '|' | '•' | '·' | '/')
        })
        .trim();
    redact_live_context_text(trimmed, MAX_CHAPTER_TITLE_CHARS)
}

fn strip_optional_list_prefix(line: &str) -> &str {
    for prefix in ["- ", "• ", "* ", "· "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return rest.trim_start();
        }
    }
    // Strip optional numbered prefix such as `1. ` or `12) `.
    let bytes = line.as_bytes();
    let mut digits = 0usize;
    while digits < bytes.len() && digits < 2 && bytes[digits].is_ascii_digit() {
        digits += 1;
    }
    if digits > 0
        && digits + 1 < bytes.len()
        && matches!(bytes[digits], b'.' | b')')
        && bytes[digits + 1].is_ascii_whitespace()
    {
        return line[digits + 2..].trim_start();
    }
    line
}

fn parse_description_chapter_line(raw_line: &str) -> Option<(u64, String)> {
    let line = strip_optional_list_prefix(raw_line.trim());
    if line.is_empty() {
        return None;
    }
    // 1. Leading timestamp (`0:00 Intro`, `(01:23) - Cooking`, `1:02:03 Q&A`).
    if let Some(lead_end) =
        line.find(|c: char| c.is_whitespace() || matches!(c, '-' | '–' | '—' | '|' | '•' | '·'))
        && lead_end > 0
        && lead_end < line.len()
    {
        let lead_tok = &line[..lead_end];
        if let Some(secs) = parse_chapter_timestamp_token(lead_tok) {
            let title = clean_chapter_title(&line[lead_end..]);
            if !title.is_empty() {
                return Some((secs, title));
            }
        }
    }
    // 2. Trailing timestamp (`Intro 0:00`, `Cooking - 01:23`, `הכנת הרוטב (02:30)`).
    if let Some(trail_start) =
        line.rfind(|c: char| c.is_whitespace() || matches!(c, '-' | '–' | '—' | '|' | '•' | '·'))
    {
        let sep_len = line[trail_start..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1);
        let tok_start = trail_start + sep_len;
        if tok_start < line.len() {
            let trail_tok = &line[tok_start..];
            if let Some(secs) = parse_chapter_timestamp_token(trail_tok) {
                let title = clean_chapter_title(&line[..trail_start]);
                if !title.is_empty() {
                    return Some((secs, title));
                }
            }
        }
    }
    None
}

/// Parse uploader chapters from a YouTube video description (`M:SS` or `H:MM:SS`, leading or
/// trailing). Requires `>= 3` strictly increasing timestamps starting at `<= 10 s`, with all
/// titles scrubbed through [`redact_live_context_text`].
pub fn parse_description_chapters(desc: &str, duration_secs: u64) -> Vec<YouTubeChapter> {
    let mut chapters = Vec::new();
    for line in desc.lines() {
        let Some((start_secs, title)) = parse_description_chapter_line(line) else {
            continue;
        };
        if duration_secs > 0 && start_secs >= duration_secs {
            continue;
        }
        chapters.push(YouTubeChapter { start_secs, title });
        if chapters.len() >= MAX_CHAPTERS {
            break;
        }
    }
    if chapters.len() < 3 || chapters[0].start_secs > 10 {
        return Vec::new();
    }
    if !chapters.windows(2).all(|w| w[1].start_secs > w[0].start_secs) {
        return Vec::new();
    }
    chapters
}

/// Format seconds cleanly as `M:SS` or `H:MM:SS`.
pub fn format_chapter_timestamp(secs: u64) -> String {
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let rem = secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{rem:02}")
    } else {
        format!("{mins}:{rem:02}")
    }
}

/// Format chapters (and optional highlight peak) into a compact redacted prompt string (`<= 280` chars).
pub fn format_compact_chapters_for_prompt(
    chapters: &[YouTubeChapter],
    highlight_secs: Option<u64>,
) -> Option<String> {
    if chapters.is_empty() && highlight_secs.is_none() {
        return None;
    }
    let mut parts: Vec<String> = Vec::with_capacity(chapters.len().min(10) + 1);
    let mut approx_chars = 0usize;
    for ch in chapters {
        let title = redact_live_context_text(&ch.title, 36);
        if title.is_empty() {
            continue;
        }
        let item = format!("{} {}", format_chapter_timestamp(ch.start_secs), title);
        let added = item.chars().count() + if parts.is_empty() { 0 } else { 3 };
        if !parts.is_empty() && approx_chars + added > 256 {
            break;
        }
        approx_chars += added;
        parts.push(item);
    }
    if let Some(hl) = highlight_secs {
        let hl_part = format!("highlight={}", format_chapter_timestamp(hl));
        let added = hl_part.chars().count() + if parts.is_empty() { 0 } else { 3 };
        if parts.is_empty() || approx_chars + added <= 280 {
            parts.push(hl_part);
        }
    }
    if parts.is_empty() {
        return None;
    }
    let clean = redact_live_context_text(&parts.join(" | "), 280);
    (!clean.is_empty()).then_some(clean)
}

const STOP_WORDS_EN: &[&str] = &[
    "about", "actually", "after", "again", "all", "also", "and", "another", "any", "are", "aren",
    "around", "back", "basically", "because", "been", "before", "being", "between", "bit", "both",
    "but", "can", "cant", "come", "could", "day", "did", "didn", "didnt", "does", "doesn", "doesnt",
    "doing", "don", "done", "dont", "down", "each", "even", "every", "everyone", "first", "for",
    "from", "get", "getting", "give", "going", "gonna", "good", "got", "great", "guys", "had",
    "has", "have", "hello", "her", "here", "hey", "him", "his", "how", "into", "isn", "isnt",
    "its", "ive", "just", "keep", "kind", "know", "last", "let", "lets", "like", "little", "long",
    "look", "lot", "made", "make", "making", "many", "may", "maybe", "more", "most", "much",
    "must", "need", "new", "next", "nice", "not", "now", "off", "okay", "old", "one", "only",
    "other", "our", "out", "over", "own", "part", "people", "pretty", "put", "really", "right",
    "said", "same", "say", "see", "she", "should", "show", "some", "something", "sort", "still",
    "such", "sure", "take", "taking", "tell", "than", "thank", "thanks", "that", "thats", "the",
    "their", "them", "then", "there", "these", "they", "theyre", "thing", "things", "think",
    "this", "those", "three", "through", "time", "today", "too", "try", "two", "under", "use",
    "using", "very", "video", "want", "was", "wasn", "way", "welcome", "well", "were", "weren",
    "what", "when", "where", "which", "while", "who", "why", "will", "with", "won", "would",
    "yeah", "yes", "yet", "you", "your", "youre",
];

const STOP_WORDS_HE: &[&str] = &[
    "אבל", "אחד", "אחרי", "אחת", "איך", "אין", "איפה", "אלא", "אלה", "אלו", "אני", "אנחנו",
    "אפשר", "אשר", "אתה", "אתם", "בואו", "בגלל", "בדיוק", "הוא", "הזה", "הזאת", "היא", "היה",
    "היום", "היו", "הם", "הן", "זאת", "יהיה", "יכול", "יותר", "כאן", "כבר", "כדי", "כזה",
    "ככה", "כמו", "לגמרי", "להיות", "למה", "לפני", "מאוד", "ממש", "מתי", "עוד", "עכשיו",
    "פשוט", "צריך", "קצת", "שלום", "שלי", "שלך", "שלנו", "שני", "תהיה", "תודה", "תמיד",
];

const STOP_WORDS_RU: &[&str] = &[
    "без", "будем", "будет", "была", "были", "было", "быть", "вам", "вас", "весь", "видео", "вот",
    "все", "всё", "всего", "всех", "вся", "всю", "где", "давайте", "два", "для", "его", "если",
    "есть", "еще", "ещё", "или", "как", "когда", "кто", "между", "можно", "над", "надо", "нам",
    "нас", "нет", "них", "нужно", "она", "они", "оно", "очень", "перед", "под", "после", "потом",
    "при", "привет", "про", "просто", "раз", "сегодня", "сейчас", "так", "там", "тоже", "три",
    "тут", "уже", "чем", "через", "что", "чтобы", "эта", "эти", "это", "этот",
];

fn is_stop_word(word: &str) -> bool {
    STOP_WORDS_EN.binary_search(&word).is_ok()
        || STOP_WORDS_HE.contains(&word)
        || STOP_WORDS_RU.contains(&word)
}

fn tokenize_content_words(text: &str, min_chars: usize) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric()) {
        if raw.is_empty() {
            continue;
        }
        let lower = raw.to_lowercase();
        if lower.chars().count() < min_chars {
            continue;
        }
        if lower.chars().all(char::is_numeric) {
            continue;
        }
        if is_stop_word(&lower) {
            continue;
        }
        out.push(lower);
    }
    out
}

fn capitalize_first_char(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => {
            let mut out = String::with_capacity(word.len() + 2);
            for up in first.to_uppercase() {
                out.push(up);
            }
            out.push_str(chars.as_str());
            out
        }
        None => String::new(),
    }
}

/// Zero-LLM TF-IDF pause-split auto-chaptering for videos `>= 360 s` (6 min) with captions
/// and no uploader chapters. Finds longest inter-cue pauses near ~4-minute intervals (clamped
/// to `3..=8` segments) and names each segment from its top 2 distinguishing local terms.
pub fn generate_tfidf_auto_chapters(
    cues: &[YouTubeCaptionCue],
    duration_secs: u64,
) -> Vec<YouTubeChapter> {
    if duration_secs < AUTO_CHAPTER_MIN_DURATION_SECS || cues.len() < 3 {
        return Vec::new();
    }
    let target_segments = (((duration_secs + 120) / 240).clamp(3, 8) as usize).min(cues.len());
    if target_segments < 3 {
        return Vec::new();
    }

    let duration_ms = duration_secs.saturating_mul(1000);
    let interval_ms = duration_ms / target_segments as u64;
    let half_window = (interval_ms / 3).clamp(30_000, 90_000);

    let mut split_indices: Vec<usize> = Vec::with_capacity(target_segments + 1);
    split_indices.push(0);
    let mut prev_split = 0usize;

    for boundary in 1..target_segments {
        let ideal_ms = (duration_ms.saturating_mul(boundary as u64)) / target_segments as u64;
        let min_i = prev_split + 1;
        let max_i = cues.len() - (target_segments - boundary);
        if min_i > max_i {
            break;
        }
        let win_lo = ideal_ms.saturating_sub(half_window);
        let win_hi = ideal_ms.saturating_add(half_window);

        let mut best_in_window: Option<(u64, Reverse<u64>, usize)> = None;
        for idx in min_i..=max_i {
            let start = cues[idx].start_ms;
            if start >= win_lo && start <= win_hi {
                let gap = start.saturating_sub(cues[idx - 1].end_ms);
                let key = (gap, Reverse(start.abs_diff(ideal_ms)), idx);
                if best_in_window.is_none_or(|cur| key > cur) {
                    best_in_window = Some(key);
                }
            }
        }
        let chosen = if let Some((_, _, idx)) = best_in_window {
            idx
        } else {
            (min_i..=max_i)
                .min_by_key(|&idx| cues[idx].start_ms.abs_diff(ideal_ms))
                .unwrap_or(min_i)
        };
        split_indices.push(chosen);
        prev_split = chosen;
    }
    split_indices.push(cues.len());

    // Build segment slices ensuring strictly increasing start timestamps.
    let mut segments: Vec<(u64, usize, usize)> = Vec::with_capacity(target_segments);
    for (seg_idx, pair) in split_indices.windows(2).enumerate() {
        let (lo, hi) = (pair[0], pair[1]);
        if lo >= hi {
            continue;
        }
        let raw_start_secs = cues[lo].start_ms / 1000;
        let start_secs = if seg_idx == 0 && raw_start_secs <= 10 {
            0
        } else {
            raw_start_secs
        };
        if let Some(last) = segments.last_mut()
            && start_secs <= last.0
        {
            last.2 = hi;
            continue;
        }
        if start_secs < duration_secs {
            segments.push((start_secs, lo, hi));
        }
    }
    if segments.len() < 3 {
        return Vec::new();
    }

    // Per-segment TF & corpus DF over Unicode word tokens (> 2 chars, excluding stop words).
    let seg_count = segments.len();
    let mut seg_tfs: Vec<(HashMap<String, u32>, u32)> = Vec::with_capacity(seg_count);
    let mut doc_freq: HashMap<String, u32> = HashMap::new();

    for &(_, lo, hi) in &segments {
        let mut counts: HashMap<String, u32> = HashMap::new();
        let mut total = 0u32;
        for cue in &cues[lo..hi] {
            for tok in tokenize_content_words(&cue.text, 3) {
                *counts.entry(tok).or_insert(0) += 1;
                total = total.saturating_add(1);
            }
        }
        for term in counts.keys() {
            *doc_freq.entry(term.clone()).or_insert(0) += 1;
        }
        seg_tfs.push((counts, total));
    }

    let n_docs = seg_count as f64;
    let mut out = Vec::with_capacity(seg_count);
    for (idx, (&(start_secs, _, _), (counts, total))) in
        segments.iter().zip(seg_tfs.iter()).enumerate()
    {
        let title = if *total == 0 {
            format!("Part {}", idx + 1)
        } else {
            let total_f = *total as f64;
            let mut scored: Vec<(f64, u32, &str)> = counts
                .iter()
                .map(|(term, &cnt)| {
                    let df = doc_freq.get(term).copied().unwrap_or(1) as f64;
                    let tf = cnt as f64 / total_f;
                    let idf = (n_docs / df).ln() + 0.25;
                    (tf * idf, cnt, term.as_str())
                })
                .collect();
            scored.sort_by(|a, b| {
                b.0.total_cmp(&a.0)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| a.2.cmp(b.2))
            });
            let top: Vec<String> = scored
                .iter()
                .take(2)
                .map(|(_, _, term)| capitalize_first_char(term))
                .collect();
            if top.is_empty() {
                format!("Part {}", idx + 1)
            } else {
                top.join(" · ")
            }
        };
        let clean_title = redact_live_context_text(&title, MAX_CHAPTER_TITLE_CHARS);
        out.push(YouTubeChapter {
            start_secs,
            title: if clean_title.is_empty() {
                format!("Part {}", idx + 1)
            } else {
                clean_title
            },
        });
    }

    out
}

const HIGHLIGHT_INTENT_PHRASES: &[&str] = &[
    "highlight",
    "good part",
    "best part",
    "most replayed",
    "most watched",
    "החלק הטוב",
    "הקטע הטוב",
    "הרגע הכי טוב",
    "הכי טוב",
    "лучший момент",
    "самый лучший",
    "интересный момент",
];

const NAVIGATION_FILLER_TOKENS: &[&str] = &[
    "skip", "jump", "find", "moment", "section", "chapter", "scene", "shows", "talks", "talking",
    "קפוץ", "דלג", "מצא", "חלק", "קטע", "פרק", "перемотай", "найди", "момент", "часть",
];

fn extract_query_tokens(query: &str) -> Vec<String> {
    let raw: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .filter(|s| s.chars().count() >= 2)
        .collect();
    if raw.is_empty() {
        return Vec::new();
    }
    let filtered: Vec<String> = raw
        .iter()
        .filter(|t| !is_stop_word(t) && !NAVIGATION_FILLER_TOKENS.contains(&t.as_str()))
        .cloned()
        .collect();
    let mut chosen = if filtered.is_empty() { raw } else { filtered };
    chosen.sort();
    chosen.dedup();
    chosen
}

fn score_text_against_query(haystack_lower: &str, phrase_lower: &str, q_tokens: &[String]) -> u32 {
    if haystack_lower.is_empty() {
        return 0;
    }
    let mut score = 0u32;
    if !phrase_lower.is_empty() && haystack_lower.contains(phrase_lower) {
        score += 100;
    }
    if q_tokens.is_empty() {
        return score;
    }
    let hay_words: Vec<&str> = haystack_lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    let mut matched_tokens = 0u32;
    for qt in q_tokens {
        if hay_words.iter().any(|w| *w == qt.as_str()) {
            score += 10;
            matched_tokens += 1;
        } else if qt.chars().count() >= 3
            && hay_words
                .iter()
                .any(|w| w.starts_with(qt.as_str()) || (w.chars().count() >= 3 && qt.starts_with(*w)))
        {
            score += 6;
            matched_tokens += 1;
        }
    }
    if matched_tokens == 0 && score == 0 {
        return 0;
    }
    score + matched_tokens * 4
}

/// Find a timestamp matching `query` via highlight intent, chapters first, then caption cues.
pub fn find_moment_in_chapters_or_cues(
    query: &str,
    chapters: &[YouTubeChapter],
    cues: &[YouTubeCaptionCue],
    highlight_secs: Option<u64>,
) -> Option<(u64, String)> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_lowercase();

    if let Some(hl) = highlight_secs
        && HIGHLIGHT_INTENT_PHRASES.iter().any(|p| lower.contains(p))
    {
        return Some((hl, "Highlight".to_string()));
    }

    let q_tokens = extract_query_tokens(trimmed);
    if q_tokens.is_empty() {
        return None;
    }

    // 1. Search chapters first (token overlap + exact phrase bonus).
    let mut best_chapter: Option<(u32, Reverse<u64>, &YouTubeChapter)> = None;
    for ch in chapters {
        let ch_lower = ch.title.to_lowercase();
        let sc = score_text_against_query(&ch_lower, &lower, &q_tokens);
        if sc > 0 {
            let key = (sc, Reverse(ch.start_secs));
            if best_chapter.is_none_or(|(bs, bt, _)| key > (bs, bt)) {
                best_chapter = Some((sc, Reverse(ch.start_secs), ch));
            }
        }
    }
    if let Some((_, _, ch)) = best_chapter {
        let matched = redact_live_context_text(&ch.title, 120);
        return Some((ch.start_secs, matched));
    }

    // 2. Search caption cues (single cues and 2-cue sliding windows for cross-cue phrases).
    let mut best_cue: Option<(u32, u8, Reverse<u64>, String)> = None;
    for (idx, cue) in cues.iter().enumerate() {
        let c_lower = cue.text.to_lowercase();
        let sc = score_text_against_query(&c_lower, &lower, &q_tokens);
        if sc > 0 {
            let secs = cue.start_ms / 1000;
            let key = (sc, 1u8, Reverse(secs));
            if best_cue.as_ref().is_none_or(|(bs, bp, bt, _)| key > (*bs, *bp, *bt)) {
                best_cue = Some((sc, 1u8, Reverse(secs), cue.text.clone()));
            }
        }
        if let Some(next_cue) = cues.get(idx + 1)
            && q_tokens.len() >= 2
        {
            let combined = format!("{} {}", cue.text, next_cue.text);
            let comb_lower = combined.to_lowercase();
            let comb_sc = score_text_against_query(&comb_lower, &lower, &q_tokens);
            if comb_sc > sc {
                let secs = cue.start_ms / 1000;
                let key = (comb_sc, 0u8, Reverse(secs));
                if best_cue.as_ref().is_none_or(|(bs, bp, bt, _)| key > (*bs, *bp, *bt)) {
                    best_cue = Some((comb_sc, 0u8, Reverse(secs), combined));
                }
            }
        }
    }

    best_cue.map(|(_, _, Reverse(secs), snippet)| (secs, redact_live_context_text(&snippet, 120)))
}

/// Extract bounded `shortDescription` from an Innertube `/player` payload (preserving newlines
/// so uploader chapters can be parsed without extra round-trips).
pub fn extract_player_short_description(val: &Value) -> Option<String> {
    let raw = val
        .pointer("/videoDetails/shortDescription")
        .and_then(Value::as_str)?
        .trim();
    if raw.is_empty() {
        return None;
    }
    let clean = sanitize_text(raw, MAX_SHORT_DESCRIPTION_CHARS);
    (!clean.is_empty()).then_some(clean)
}

/// Extract SSRF- and host-allowlist-validated caption tracks plus per-URL `isTranslatable` map
/// directly from an Innertube `/player` response.
pub fn extract_player_caption_tracks(
    val: &Value,
    policy: SsrfPolicy,
) -> (Vec<YouTubeCaptionTrack>, HashMap<String, bool>) {
    let mut tracks = Vec::new();
    let mut translatable = HashMap::new();
    let Some(arr) = val
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(Value::as_array)
    else {
        return (tracks, translatable);
    };
    for entry in arr {
        if tracks.len() >= MAX_CAPTION_TRACKS {
            break;
        }
        let Some(raw_url) = entry.get("baseUrl").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        let Ok(parsed) = validate_ssrf_url(raw_url, policy) else {
            continue;
        };
        if !is_allowed_vtt_host(&parsed, policy.allow_loopback) {
            continue;
        }
        let Some(raw_lang) = entry.get("languageCode").and_then(Value::as_str) else {
            continue;
        };
        let Some(lang_code) = normalize_caption_lang_input(raw_lang) else {
            continue;
        };
        let raw_name = extract_innertube_text(entry.get("name"));
        let name = {
            let clean = redact_live_context_text(raw_name.trim(), 48);
            if clean.is_empty() {
                lang_code.clone()
            } else {
                clean
            }
        };
        let is_auto = entry.get("kind").and_then(Value::as_str) == Some("asr")
            || entry
                .get("vssId")
                .and_then(Value::as_str)
                .is_some_and(|v| v.starts_with("a."));
        let is_translatable = entry
            .get("isTranslatable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        translatable.insert(raw_url.to_string(), is_translatable);
        tracks.push(YouTubeCaptionTrack {
            lang_code,
            name,
            base_url: raw_url.to_string(),
            is_auto,
        });
    }
    (tracks, translatable)
}

/// Choose the best caption track for `desired_lang` (returning optional `tlang` translation code
/// only when no native track matches and the selected source track is translatable).
pub fn select_caption_track<'a>(
    tracks: &'a [YouTubeCaptionTrack],
    desired_lang: Option<&str>,
    translatable: &HashMap<String, bool>,
) -> Option<(&'a YouTubeCaptionTrack, Option<String>)> {
    if tracks.is_empty() {
        return None;
    }
    if let Some(lang) = desired_lang {
        if !is_valid_caption_lang(lang) {
            return None;
        }
        // 1. Native manual track in desired language.
        if let Some(t) = tracks.iter().find(|t| t.lang_code == lang && !t.is_auto) {
            return Some((t, None));
        }
        // 2. Native auto track in desired language.
        if let Some(t) = tracks.iter().find(|t| t.lang_code == lang) {
            return Some((t, None));
        }
        // 3. Machine-translate a translatable track via `&tlang=<lang>`.
        let is_ok_to_translate = |t: &YouTubeCaptionTrack| {
            translatable.get(&t.base_url).copied().unwrap_or(true)
        };
        let source = tracks
            .iter()
            .filter(|t| is_ok_to_translate(t))
            .max_by_key(|t| (!t.is_auto, t.lang_code == "en"))?;
        return Some((source, Some(lang.to_string())));
    }
    // No explicit language requested: prefer manual English -> any manual -> auto English -> first.
    let picked = tracks
        .iter()
        .max_by_key(|t| (!t.is_auto, t.lang_code == "en"))?;
    Some((picked, None))
}

fn parse_u64_json(val: Option<&Value>) -> Option<u64> {
    val.and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
    })
}

fn parse_f64_json(val: Option<&Value>) -> Option<f64> {
    val.and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
    })
    .filter(|n| n.is_finite())
}

fn walk_next_chapters_and_heatmap(
    val: &Value,
    depth: usize,
    chapters_out: &mut Vec<YouTubeChapter>,
    best_peak: &mut Option<(f64, u64)>,
) {
    if depth >= MAX_NEXT_JSON_DEPTH {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(chap) = map.get("chapterRenderer").and_then(Value::as_object)
                && chapters_out.len() < MAX_CHAPTERS
                && let Some(start_ms) = parse_u64_json(chap.get("timeRangeStartMillis"))
            {
                let raw_title = extract_innertube_text(chap.get("title"));
                let title = redact_live_context_text(raw_title.trim(), MAX_CHAPTER_TITLE_CHARS);
                if !title.is_empty() {
                    chapters_out.push(YouTubeChapter {
                        start_secs: start_ms / 1000,
                        title,
                    });
                }
            }
            if let Some(hm) = map.get("heatMarkerRenderer").and_then(Value::as_object)
                && let Some(score) =
                    parse_f64_json(hm.get("heatMarkerIntensityScoreNormalized"))
                && score > 0.0
                && let Some(start_ms) = parse_u64_json(hm.get("timeRangeStartMillis"))
            {
                let secs = start_ms / 1000;
                if best_peak.is_none_or(|(best_score, _)| score > best_score) {
                    *best_peak = Some((score, secs));
                }
            }
            if map.get("markerType").and_then(Value::as_str) == Some("MARKER_TYPE_HEATMAP")
                && let Some(markers) = map.get("markers").and_then(Value::as_array)
            {
                for m in markers {
                    let score = parse_f64_json(
                        m.get("intensityScoreNormalized")
                            .or_else(|| m.get("heatMarkerIntensityScoreNormalized")),
                    );
                    let start_ms = parse_u64_json(
                        m.get("startMillis")
                            .or_else(|| m.get("timeRangeStartMillis")),
                    );
                    if let (Some(score), Some(start_ms)) = (score, start_ms)
                        && score > 0.0
                    {
                        let secs = start_ms / 1000;
                        if best_peak.is_none_or(|(best_score, _)| score > best_score) {
                            *best_peak = Some((score, secs));
                        }
                    }
                }
            }
            for (k, child) in map {
                if matches!(k.as_str(), "chapterRenderer" | "heatMarkerRenderer") {
                    continue;
                }
                walk_next_chapters_and_heatmap(child, depth + 1, chapters_out, best_peak);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                walk_next_chapters_and_heatmap(child, depth + 1, chapters_out, best_peak);
            }
        }
        _ => {}
    }
}

/// Extract `chapterRenderer` chapters and `MARKER_TYPE_HEATMAP` / `heatMarkerRenderer` peak
/// directly from an Innertube `/youtubei/v1/next` response (zero extra round-trips).
pub fn extract_next_chapters_and_highlight(
    val: &Value,
    duration_secs: u64,
) -> (Vec<YouTubeChapter>, Option<u64>) {
    let mut raw_chapters = Vec::new();
    let mut best_peak: Option<(f64, u64)> = None;
    walk_next_chapters_and_heatmap(val, 0, &mut raw_chapters, &mut best_peak);

    raw_chapters.sort_by_key(|c| c.start_secs);
    let mut deduped: Vec<YouTubeChapter> = Vec::with_capacity(raw_chapters.len());
    let mut seen_secs: HashSet<u64> = HashSet::new();
    for ch in raw_chapters {
        if duration_secs > 0 && ch.start_secs >= duration_secs {
            continue;
        }
        if seen_secs.insert(ch.start_secs) {
            deduped.push(ch);
            if deduped.len() >= MAX_CHAPTERS {
                break;
            }
        }
    }
    let highlight = best_peak
        .map(|(_, secs)| secs)
        .filter(|&secs| duration_secs == 0 || secs < duration_secs);
    (deduped, highlight)
}

/// Parse a SponsorBlock `/api/skipSegments/<4-hex-sha256>` JSON response, filtering strictly
/// for exact `videoID == video_id`.
pub fn parse_sponsorblock_response(val: &Value, video_id: &str) -> SponsorBlockResult {
    let Some(entries) = val.as_array() else {
        return SponsorBlockResult::default();
    };
    let mut skip_segments = Vec::new();
    let mut highlight_secs = None;

    for entry in entries {
        if entry.get("videoID").and_then(Value::as_str) != Some(video_id) {
            continue;
        }
        let Some(segments) = entry.get("segments").and_then(Value::as_array) else {
            continue;
        };
        for seg in segments {
            let Some(category) = seg.get("category").and_then(Value::as_str) else {
                continue;
            };
            if !matches!(
                category,
                "sponsor" | "selfpromo" | "intro" | "music_offtopic" | "poi_highlight"
            ) {
                continue;
            }
            let Some(bounds) = seg.get("segment").and_then(Value::as_array) else {
                continue;
            };
            if bounds.len() < 2 {
                continue;
            }
            let (Some(start_f), Some(end_f)) = (bounds[0].as_f64(), bounds[1].as_f64()) else {
                continue;
            };
            if !start_f.is_finite() || !end_f.is_finite() || start_f < 0.0 || end_f < 0.0 {
                continue;
            }
            let action_type = seg.get("actionType").and_then(Value::as_str);
            if category == "poi_highlight" || action_type == Some("poi") {
                if highlight_secs.is_none() {
                    highlight_secs = Some(start_f.round() as u64);
                }
                continue;
            }
            if matches!(action_type, Some("mute") | Some("full") | Some("chapter")) {
                continue;
            }
            let start_secs = start_f.floor() as u64;
            let end_secs = end_f.ceil() as u64;
            if end_secs > start_secs && end_secs.saturating_sub(start_secs) >= 2 {
                skip_segments.push(SponsorSkipSegment {
                    start_secs,
                    end_secs,
                    category: category.to_string(),
                });
            }
        }
    }

    skip_segments.sort_by_key(|s| (s.start_secs, s.end_secs));
    skip_segments.dedup();
    skip_segments.truncate(MAX_SPONSOR_SEGMENTS);
    SponsorBlockResult {
        skip_segments,
        highlight_secs,
    }
}

fn strip_dearrow_casing_markers(raw: &str) -> String {
    raw.split_whitespace()
        .map(|w| w.strip_prefix('>').unwrap_or(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse a DeArrow `/api/branding/<4-hex-sha256>` JSON response and return the top non-casual
/// title for `video_id`, scrubbed via [`redact_live_context_text`].
pub fn parse_dearrow_response(val: &Value, video_id: &str) -> Option<String> {
    let titles = val.get(video_id)?.get("titles")?.as_array()?;
    let mut best: Option<(bool, i64, String)> = None;
    for entry in titles {
        if entry.get("casualMode").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let locked = entry.get("locked").and_then(Value::as_bool).unwrap_or(false);
        let votes = entry.get("votes").and_then(Value::as_i64).unwrap_or(0);
        if votes < 0 && !locked {
            continue;
        }
        let Some(raw_title) = entry.get("title").and_then(Value::as_str) else {
            continue;
        };
        let cleaned = redact_live_context_text(
            &strip_dearrow_casing_markers(raw_title),
            MAX_DEARROW_TITLE_CHARS,
        );
        if cleaned.is_empty() {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(b_locked, b_votes, _)| (locked, votes) > (*b_locked, *b_votes))
        {
            best = Some((locked, votes, cleaned));
        }
    }
    best.map(|(_, _, title)| title)
}

/// Fetch SponsorBlock segments & `poi_highlight` using the 4-hex SHA-256 hash prefix API.
/// Strictly fail-open (`2 s` timeout, `redirect::Policy::none()`, `SsrfPolicy`, `<= 128 KiB`).
pub async fn fetch_sponsorblock_segments(
    client: &reqwest::Client,
    base_url: &str,
    video_id: &str,
) -> SponsorBlockResult {
    if !is_valid_youtube_video_id(video_id) {
        return SponsorBlockResult::default();
    }
    let clean_base = base_url.trim().trim_end_matches('/');
    let allow_loopback = reqwest::Url::parse(clean_base)
        .ok()
        .and_then(|u| u.host_str().map(is_loopback_host))
        .unwrap_or(false);
    let policy = enrichment_ssrf_policy(allow_loopback);
    let prefix = sponsorblock_hash_prefix(video_id);
    let Ok(mut url) = reqwest::Url::parse(&format!("{clean_base}/api/skipSegments/{prefix}")) else {
        return SponsorBlockResult::default();
    };
    url.query_pairs_mut()
        .append_pair("categories", SPONSORBLOCK_CATEGORIES_JSON);
    if validate_parsed_ssrf_url_with_dns(&url, policy).await.is_err() {
        return SponsorBlockResult::default();
    }
    let resp = match client
        .get(url)
        .timeout(SPONSORBLOCK_TIMEOUT)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        _ => {
            tracing::debug!(
                event = "yt_sponsorblock_fetch",
                ok = false,
                segments_count = 0usize,
                has_highlight = false,
                "sponsorblock fetch skipped or failed"
            );
            return SponsorBlockResult::default();
        }
    };
    let Ok(bytes) = read_bounded_bytes(resp, MAX_SPONSORBLOCK_JSON_BYTES, "sponsorblock").await
    else {
        return SponsorBlockResult::default();
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return SponsorBlockResult::default();
    };
    let result = parse_sponsorblock_response(&val, video_id);
    tracing::debug!(
        event = "yt_sponsorblock_fetch",
        ok = true,
        segments_count = result.skip_segments.len(),
        has_highlight = result.highlight_secs.is_some(),
        "sponsorblock fetch complete"
    );
    result
}

/// Fetch opt-in DeArrow clean title using the 4-hex SHA-256 hash prefix API.
/// Strictly fail-open (`2 s` timeout, `redirect::Policy::none()`, `SsrfPolicy`, `<= 128 KiB`).
pub async fn fetch_dearrow_title(
    client: &reqwest::Client,
    base_url: &str,
    video_id: &str,
) -> Option<String> {
    if !is_valid_youtube_video_id(video_id) {
        return None;
    }
    let clean_base = base_url.trim().trim_end_matches('/');
    let allow_loopback = reqwest::Url::parse(clean_base)
        .ok()
        .and_then(|u| u.host_str().map(is_loopback_host))
        .unwrap_or(false);
    let policy = enrichment_ssrf_policy(allow_loopback);
    let prefix = sponsorblock_hash_prefix(video_id);
    let url = reqwest::Url::parse(&format!("{clean_base}/api/branding/{prefix}")).ok()?;
    validate_parsed_ssrf_url_with_dns(&url, policy).await.ok()?;

    let resp = match client
        .get(url)
        .timeout(SPONSORBLOCK_TIMEOUT)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        _ => {
            tracing::debug!(
                event = "yt_dearrow_fetch",
                ok = false,
                applied = false,
                "dearrow fetch skipped or failed"
            );
            return None;
        }
    };
    let bytes = read_bounded_bytes(resp, MAX_SPONSORBLOCK_JSON_BYTES, "dearrow")
        .await
        .ok()?;
    let val = serde_json::from_slice::<Value>(&bytes).ok()?;
    let title = parse_dearrow_response(&val, video_id);
    tracing::debug!(
        event = "yt_dearrow_fetch",
        ok = true,
        applied = title.is_some(),
        "dearrow fetch complete"
    );
    title
}

/// Fetch and clean a WebVTT caption track (`<= 2 MiB`, `SsrfPolicy`, host allowlist,
/// `redirect::Policy::none()`, strict `tlang` `^[a-z]{2,3}$`, fail-open).
pub async fn fetch_vtt_captions(
    client: &reqwest::Client,
    track: &YouTubeCaptionTrack,
    tlang: Option<&str>,
    allow_loopback: bool,
) -> Vec<YouTubeCaptionCue> {
    let Ok(url) = build_validated_vtt_url(&track.base_url, tlang, allow_loopback) else {
        return Vec::new();
    };
    let policy = enrichment_ssrf_policy(allow_loopback);
    if validate_parsed_ssrf_url_with_dns(&url, policy).await.is_err() {
        return Vec::new();
    }
    let resp = match client
        .get(url)
        .timeout(Duration::from_secs(4))
        .header(reqwest::header::USER_AGENT, "Mozilla/5.0")
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        _ => {
            tracing::debug!(
                event = "yt_vtt_fetch",
                ok = false,
                cues_count = 0usize,
                translated = tlang.is_some(),
                "youtube vtt fetch failed"
            );
            return Vec::new();
        }
    };
    let Ok(bytes) = read_bounded_bytes(resp, MAX_VTT_BYTES, "youtube vtt captions").await else {
        return Vec::new();
    };
    let Ok(raw) = String::from_utf8(bytes) else {
        return Vec::new();
    };
    let cues = parse_vtt_captions(&raw);
    tracing::debug!(
        event = "yt_vtt_fetch",
        ok = true,
        cues_count = cues.len(),
        translated = tlang.is_some(),
        "youtube vtt fetch complete"
    );
    cues
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn parse_vtt_strips_headers_tags_entities_and_rolling_duplicates_including_hebrew() {
        let vtt = "\u{feff}WEBVTT\n\
Kind: captions\n\
Language: en\n\
\n\
NOTE This is a multi-line\n\
comment that must be ignored\n\
\n\
STYLE\n\
::cue { color: white; }\n\
\n\
00:00:00.160 --> 00:00:02.400 align:start position:0%\n\
<b>hello</b><00:00:00.500><c> world</c> &amp; <i>friends</i>\n\
\n\
00:00:02.400 --> 00:00:02.410 align:start position:0%\n\
hello world &amp; friends\n\
\n\
00:00:02.410 --> 00:00:05.120 align:start position:0%\n\
hello world &amp; friends\n\
fresh &gt; canned &lt;3 &#39;sauce&#39; &quot;yay&quot;\n\
\n\
00:00:05.120 --> 00:00:07.800 align:start position:0%\n\
fresh &gt; canned &lt;3 &#39;sauce&#39; &quot;yay&quot;\n\
שלום<00:00:06.000><c> לכולם</c>\n\
\n\
00:00:07.800 --> 00:00:10.000 align:start position:0%\n\
שלום לכולם\n\
היום נכין פסטה עגבניות\n";

        let cues = parse_vtt_captions(vtt);
        assert_eq!(cues.len(), 4, "cues={cues:?}");
        assert_eq!(cues[0].text, "hello world & friends");
        assert_eq!(cues[0].start_ms, 160);
        assert_eq!(cues[0].end_ms, 2410);
        assert_eq!(cues[1].text, "fresh > canned <3 'sauce' \"yay\"");
        assert_eq!(cues[1].start_ms, 2410);
        assert_eq!(cues[1].end_ms, 5120);
        assert_eq!(cues[2].text, "שלום לכולם");
        assert_eq!(cues[3].text, "היום נכין פסטה עגבניות");
        assert!(cues.windows(2).all(|w| w[1].start_ms >= w[0].end_ms));

        assert_eq!(
            active_caption_line_from_cues(&cues, 1_000).as_deref(),
            Some("hello world & friends")
        );
        assert_eq!(
            active_caption_line_from_cues(&cues, 2_410).as_deref(),
            Some("fresh > canned <3 'sauce' \"yay\"")
        );
        assert_eq!(
            active_caption_line_from_cues(&cues, 8_500).as_deref(),
            Some("היום נכין פסטה עגבניות")
        );
        assert_eq!(active_caption_line_from_cues(&cues, 15_000), None);
    }

    #[test]
    fn parse_description_chapters_handles_leading_trailing_hms_and_validation_rules() {
        let desc = "\
Check out this pasta recipe!\n\
0:00 Intro & https://secret.example/x?token=abc Ingredients\n\
01:23 - Chopping Tomatoes\n\
Simmering the Sauce (03:45)\n\
Plating & Garnish 06:10\n\
1:02:05 Bonus Q&A\n";
        let chapters = parse_description_chapters(desc, 4_000);
        assert_eq!(chapters.len(), 5, "chapters={chapters:?}");
        assert_eq!(chapters[0].start_secs, 0);
        assert_eq!(chapters[0].title, "Intro & Ingredients");
        assert_eq!(chapters[1].start_secs, 83);
        assert_eq!(chapters[1].title, "Chopping Tomatoes");
        assert_eq!(chapters[2].start_secs, 225);
        assert_eq!(chapters[2].title, "Simmering the Sauce");
        assert_eq!(chapters[3].start_secs, 370);
        assert_eq!(chapters[3].title, "Plating & Garnish");
        assert_eq!(chapters[4].start_secs, 3725);
        assert_eq!(chapters[4].title, "Bonus Q&A");

        // Fewer than 3 chapters -> empty.
        let too_few = "0:00 Intro\n2:00 Main\n";
        assert!(parse_description_chapters(too_few, 600).is_empty());

        // First chapter > 10s -> empty.
        let late_start = "0:25 Intro\n2:00 Main\n4:00 Outro\n";
        assert!(parse_description_chapters(late_start, 600).is_empty());

        // Non-monotonic timestamps -> empty.
        let unordered = "0:00 Intro\n4:00 Part B\n2:00 Part A\n";
        assert!(parse_description_chapters(unordered, 600).is_empty());
    }

    #[test]
    fn tfidf_auto_chapters_names_10_minute_cooking_transcript_under_50ms() {
        let mut cues = Vec::new();
        let seg_lines: [&[&str]; 3] = [
            &[
                "kitchen spoon minute chop fresh garlic cloves carefully",
                "heat extra virgin olive oil and garlic inside hot skillet",
                "saute minced garlic with warm olive aroma in kitchen",
            ],
            &[
                "kitchen spoon minute pour crushed tomatoes into simmering pot",
                "stir fresh basil leaves with sweet tomatoes slowly",
                "simmer rich tomatoes and fragrant basil sauce gently",
            ],
            &[
                "kitchen spoon minute drain al dente pasta noodles cleanly",
                "sprinkle aged parmesan over warm pasta before serving",
                "plate delicious pasta topped with grated parmesan cheese",
            ],
        ];
        // Build 10-minute (600s) synthetic transcript with clear 10.5s pauses near 200s and 400s.
        for seg in 0..3usize {
            let base_sec = (seg as u64) * 200;
            for step in 0..38u64 {
                let start_ms = (base_sec + step * 5) * 1000;
                let end_ms = start_ms + 4500;
                let line = seg_lines[seg][(step as usize) % seg_lines[seg].len()];
                cues.push(YouTubeCaptionCue {
                    start_ms,
                    end_ms,
                    text: line.to_string(),
                });
            }
        }

        let t0 = Instant::now();
        let chapters = generate_tfidf_auto_chapters(&cues, 600);
        let elapsed_ms = t0.elapsed().as_millis();

        assert!(elapsed_ms < 50, "TF-IDF auto-chapters took {elapsed_ms}ms");
        assert_eq!(chapters.len(), 3, "chapters={chapters:?}");
        assert_eq!(chapters[0].start_secs, 0);
        assert!(chapters[1].start_secs >= 180 && chapters[1].start_secs <= 220);
        assert!(chapters[2].start_secs >= 380 && chapters[2].start_secs <= 420);
        assert!(
            chapters[0].title.to_lowercase().contains("garlic")
                && chapters[0].title.to_lowercase().contains("olive"),
            "seg 0 title={}",
            chapters[0].title
        );
        assert!(
            chapters[1].title.to_lowercase().contains("tomatoes")
                && chapters[1].title.to_lowercase().contains("basil"),
            "seg 1 title={}",
            chapters[1].title
        );
        assert!(
            chapters[2].title.to_lowercase().contains("pasta")
                && chapters[2].title.to_lowercase().contains("parmesan"),
            "seg 2 title={}",
            chapters[2].title
        );
        // Global terms shared across all segments ("kitchen", "spoon", "minute") must not dominate.
        for ch in &chapters {
            let low = ch.title.to_lowercase();
            assert!(!low.contains("kitchen"), "global term leaked: {}", ch.title);
            assert!(!low.contains("minute"), "global term leaked: {}", ch.title);
        }

        // Videos under 6 minutes (360s) must not generate auto-chapters.
        assert!(generate_tfidf_auto_chapters(&cues, 359).is_empty());
    }

    #[test]
    fn find_moment_works_across_en_he_ru_highlights_chapters_and_cues() {
        let chapters = vec![
            YouTubeChapter {
                start_secs: 0,
                title: "Intro".into(),
            },
            YouTubeChapter {
                start_secs: 95,
                title: "הכנת רוטב עגבניות".into(),
            },
            YouTubeChapter {
                start_secs: 240,
                title: "Plating & Parmesan".into(),
            },
        ];
        let cues = vec![
            YouTubeCaptionCue {
                start_ms: 42_000,
                end_ms: 46_000,
                text: "Now sauté the minced garlic slowly".into(),
            },
            YouTubeCaptionCue {
                start_ms: 150_000,
                end_ms: 155_000,
                text: "добавляем свежий базилик и чеснок".into(),
            },
        ];

        // Highlight intent in EN, HE, RU.
        for q in ["jump to the best part", "החלק הטוב", "покажи лучший момент"] {
            let hit = find_moment_in_chapters_or_cues(q, &chapters, &cues, Some(188));
            assert_eq!(hit, Some((188, "Highlight".to_string())), "query={q}");
        }
        // Chapter hit (Hebrew).
        let he_chap = find_moment_in_chapters_or_cues("עגבניות", &chapters, &cues, Some(188));
        assert_eq!(he_chap.map(|(s, _)| s), Some(95));

        // Cue hit (English).
        let en_cue = find_moment_in_chapters_or_cues("where he adds garlic", &chapters, &cues, None);
        assert_eq!(en_cue.map(|(s, _)| s), Some(42));

        // Cue hit (Russian).
        let ru_cue = find_moment_in_chapters_or_cues("базилик", &chapters, &cues, None);
        assert_eq!(ru_cue.map(|(s, _)| s), Some(150));

        // Miss.
        assert_eq!(
            find_moment_in_chapters_or_cues("quantum mechanics", &chapters, &cues, Some(188)),
            None
        );
    }

    #[test]
    fn sponsorblock_prefix_filtering_dearrow_and_vtt_url_security() {
        let vid = "dQw4w9WgXcQ";
        let prefix = sponsorblock_hash_prefix(vid);
        assert_eq!(prefix.len(), 4);
        assert!(prefix.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));

        let sb_payload = serde_json::json!([
            {
                "videoID": "otherVid123",
                "segments": [
                    { "category": "sponsor", "actionType": "skip", "segment": [1.0, 30.0] }
                ]
            },
            {
                "videoID": vid,
                "segments": [
                    { "category": "sponsor", "actionType": "skip", "segment": [45.2, 92.8] },
                    { "category": "intro", "actionType": "skip", "segment": [0.0, 12.1] },
                    { "category": "poi_highlight", "actionType": "poi", "segment": [180.6, 180.6] },
                    { "category": "sponsor", "actionType": "mute", "segment": [100.0, 120.0] }
                ]
            }
        ]);
        let parsed = parse_sponsorblock_response(&sb_payload, vid);
        assert_eq!(parsed.highlight_secs, Some(181));
        assert_eq!(parsed.skip_segments.len(), 2);
        assert_eq!(
            parsed.skip_segments[0],
            SponsorSkipSegment {
                start_secs: 0,
                end_secs: 13,
                category: "intro".into(),
            }
        );
        assert_eq!(
            parsed.skip_segments[1],
            SponsorSkipSegment {
                start_secs: 45,
                end_secs: 93,
                category: "sponsor".into(),
            }
        );

        let dearrow_payload = serde_json::json!({
            "dQw4w9WgXcQ": {
                "titles": [
                    { "title": "Casual Joke Title", "votes": 99, "casualMode": true, "locked": false },
                    { "title": "Downvoted Title", "votes": -3, "casualMode": false, "locked": false },
                    { "title": ">NASA Launches Rocket https://evil.example/a?token=secret", "votes": 7, "casualMode": false, "locked": false }
                ]
            }
        });
        assert_eq!(
            parse_dearrow_response(&dearrow_payload, vid).as_deref(),
            Some("NASA Launches Rocket")
        );

        // VTT URL validation: strict tlang + host allowlist + HttpsOnly in prod.
        assert!(build_validated_vtt_url(
            "https://www.youtube.com/api/timedtext?v=dQw4w9WgXcQ&lang=en",
            Some("he"),
            false
        )
        .is_ok());
        assert!(build_validated_vtt_url(
            "https://www.youtube.com/api/timedtext?v=dQw4w9WgXcQ&lang=en",
            Some("he&evil=1"),
            false
        )
        .is_err());
        assert!(build_validated_vtt_url(
            "https://www.youtube.com/api/timedtext?v=dQw4w9WgXcQ&lang=en",
            Some("HE"),
            false
        )
        .is_err());
        assert!(build_validated_vtt_url(
            "https://evil.example/api/timedtext?v=dQw4w9WgXcQ",
            None,
            false
        )
        .is_err());
        assert!(build_validated_vtt_url(
            "http://www.youtube.com/api/timedtext?v=dQw4w9WgXcQ",
            None,
            false
        )
        .is_err());
        assert!(build_validated_vtt_url(
            "http://127.0.0.1:8080/api/timedtext?v=dQw4w9WgXcQ",
            None,
            false
        )
        .is_err());
        let ok_loopback = build_validated_vtt_url(
            "http://127.0.0.1:8080/api/timedtext?v=dQw4w9WgXcQ",
            Some("ru"),
            true,
        )
        .unwrap();
        assert!(ok_loopback.as_str().contains("fmt=vtt"));
        assert!(ok_loopback.as_str().contains("tlang=ru"));
    }

    #[test]
    fn next_extracts_chapter_renderers_and_heatmap_peak() {
        let payload = serde_json::json!({
            "playerOverlays": {
                "playerOverlayRenderer": {
                    "decoratedPlayerBarRenderer": {
                        "decoratedPlayerBarRenderer": {
                            "playerBar": {
                                "multiMarkersPlayerBarRenderer": {
                                    "markersMap": [
                                        {
                                            "key": "DESCRIPTION_CHAPTERS",
                                            "value": {
                                                "chapters": [
                                                    { "chapterRenderer": { "title": { "simpleText": "Start" }, "timeRangeStartMillis": 0 } },
                                                    { "chapterRenderer": { "title": { "runs": [{ "text": "Main Chorus" }] }, "timeRangeStartMillis": 75000 } }
                                                ]
                                            }
                                        },
                                        {
                                            "key": "HEATSEEKER",
                                            "value": {
                                                "heatmap": {
                                                    "heatmapRenderer": {
                                                        "heatMarkers": [
                                                            { "heatMarkerRenderer": { "timeRangeStartMillis": 10000, "heatMarkerIntensityScoreNormalized": 0.2 } },
                                                            { "heatMarkerRenderer": { "timeRangeStartMillis": 142000, "heatMarkerIntensityScoreNormalized": 1.0 } },
                                                            { "heatMarkerRenderer": { "timeRangeStartMillis": 210000, "heatMarkerIntensityScoreNormalized": 0.6 } }
                                                        ]
                                                    }
                                                }
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }
                }
            }
        });

        let (chapters, peak) = extract_next_chapters_and_highlight(&payload, 300);
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0], YouTubeChapter { start_secs: 0, title: "Start".into() });
        assert_eq!(chapters[1], YouTubeChapter { start_secs: 75, title: "Main Chorus".into() });
        assert_eq!(peak, Some(142));
    }

    #[tokio::test]
    async fn loopback_sponsorblock_dearrow_and_vtt_fetch_fail_open_on_redirect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let vid = "dQw4w9WgXcQ";
        let prefix = sponsorblock_hash_prefix(vid);
        let prefix_clone = prefix.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let prefix_req = prefix_clone.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let skip_path = format!("GET /api/skipSegments/{prefix_req}");
                    let brand_path = format!("GET /api/branding/{prefix_req}");
                    let reply = if first.starts_with(&skip_path) {
                        let body = serde_json::json!([
                            {
                                "videoID": "wrongVid123",
                                "segments": [{ "category": "sponsor", "actionType": "skip", "segment": [1.0, 20.0] }]
                            },
                            {
                                "videoID": "dQw4w9WgXcQ",
                                "segments": [
                                    { "category": "sponsor", "actionType": "skip", "segment": [30.0, 60.0] },
                                    { "category": "poi_highlight", "actionType": "poi", "segment": [125.2, 125.2] }
                                ]
                            }
                        ])
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else if first.starts_with(&brand_path) {
                        let body = serde_json::json!({
                            "dQw4w9WgXcQ": {
                                "titles": [
                                    { "title": "Clean Descriptive Song Title", "votes": 12, "casualMode": false, "locked": false }
                                ]
                            }
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else if first.starts_with("GET /api/timedtext") && first.contains("fmt=vtt") && first.contains("tlang=he") {
                        let body = "WEBVTT\n\n00:00:01.000 --> 00:00:04.000\nשלום עולם\n";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/vtt\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    } else if first.starts_with("GET /redirect") {
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    };
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });

        crate::voice::ensure_rustls_crypto_provider();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        let sb = fetch_sponsorblock_segments(&client, &base_url, vid).await;
        assert_eq!(sb.highlight_secs, Some(125));
        assert_eq!(sb.skip_segments.len(), 1);
        assert_eq!(sb.skip_segments[0].start_secs, 30);
        assert_eq!(sb.skip_segments[0].end_secs, 60);

        let title = fetch_dearrow_title(&client, &base_url, vid).await;
        assert_eq!(title.as_deref(), Some("Clean Descriptive Song Title"));

        let track = YouTubeCaptionTrack {
            lang_code: "en".into(),
            name: "English".into(),
            base_url: format!("{base_url}/api/timedtext?v={vid}&lang=en"),
            is_auto: false,
        };
        let cues = fetch_vtt_captions(&client, &track, Some("he"), true).await;
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "שלום עולם");

        // Redirect must fail-open cleanly (never follow redirects).
        let redirect_track = YouTubeCaptionTrack {
            lang_code: "en".into(),
            name: "English".into(),
            base_url: format!("{base_url}/redirect"),
            is_auto: false,
        };
        assert!(fetch_vtt_captions(&client, &redirect_track, None, true).await.is_empty());
    }
}
