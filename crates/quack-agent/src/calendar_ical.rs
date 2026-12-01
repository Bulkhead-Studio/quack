// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Optional Read-Only Private Calendar iCal (`.ics`) adapter (`calendar.next`).
//!
//! Pure-Rust RFC 5545 parser supporting:
//! - CRLF/LF line unfolding (continuation lines starting with space or tab)
//! - `BEGIN:VEVENT`..`END:VEVENT` extraction
//! - `SUMMARY`, `DTSTART`, `DTEND` (`VALUE=DATE` all-day, UTC `YYYYMMDDTHHMMSSZ`, `TZID=...`)
//! - Concise Clock glance formatting (`NextCalendarEvent`)
//! - Optional bounded HTTP `.ics` fetch (hidden cleanly returning `None` when unlinked or unreachable)
//! - Secret private `.ics` URL is never logged or exposed in `Debug`.

use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Datelike, Duration as ChronoDuration, FixedOffset, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};

use crate::policy::sanitize_text;
use crate::voice::ensure_rustls_crypto_provider;

pub const DEFAULT_ICAL_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_ICAL_BODY_BYTES: usize = 2 * 1024 * 1024; // 2 MiB safety cap

/// One parsed RFC 5545 VEVENT.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarEvent {
    pub summary: String,
    pub starts_at_unix: i64,
    pub ends_at_unix: Option<i64>,
    pub all_day: bool,
    pub tzid: Option<String>,
    /// Local display offset in seconds (0 for UTC/all-day).
    pub display_offset_secs: i32,
}

/// Compact next-event Clock glance returned by `calendar.next` and surfaced in `device.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextCalendarEvent {
    pub title: String,
    pub when_label: String,
    pub all_day: bool,
    pub starts_at_unix: i64,
}

/// Unfold RFC 5545 folded lines (`CRLF` or `LF` followed by a single space or horizontal tab).
pub fn unfold_ics_lines(ics_text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw_line in ics_text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(cont) = line.strip_prefix(' ').or_else(|| line.strip_prefix('\t')) {
            if let Some(prev) = lines.last_mut() {
                prev.push_str(cont);
            } else {
                lines.push(cont.to_string());
            }
        } else {
            lines.push(line.to_string());
        }
    }
    lines
}

/// Parse RFC 5545 `.ics` text into sorted `CalendarEvent` entries.
pub fn parse_ics(ics_text: &str) -> Vec<CalendarEvent> {
    let lines = unfold_ics_lines(ics_text);
    let mut events = Vec::new();

    let mut in_vevent = false;
    let mut summary: Option<String> = None;
    let mut dtstart: Option<(i64, bool, Option<String>, i32)> = None;
    let mut dtend: Option<i64> = None;

    for line in lines {
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("BEGIN:VEVENT") {
            in_vevent = true;
            summary = None;
            dtstart = None;
            dtend = None;
            continue;
        }
        if trimmed.eq_ignore_ascii_case("END:VEVENT") {
            if in_vevent
                && let Some((start_unix, all_day, tzid, offset_secs)) = dtstart.take()
            {
                let title = summary
                    .take()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "Calendar event".to_string());
                let end_unix = dtend.take().or_else(|| {
                    if all_day {
                        Some(start_unix + 86_400)
                    } else {
                        None
                    }
                });
                events.push(CalendarEvent {
                    summary: title,
                    starts_at_unix: start_unix,
                    ends_at_unix: end_unix,
                    all_day,
                    tzid,
                    display_offset_secs: offset_secs,
                });
            }
            in_vevent = false;
            continue;
        }
        if !in_vevent {
            continue;
        }

        let Some((prop_and_params, value)) = line.split_once(':') else {
            continue;
        };
        let mut parts = prop_and_params.split(';');
        let prop_name = parts.next().unwrap_or("").trim().to_ascii_uppercase();
        let params: Vec<&str> = parts.collect();

        match prop_name.as_str() {
            "SUMMARY" => {
                let unescaped = unescape_ics_text(value.trim());
                summary = Some(sanitize_text(&unescaped, 160));
            }
            "DTSTART" => {
                if let Some(parsed) = parse_ics_datetime(&params, value.trim()) {
                    dtstart = Some(parsed);
                }
            }
            "DTEND" => {
                if let Some((end_unix, _, _, _)) = parse_ics_datetime(&params, value.trim()) {
                    dtend = Some(end_unix);
                }
            }
            _ => {}
        }
    }

    events.sort_by_key(|e| e.starts_at_unix);
    events
}

fn unescape_ics_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') | Some('N') => out.push(' '),
                Some(',') => out.push(','),
                Some(';') => out.push(';'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push(other);
                }
                None => {}
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Parse DTSTART/DTEND into `(unix_secs, all_day, tzid, display_offset_secs)`.
fn parse_ics_datetime(params: &[&str], value: &str) -> Option<(i64, bool, Option<String>, i32)> {
    let mut is_value_date = false;
    let mut tzid: Option<String> = None;

    for param in params {
        if let Some((k, v)) = param.split_once('=') {
            let key = k.trim().to_ascii_uppercase();
            let val = v.trim().trim_matches('"');
            if key == "VALUE" && val.eq_ignore_ascii_case("DATE") {
                is_value_date = true;
            } else if key == "TZID" && !val.is_empty() {
                tzid = Some(val.to_string());
            }
        }
    }

    // 1. All-day `YYYYMMDD`
    if is_value_date || (value.len() == 8 && value.chars().all(|c| c.is_ascii_digit())) {
        let date = NaiveDate::parse_from_str(value, "%Y%m%d").ok()?;
        let dt = date.and_hms_opt(0, 0, 0)?;
        let utc = DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc);
        return Some((utc.timestamp(), true, tzid, 0));
    }

    // 2. UTC `YYYYMMDDTHHMMSSZ`
    if let Some(stripped) = value.strip_suffix('Z') {
        let naive = NaiveDateTime::parse_from_str(stripped, "%Y%m%dT%H%M%S").ok()?;
        let utc = DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc);
        return Some((utc.timestamp(), false, Some("UTC".to_string()), 0));
    }

    // 3. Local / TZID `YYYYMMDDTHHMMSS`
    let naive = NaiveDateTime::parse_from_str(value, "%Y%m%dT%H%M%S").ok()?;
    let offset_secs = tzid
        .as_deref()
        .map(|tz| tzid_offset_secs(tz, naive.date()))
        .unwrap_or(0);
    let offset = FixedOffset::east_opt(offset_secs)?;
    let local_dt = offset.from_local_datetime(&naive).single()?;
    Some((local_dt.with_timezone(&Utc).timestamp(), false, tzid, offset_secs))
}

/// Deterministic IANA / common TZID offset resolver (keeps crate pure-Rust with zero extra deps).
fn tzid_offset_secs(tzid: &str, date: NaiveDate) -> i32 {
    let month = date.month();
    let northern_dst = (4..=10).contains(&month);
    match tzid.trim() {
        "UTC" | "Etc/UTC" | "GMT" => 0,
        "Asia/Jerusalem" | "Asia/Tel_Aviv" | "Israel" => {
            if northern_dst {
                3 * 3600
            } else {
                2 * 3600
            }
        }
        "Europe/London" => {
            if northern_dst {
                3600
            } else {
                0
            }
        }
        "Europe/Berlin" | "Europe/Paris" | "Europe/Amsterdam" | "Europe/Rome" | "CET" => {
            if northern_dst {
                2 * 3600
            } else {
                3600
            }
        }
        "Europe/Moscow" => 3 * 3600,
        "America/New_York" | "US/Eastern" => {
            if northern_dst {
                -4 * 3600
            } else {
                -5 * 3600
            }
        }
        "America/Chicago" | "US/Central" => {
            if northern_dst {
                -5 * 3600
            } else {
                -6 * 3600
            }
        }
        "America/Los_Angeles" | "US/Pacific" => {
            if northern_dst {
                -7 * 3600
            } else {
                -8 * 3600
            }
        }
        _ => 0,
    }
}

/// Select the next upcoming (or active today all-day) event and format a concise Clock glance.
pub fn next_event(events: &[CalendarEvent], now_utc: DateTime<Utc>) -> Option<NextCalendarEvent> {
    let now_ts = now_utc.timestamp();
    let candidate = events
        .iter()
        .filter(|ev| {
            if ev.all_day {
                let end_ts = ev.ends_at_unix.unwrap_or(ev.starts_at_unix + 86_400);
                end_ts > now_ts
            } else {
                ev.starts_at_unix >= now_ts
            }
        })
        .min_by_key(|ev| ev.starts_at_unix)?;

    let when_label = format_when_label(candidate, now_utc);
    Some(NextCalendarEvent {
        title: candidate.summary.clone(),
        when_label,
        all_day: candidate.all_day,
        starts_at_unix: candidate.starts_at_unix,
    })
}

fn format_when_label(ev: &CalendarEvent, now_utc: DateTime<Utc>) -> String {
    let offset = FixedOffset::east_opt(ev.display_offset_secs)
        .unwrap_or_else(|| FixedOffset::east_opt(0).unwrap());
    let start_local = DateTime::<Utc>::from_timestamp(ev.starts_at_unix, 0)
        .unwrap_or(now_utc)
        .with_timezone(&offset);
    let now_local = now_utc.with_timezone(&offset);

    let today = now_local.date_naive();
    let tomorrow = today + ChronoDuration::days(1);
    let ev_date = start_local.date_naive();

    let day_prefix = if ev_date <= today && ev.all_day {
        "Today".to_string()
    } else if ev_date == today {
        "Today".to_string()
    } else if ev_date == tomorrow {
        "Tomorrow".to_string()
    } else {
        start_local.format("%a %d %b").to_string()
    };

    if ev.all_day {
        format!("{day_prefix} · All day")
    } else {
        format!(
            "{day_prefix} {:02}:{:02}",
            start_local.hour(),
            start_local.minute()
        )
    }
}

/// Optional read-only private iCal Calendar service.
/// Cleanly reports `linked() == false` and returns `None` when unconfigured or unreachable.
pub struct CalendarService {
    feed_url: Option<String>,
    http: reqwest::Client,
    cached_events: Mutex<Vec<CalendarEvent>>,
    linked: bool,
}

impl fmt::Debug for CalendarService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CalendarService")
            .field("linked", &self.linked)
            .field("feed_url", &self.feed_url.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

fn build_ical_http_client(timeout: Duration) -> Result<reqwest::Client, String> {
    ensure_rustls_crypto_provider();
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
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(policy)
        .build()
        .map_err(|e| format!("init calendar http client: {e}"))
}

impl CalendarService {
    /// Unlinked calendar service (hidden cleanly in Clock, status, and prompt).
    pub fn unlinked() -> Self {
        let http = build_ical_http_client(DEFAULT_ICAL_TIMEOUT).expect("calendar http client");
        Self {
            feed_url: None,
            http,
            cached_events: Mutex::new(Vec::new()),
            linked: false,
        }
    }

    /// Linked read-only service backed by a private `.ics` HTTP(S) URL.
    pub fn from_feed_url(url: impl Into<String>, timeout: Option<Duration>) -> Result<Self, String> {
        let url = url.into().trim().to_string();
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err("Calendar iCal feed URL must start with http:// or https://".into());
        }
        let http = build_ical_http_client(timeout.unwrap_or(DEFAULT_ICAL_TIMEOUT))?;
        Ok(Self {
            feed_url: Some(url),
            http,
            cached_events: Mutex::new(Vec::new()),
            linked: true,
        })
    }

    /// Linked read-only service seeded directly from static `.ics` text (for offline/unit tests).
    pub fn from_static_ics(ics_text: &str) -> Self {
        let svc = Self::unlinked();
        let events = parse_ics(ics_text);
        Self {
            feed_url: None,
            http: svc.http,
            cached_events: Mutex::new(events),
            linked: true,
        }
    }

    pub fn is_linked(&self) -> bool {
        self.linked
    }

    /// Fetch and refresh events from the configured `.ics` URL (bounded timeout & 2 MiB body cap).
    /// Returns `Ok(None)` cleanly if unlinked or unreachable so the Clock never breaks.
    pub async fn refresh_and_next(&self, now_utc: DateTime<Utc>) -> Option<NextCalendarEvent> {
        if !self.linked {
            return None;
        }
        if let Some(ref url) = self.feed_url
            && let Ok(events) = self.fetch_feed(url).await
        {
            *self.cached_events.lock().unwrap() = events;
        }
        let guard = self.cached_events.lock().unwrap();
        next_event(&guard, now_utc)
    }

    /// Synchronous read from the cached parsed events (used by `device.status` / `prompt_preview`).
    /// Returns `None` cleanly when unlinked.
    pub fn cached_next(&self, now_utc: DateTime<Utc>) -> Option<NextCalendarEvent> {
        if !self.linked {
            return None;
        }
        let guard = self.cached_events.lock().unwrap();
        next_event(&guard, now_utc)
    }

    /// Synchronous read from the cached parsed events relative to `Utc::now()`.
    pub fn cached_next_now(&self) -> Option<NextCalendarEvent> {
        self.cached_next(Utc::now())
    }

    async fn fetch_feed(&self, url: &str) -> Result<Vec<CalendarEvent>, String> {
        let mut resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| format!("ical fetch error: {}", e.without_url()))?;
        if !resp.status().is_success() {
            return Err(format!("ical HTTP {}", resp.status()));
        }
        if let Some(len) = resp.content_length()
            && len as usize > MAX_ICAL_BODY_BYTES
        {
            return Err("ical response exceeds 2 MiB cap".into());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("ical body read error: {}", e.without_url()))?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_ICAL_BODY_BYTES {
                return Err("ical body exceeds 2 MiB cap".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&bytes);
        Ok(parse_ics(&text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_day_utc_tzid_folded_lines_and_skips_past_events() {
        let ics = concat!(
            "BEGIN:VCALENDAR\r\n",
            "VERSION:2.0\r\n",
            "BEGIN:VEVENT\r\n",
            "SUMMARY:Past Dentist Appointment\r\n",
            "DTSTART:20261124T080000Z\r\n",
            "DTEND:20261124T090000Z\r\n",
            "END:VEVENT\r\n",
            "BEGIN:VEVENT\r\n",
            "SUMMARY:Family Dinner at\r\n",
            "  Grandma\\, Kitchen\r\n",
            "DTSTART;TZID=Asia/Jerusalem:20261125T193000\r\n",
            "DTEND;TZID=Asia/Jerusalem:20261125T210000\r\n",
            "END:VEVENT\r\n",
            "BEGIN:VEVENT\r\n",
            "SUMMARY:School Holiday\r\n",
            "DTSTART;VALUE=DATE:20261126\r\n",
            "DTEND;VALUE=DATE:20261127\r\n",
            "END:VEVENT\r\n",
            "BEGIN:VEVENT\r\n",
            "SUMMARY:Morning Standup\r\n",
            "DTSTART:20261125T090000Z\r\n",
            "DTEND:20261125T093000Z\r\n",
            "END:VEVENT\r\n",
            "END:VCALENDAR\r\n"
        );

        let events = parse_ics(ics);
        assert_eq!(events.len(), 4);

        // At 2026-11-25 08:00Z -> skips Past Dentist, picks Morning Standup (09:00Z).
        let now1 = DateTime::parse_from_rfc3339("2026-11-25T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let n1 = next_event(&events, now1).unwrap();
        assert_eq!(n1.title, "Morning Standup");
        assert!(!n1.all_day);
        assert_eq!(n1.when_label, "Today 09:00");

        // At 2026-11-25 10:00Z -> picks folded TZID event `Family Dinner at Grandma, Kitchen` (19:30 Asia/Jerusalem = 17:30Z).
        let now2 = DateTime::parse_from_rfc3339("2026-11-25T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let n2 = next_event(&events, now2).unwrap();
        assert_eq!(n2.title, "Family Dinner at Grandma, Kitchen");
        assert!(!n2.all_day);
        assert_eq!(n2.when_label, "Today 19:30");

        // At 2026-11-25 22:00Z -> picks all-day `School Holiday` tomorrow.
        let now3 = DateTime::parse_from_rfc3339("2026-11-25T22:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let n3 = next_event(&events, now3).unwrap();
        assert_eq!(n3.title, "School Holiday");
        assert!(n3.all_day);
        assert_eq!(n3.when_label, "Tomorrow · All day");

        // At 2026-11-26 12:00Z -> still active all-day today!
        let now4 = DateTime::parse_from_rfc3339("2026-11-26T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let n4 = next_event(&events, now4).unwrap();
        assert_eq!(n4.title, "School Holiday");
        assert_eq!(n4.when_label, "Today · All day");

        // After all events -> None.
        let now5 = DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(next_event(&events, now5).is_none());
    }

    #[tokio::test]
    async fn unlinked_calendar_is_cleanly_hidden_and_url_is_redacted() {
        let unlinked = CalendarService::unlinked();
        assert!(!unlinked.is_linked());
        assert!(unlinked.refresh_and_next(Utc::now()).await.is_none());
        assert!(unlinked.cached_next(Utc::now()).is_none());

        let linked = CalendarService::from_feed_url(
            "https://cal.example/private-secret-token-999/basic.ics",
            None,
        )
        .unwrap();
        let dbg = format!("{linked:?}");
        assert!(!dbg.contains("private-secret-token-999"));
        assert!(dbg.contains("<redacted>"));

        // Fetch error redacts private feed URL.
        let bad = CalendarService::from_feed_url(
            "http://127.0.0.1:1/private-secret-token-999/basic.ics",
            Some(Duration::from_secs(1)),
        )
        .unwrap();
        let err = bad
            .fetch_feed("http://127.0.0.1:1/private-secret-token-999/basic.ics")
            .await
            .unwrap_err();
        assert!(!err.contains("private-secret-token-999"), "{err}");
    }
}
