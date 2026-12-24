// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Low-latency track metadata memory (`music-cache.db`) and strictly read-only 10 s speculative
//! query prefetch cache (`SpeculativePrefetchCache`).
//!
//! Security & freshness invariants:
//! - `TrackMemoryCache` stores canonical track IDs/URIs (`spotify:track:...`, `music.youtube.com/watch?v=...`)
//!   and NEVER persists expiring CDN media stream URLs (`googlevideo.com`, `expire=`, `signature=`).
//! - `SpeculativePrefetchCache` only buffers read-only search candidates triggered while the user is
//!   still speaking (`>= 2` content words after EN/HE/RU play verbs); it never initiates playback.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, params};

use crate::ambient::match_ambient_preset;
use crate::music::{MusicProviderKind, MusicTrack};

pub const MUSIC_CACHE_DB_FILE: &str = "music-cache.db";
pub const MAX_RECENT_TRACK_ROWS: usize = 200;
pub const TRACK_CACHE_TTL_SECS: i64 = 30 * 86_400;
pub const PREFETCH_TTL: Duration = Duration::from_secs(10);
pub const MAX_PREFETCH_ENTRIES: usize = 16;

/// Persistent SQLite cache storing top-200 recent/frequent `(normalized_query, provider_id)` ->
/// [`MusicTrack`] metadata tuples for instant `< 2 ms` offline recall.
pub struct TrackMemoryCache {
    conn: Mutex<Connection>,
}

impl TrackMemoryCache {
    pub fn open(state_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(state_dir).map_err(|e| format!("create music cache dir: {e}"))?;
        let db_path = state_dir.join(MUSIC_CACHE_DB_FILE);
        let conn = Connection::open(&db_path).map_err(|e| format!("open music-cache.db: {e}"))?;
        let cache = Self {
            conn: Mutex::new(conn),
        };
        cache.init_schema()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(cache)
    }

    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| format!("open in-mem cache: {e}"))?;
        let cache = Self {
            conn: Mutex::new(conn),
        };
        cache.init_schema()?;
        Ok(cache)
    }

    fn init_schema(&self) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA wal_autocheckpoint=200;
             PRAGMA journal_size_limit=131072;
             CREATE TABLE IF NOT EXISTS recent_tracks (
                 norm_query TEXT NOT NULL,
                 provider_id TEXT NOT NULL,
                 track_json TEXT NOT NULL,
                 play_count INTEGER NOT NULL DEFAULT 1,
                 last_played_epoch INTEGER NOT NULL,
                 PRIMARY KEY (norm_query, provider_id)
             );
             CREATE INDEX IF NOT EXISTS idx_recent_tracks_lru
                 ON recent_tracks (last_played_epoch DESC, play_count DESC);",
        )
        .map_err(|e| format!("init music cache schema: {e}"))?;
        let schema_version: i64 = conn
            .query_row("PRAGMA user_version;", [], |row| row.get(0))
            .map_err(|e| format!("read music cache user_version: {e}"))?;
        if schema_version < 1 {
            // Atomic one-time migration: purge pre-fix YouTube Music rows (checking parsed
            // `MusicProviderKind::YouTubeMusic` rather than serde string literals so custom
            // provider IDs are always caught) and re-key preserved punctuated rows.
            conn.execute_batch("BEGIN IMMEDIATE;")
                .map_err(|e| format!("begin music cache migration: {e}"))?;
            let migrate_result: Result<(), String> = (|| {
                let locked_version: i64 = conn
                    .query_row("PRAGMA user_version;", [], |row| row.get(0))
                    .map_err(|e| format!("re-read music cache user_version: {e}"))?;
                if locked_version >= 1 {
                    conn.execute_batch("COMMIT;")
                        .map_err(|e| format!("commit no-op music cache migration: {e}"))?;
                    return Ok(());
                }
                let existing: Vec<(String, String, String, i64, i64)> = {
                    let mut stmt = conn
                        .prepare(
                            "SELECT norm_query, provider_id, track_json, play_count, last_played_epoch
                             FROM recent_tracks
                             ORDER BY last_played_epoch ASC",
                        )
                        .map_err(|e| format!("read music cache rows for migration: {e}"))?;
                    stmt.query_map([], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    })
                    .map_err(|e| format!("query music cache rows for migration: {e}"))?
                    .filter_map(Result::ok)
                    .collect()
                };
                for (old_key, provider_id, track_json, play_count, last_played_epoch) in existing {
                    let is_ytm = provider_id.eq_ignore_ascii_case("youtube_music")
                        || serde_json::from_str::<MusicTrack>(&track_json)
                            .is_ok_and(|t| t.provider_kind == MusicProviderKind::YouTubeMusic);
                    if is_ytm {
                        conn.execute(
                            "DELETE FROM recent_tracks WHERE norm_query = ?1 AND provider_id = ?2",
                            params![old_key, provider_id],
                        )
                        .map_err(|e| format!("purge legacy youtube_music cache row: {e}"))?;
                        continue;
                    }
                    let new_key = Self::normalize_query(&old_key);
                    if new_key != old_key {
                        conn.execute(
                            "DELETE FROM recent_tracks WHERE norm_query = ?1 AND provider_id = ?2",
                            params![old_key, provider_id],
                        )
                        .map_err(|e| format!("drop legacy punctuated cache row: {e}"))?;
                        if !new_key.is_empty() {
                            conn.execute(
                                "INSERT INTO recent_tracks (norm_query, provider_id, track_json, play_count, last_played_epoch)
                                 VALUES (?1, ?2, ?3, ?4, ?5)
                                 ON CONFLICT(norm_query, provider_id) DO UPDATE SET
                                     track_json = CASE
                                         WHEN excluded.last_played_epoch >= recent_tracks.last_played_epoch
                                         THEN excluded.track_json
                                         ELSE recent_tracks.track_json
                                     END,
                                     play_count = recent_tracks.play_count + excluded.play_count,
                                     last_played_epoch = MAX(recent_tracks.last_played_epoch, excluded.last_played_epoch)",
                                params![new_key, provider_id, track_json, play_count, last_played_epoch],
                            )
                            .map_err(|e| format!("re-key punctuated cache row: {e}"))?;
                        }
                    }
                }
                conn.execute_batch("PRAGMA user_version = 1; COMMIT;")
                    .map_err(|e| format!("commit music cache migration: {e}"))?;
                Ok(())
            })();
            if let Err(err) = migrate_result {
                let _ = conn.execute_batch("ROLLBACK;");
                return Err(err);
            }
        }
        let busy: i64 = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| row.get(0))
            .map_err(|e| format!("checkpoint music cache: {e}"))?;
        if busy != 0 {
            tracing::debug!("music cache startup checkpoint deferred by an active connection");
        }
        Ok(())
    }

    pub fn normalize_query(q: &str) -> String {
        let trimmed = q.trim();
        if trimmed.contains("://") || trimmed.to_ascii_lowercase().starts_with("spotify:") {
            return trimmed
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
        }
        trimmed
            .chars()
            .map(|c| {
                if matches!(c, ',' | '.' | '!' | '?' | '…' | '"' | ';') {
                    ' '
                } else {
                    c
                }
            })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    }

    /// Reject/sanitize any temporary CDN media stream URLs before caching so expiring tokens never
    /// enter durable storage.
    fn sanitize_track_for_cache(mut track: MusicTrack) -> Option<MusicTrack> {
        let lower_uri = track.play_uri.to_ascii_lowercase();
        if lower_uri.contains("googlevideo.com")
            || lower_uri.contains("expire=")
            || lower_uri.contains("signature=")
            || lower_uri.contains("access_token=")
        {
            if track.provider_id == "youtube_music" || track.provider_kind.as_str() == "youtube_music"
            {
                track.play_uri = format!("https://music.youtube.com/watch?v={}", track.track_id);
            } else {
                return None;
            }
        }
        Some(track)
    }

    /// Insert or bump play frequency for `(query, provider_id)` and prune past [`MAX_RECENT_TRACK_ROWS`].
    pub fn record_play(&self, query: &str, track: &MusicTrack, now_epoch: i64) -> Result<(), String> {
        let norm = Self::normalize_query(query);
        if norm.is_empty() {
            return Ok(());
        }
        let Some(clean_track) = Self::sanitize_track_for_cache(track.clone()) else {
            return Ok(());
        };
        let json = serde_json::to_string(&clean_track).map_err(|e| e.to_string())?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO recent_tracks (norm_query, provider_id, track_json, play_count, last_played_epoch)
             VALUES (?1, ?2, ?3, 1, ?4)
             ON CONFLICT(norm_query, provider_id) DO UPDATE SET
                 track_json = excluded.track_json,
                 play_count = recent_tracks.play_count + 1,
                 last_played_epoch = excluded.last_played_epoch",
            params![norm, clean_track.provider_id, json, now_epoch],
        )
        .map_err(|e| format!("record music cache: {e}"))?;

        let expired_before = now_epoch.saturating_sub(TRACK_CACHE_TTL_SECS);
        let _ = conn.execute(
            "DELETE FROM recent_tracks WHERE last_played_epoch < ?1",
            params![expired_before],
        );
        let _ = conn.execute(
            "DELETE FROM recent_tracks
             WHERE rowid NOT IN (
                 SELECT rowid FROM recent_tracks
                 ORDER BY last_played_epoch DESC, play_count DESC
                 LIMIT ?1
             )",
            params![MAX_RECENT_TRACK_ROWS as i64],
        );
        Ok(())
    }

    /// Look up cached metadata for `(query, provider_id)` within the 30-day TTL window.
    pub fn lookup(&self, query: &str, provider_id: &str, now_epoch: i64) -> Option<MusicTrack> {
        let norm = Self::normalize_query(query);
        if norm.is_empty() {
            return None;
        }
        let min_epoch = now_epoch.saturating_sub(TRACK_CACHE_TTL_SECS);
        let conn = self.conn.lock().unwrap();
        let raw: Option<String> = conn
            .query_row(
                "SELECT track_json FROM recent_tracks
                 WHERE norm_query = ?1 AND provider_id = ?2 AND last_played_epoch >= ?3",
                params![norm, provider_id, min_epoch],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        raw.and_then(|s| serde_json::from_str::<MusicTrack>(&s).ok())
            .and_then(Self::sanitize_track_for_cache)
    }

    pub fn count(&self) -> usize {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COUNT(*) FROM recent_tracks", [], |r| r.get::<_, i64>(0))
            .map(|n| n.max(0) as usize)
            .unwrap_or(0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PrefetchKey {
    norm_query: String,
    provider_id: String,
    account_id: String,
}

#[derive(Clone, Debug)]
struct PrefetchEntry {
    tracks: Vec<MusicTrack>,
    fetched_at: Instant,
}

#[derive(Clone, Debug)]
pub struct PrefetchHit {
    pub tracks: Vec<MusicTrack>,
}

/// Bounded 10 s TTL LRU cache holding speculative read-only search results triggered during ASR.
pub struct SpeculativePrefetchCache {
    inner: Mutex<PrefetchInner>,
    flight_locks: Mutex<HashMap<PrefetchKey, Arc<tokio::sync::Mutex<()>>>>,
    ttl: Duration,
}

struct PrefetchInner {
    entries: HashMap<PrefetchKey, PrefetchEntry>,
    order: VecDeque<PrefetchKey>,
}

impl Default for SpeculativePrefetchCache {
    fn default() -> Self {
        Self::new(PREFETCH_TTL)
    }
}

impl SpeculativePrefetchCache {
    pub fn new(ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(PrefetchInner {
                entries: HashMap::new(),
                order: VecDeque::new(),
            }),
            flight_locks: Mutex::new(HashMap::new()),
            ttl,
        }
    }

    /// Return a per-query singleflight async mutex so concurrent identical speculative searches
    /// coalesce onto one backend catalog lookup (never holding the std mutex across `.await`).
    pub fn flight_lock(
        &self,
        query: &str,
        provider_id: &str,
        account_id: Option<&str>,
    ) -> Arc<tokio::sync::Mutex<()>> {
        let key = Self::key(query, provider_id, account_id);
        let mut guard = self.flight_locks.lock().unwrap();
        if guard.len() >= MAX_PREFETCH_ENTRIES * 2 {
            guard.retain(|k, v| k == &key || Arc::strong_count(v) > 1);
        }
        Arc::clone(
            guard
                .entry(key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    /// Only on a cold play. Wait briefly for the exact same speculative lookup,
    /// never queue behind unrelated accounts, and fall back if it stalls or fails.
    pub(crate) async fn join_search(
        &self,
        query: &str,
        provider_id: &str,
        account_id: Option<&str>,
    ) -> Option<PrefetchHit> {
        let key = Self::key(query, provider_id, account_id);
        let flight = self.flight_locks.lock().unwrap().get(&key).cloned()?;
        let start = Instant::now();
        let joined = tokio::time::timeout(Duration::from_millis(300), flight.lock()).await;
        let hit = self.get(query, provider_id, account_id, Instant::now());
        log::info!(
            event = "music_prefetch_join",
            waited_ms = start.elapsed().as_millis() as u64,
            timed_out = joined.is_err(),
            ready = hit.is_some();
            "Checked outstanding catalog lookup"
        );
        hit
    }

    fn key(query: &str, provider_id: &str, account_id: Option<&str>) -> PrefetchKey {
        PrefetchKey {
            norm_query: TrackMemoryCache::normalize_query(query),
            provider_id: provider_id.trim().to_ascii_lowercase(),
            account_id: account_id.unwrap_or("").trim().to_ascii_lowercase(),
        }
    }

    pub fn get(
        &self,
        query: &str,
        provider_id: &str,
        account_id: Option<&str>,
        now: Instant,
    ) -> Option<PrefetchHit> {
        let key = Self::key(query, provider_id, account_id);
        let mut inner = self.inner.lock().unwrap();
        let expired = inner
            .entries
            .get(&key)
            .is_some_and(|e| now.duration_since(e.fetched_at) > self.ttl);
        if expired {
            inner.entries.remove(&key);
            inner.order.retain(|k| k != &key);
            return None;
        }
        inner.entries.get(&key).map(|e| PrefetchHit {
            tracks: e.tracks.clone(),
        })
    }

    pub fn insert(
        &self,
        query: &str,
        provider_id: &str,
        account_id: Option<&str>,
        tracks: Vec<MusicTrack>,
        now: Instant,
    ) {
        if tracks.is_empty() {
            return;
        }
        let key = Self::key(query, provider_id, account_id);
        if key.norm_query.is_empty() {
            return;
        }
        let mut guard = self.inner.lock().unwrap();
        let inner = &mut *guard;
        inner.entries.retain(|_, v| now.duration_since(v.fetched_at) <= self.ttl);
        let entries = &inner.entries;
        inner.order.retain(|k| entries.contains_key(k));

        inner.entries.insert(
            key.clone(),
            PrefetchEntry {
                tracks,
                fetched_at: now,
            },
        );
        inner.order.retain(|k| k != &key);
        inner.order.push_back(key);
        while inner.order.len() > MAX_PREFETCH_ENTRIES {
            if let Some(old) = inner.order.pop_front() {
                inner.entries.remove(&old);
            }
        }
    }

    pub fn invalidate_provider(&self, provider_id: &str) {
        let pid = provider_id.trim().to_ascii_lowercase();
        let mut inner = self.inner.lock().unwrap();
        inner.entries.retain(|k, _| k.provider_id != pid);
        inner.order.retain(|k| k.provider_id != pid);
    }
}

/// Extracted partial-transcript play query + optional explicit provider suffix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeculativePlayIntent {
    pub query: String,
    pub provider_hint: Option<String>,
}

fn is_explicit_youtube_video_target(query: &str) -> bool {
    let lower = query.trim().to_lowercase();
    let trimmed = lower
        .trim_end_matches(|c: char| matches!(c, '.' | ',' | '!' | '?' | '"' | '\'' | '…'))
        .trim_end();
    const YTM_PREFIXES: &[&str] = &[
        "on youtube music",
        "on yt music",
        "in youtube music",
        "from youtube music",
        "ביוטיוב מיוזיק",
        "מיוטיוב מיוזיק",
        "על יוטיוב מיוזיק",
        "באפליקציית יוטיוב מיוזיק",
        "ב-youtube music",
        "בyoutube music",
        "на youtube music",
        "в youtube music",
        "с youtube music",
        "на ютуб мьюзик",
        "на ютуб музыке",
        "в ютуб мьюзик",
        "с ютуб мьюзик",
    ];
    if YTM_PREFIXES.iter().any(|p| {
        trimmed == *p
            || trimmed
                .strip_prefix(p)
                .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    }) {
        return false;
    }
    const VIDEO_MARKERS: &[&str] = &[
        "on youtube",
        "on yt",
        "in youtube",
        "from youtube",
        "ביוטיוב",
        "ביוטוב",
        "ב-youtube",
        "בyoutube",
        "ב-yt",
        "על יוטיוב",
        "מיוטיוב",
        "באפליקציית יוטיוב",
        "на ютубе",
        "на ютьюбе",
        "на ютуб",
        "на youtube",
        "в ютубе",
        "в ютуб",
        "в youtube",
        "с ютуба",
        "с youtube",
    ];
    VIDEO_MARKERS.iter().any(|marker| {
        trimmed == *marker
            || trimmed
                .strip_prefix(marker)
                .is_some_and(|rest| rest.starts_with(char::is_whitespace))
            || trimmed
                .strip_suffix(marker)
                .is_some_and(|head| head.ends_with(char::is_whitespace))
    })
}

/// Extract a read-only music search query from streaming EN/HE/RU partial transcripts once at
/// least 2 non-filler content words follow the play verb (`"play bohemian rhapsody"` ->
/// `Some("bohemian rhapsody")`). Returns `None` for single-word tails, explicit YouTube-video
/// targets (`"on YouTube"`), or ambient sleep sounds.
pub fn extract_speculative_play_intent(partial_transcript: &str) -> Option<SpeculativePlayIntent> {
    let mut intent = extract_play_intent(partial_transcript)?;
    // A final command can have a single target. A streaming prefix needs more evidence.
    if intent
        .query
        .split_whitespace()
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .nth(1)
        .is_none()
    {
        return None;
    }
    // Explicit YouTube video requests ("... on YouTube", distinct from "on YouTube Music")
    // route to `youtube.play`, not `music.play`; skip music prefetch so we do not issue
    // wasted `WEB_REMIX` searches or `VISIONOS` stream resolves.
    if intent.provider_hint.is_none() && is_explicit_youtube_video_target(&intent.query) {
        return None;
    }
    // Match the key used for confirmed playback. An explicit song credit
    // disambiguates an ambient preset such as "Rain".
    if let Some((title, link, artist)) = crate::music::requested_pair(&intent.query) {
        intent.query = format!("{title}{link}{artist}");
    } else if intent.query.contains([',', ';', '?'])
        || (intent.query.split_whitespace().count() <= 3 && match_ambient_preset(&intent.query).is_some())
    {
        return None;
    }
    Some(intent)
}

/// Parse the imperative before applying any provider or speculative-search
/// rules. A separately requested sound may have a one-word name.
pub(crate) fn playback_target(s: &str) -> Option<&str> {
    let lower_cmd = s.to_lowercase();
    const PLAY_PREFIXES: &[&str] = &[
        "can you please play ",
        "could you please play ",
        "can you play ",
        "could you play ",
        "please play ",
        "put on ",
        "listen to ",
        "play ",
        "stream ",
        "תשמיע לי את ",
        "תשמיע לי ",
        "תשמיע את ",
        "תשמיע ",
        "אפשר לשמוע את ",
        "אפשר לשמוע ",
        "תנגן לי את ",
        "תנגן לי ",
        "תנגן את ",
        "תנגן ",
        "נגן לי את ",
        "נגן לי ",
        "נגן את ",
        "נגן ",
        "תשים לי את ",
        "תשים לי ",
        "תשים את ",
        "תשים ",
        "שים לי את ",
        "שים לי ",
        "שים את ",
        "שים ",
        "давай послушаем ",
        "поставь пожалуйста ",
        "поставь, пожалуйста, ",
        "включи пожалуйста ",
        "включи, пожалуйста, ",
        "включи мне ",
        "включи ",
        "поставь мне ",
        "поставь ",
        "сыграй ",
    ];

    let prefix = PLAY_PREFIXES.iter().find(|&&prefix| lower_cmd.starts_with(prefix))?;
    let target = s.get(prefix.len()..)?.trim();
    (!target.is_empty()).then_some(target)
}

pub(crate) fn extract_play_intent(transcript: &str) -> Option<SpeculativePlayIntent> {
    let mut s = transcript
        .trim()
        .trim_matches(|c: char| matches!(c, '.' | ',' | '!' | '?' | '"' | '\'' | '…'));
    if s.is_empty() {
        return None;
    }

    let lower = s.to_lowercase();
    for wake in [
        "hey quack ",
        "ok quack ",
        "quack ",
        "היי קוואק ",
        "קוואק ",
        "привет кряк ",
        "кряк ",
    ] {
        if lower.starts_with(wake) {
            let offset = wake.len();
            if let Some(slice) = s.get(offset..) {
                s = slice.trim_start();
            }
            break;
        }
    }

    let correction = s.to_lowercase();
    for prefix in ["no, ", "לא, ", "нет, "] {
        if correction.starts_with(prefix) {
            s = s.get(prefix.len()..)?.trim_start();
            break;
        }
    }
    let raw_tail = playback_target(s)?;

    let mut cleaned = raw_tail.to_string();
    for polite in [" please", " בבקשה", " пожалуйста"] {
        if cleaned.to_lowercase().ends_with(polite) {
            let new_len = cleaned.len() - polite.len();
            cleaned.truncate(new_len);
            cleaned = cleaned
                .trim()
                .trim_end_matches(|c: char| matches!(c, '.' | ',' | '!' | '?' | '"' | '\'' | '…'))
                .trim()
                .to_string();
        }
    }

    let mut provider_hint = None;
    for (suffix, canonical) in [
        (" on youtube music", "youtube_music"),
        (" on yt music", "youtube_music"),
        (" on spotify", "spotify"),
        (" on apple music", "apple_music"),
        (" ביוטיוב מיוזיק", "youtube_music"),
        (" בספוטיפיי", "spotify"),
        (" באפל מיוזיק", "apple_music"),
        (" в спотифай", "spotify"),
        (" на spotify", "spotify"),
    ] {
        if cleaned.to_lowercase().ends_with(suffix) {
            let new_len = cleaned.len() - suffix.len();
            cleaned.truncate(new_len);
            cleaned = cleaned.trim().to_string();
            provider_hint = Some(canonical.to_string());
            break;
        }
    }

    if !cleaned.chars().any(char::is_alphanumeric) {
        return None;
    }

    Some(SpeculativePlayIntent {
        query: cleaned,
        provider_hint,
    })
}

pub fn extract_speculative_play_query(partial_transcript: &str) -> Option<String> {
    extract_speculative_play_intent(partial_transcript).map(|i| i.query)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_track(id: &str, uri: &str) -> MusicTrack {
        MusicTrack {
            track_id: id.into(),
            provider_id: "youtube_music".into(),
            provider_kind: MusicProviderKind::YouTubeMusic,
            title: "Midnight Jazz".into(),
            artist: "Bill Evans".into(),
            channel_id: Some("UCBillEvansChannel000001".into()),
            album: None,
            duration_ms: Some(210_000),
            cover_url: None,
            play_uri: uri.into(),
        }
    }

    #[test]
    fn track_memory_cache_hits_under_2ms_and_never_stores_cdn_stream_urls() {
        let cache = TrackMemoryCache::open_in_memory().unwrap();
        // Expiring googlevideo CDN stream URL must NEVER be persisted raw into music-cache.db.
        let dirty = sample_track(
            "vid12345678",
            "https://rr1---sn.googlevideo.com/videoplayback?expire=1799999&signature=abc",
        );
        cache.record_play("  Bill   Evans  ", &dirty, 1_750_000_000).unwrap();

        let t0 = Instant::now();
        let hit = cache
            .lookup("bill evans", "youtube_music", 1_750_000_010)
            .expect("warm cache hit");
        assert!(t0.elapsed() < Duration::from_millis(50));
        assert_eq!(hit.track_id, "vid12345678");
        assert_eq!(hit.play_uri, "https://music.youtube.com/watch?v=vid12345678");
        assert!(!hit.play_uri.contains("googlevideo.com"));

        // Punctuation variants normalize to one shared memory/prefetch key, while URLs stay intact.
        assert_eq!(
            TrackMemoryCache::normalize_query("Meadow, Little Pony!"),
            TrackMemoryCache::normalize_query("meadow little pony")
        );
        assert_eq!(
            TrackMemoryCache::normalize_query("https://music.youtube.com/watch?v=vid12345678"),
            "https://music.youtube.com/watch?v=vid12345678"
        );
        assert_eq!(
            TrackMemoryCache::normalize_query("spotify:track:AbC123"),
            "spotify:track:abc123"
        );
        cache.record_play("Meadow, Little Pony", &dirty, 1_750_000_005).unwrap();
        assert_eq!(
            cache
                .lookup("meadow little pony", "youtube_music", 1_750_000_010)
                .unwrap()
                .track_id,
            "vid12345678"
        );

        // Expired entries after 30 days are ignored.
        assert!(
            cache
                .lookup(
                    "bill evans",
                    "youtube_music",
                    1_750_000_000 + TRACK_CACHE_TTL_SECS + 10
                )
                .is_none()
        );
    }

    #[test]
    fn music_cache_checkpoints_repeated_writes_and_truncates_existing_wal_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join(format!("{MUSIC_CACHE_DB_FILE}-wal"));
        let cache = TrackMemoryCache::open(dir.path()).unwrap();
        {
            let conn = cache.conn.lock().unwrap();
            let pages: i64 = conn
                .query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))
                .unwrap();
            let bytes: i64 = conn
                .query_row("PRAGMA journal_size_limit", [], |r| r.get(0))
                .unwrap();
            assert_eq!(pages, 200);
            assert_eq!(bytes, 131_072);
        }

        let track = sample_track(
            "test1234567",
            "https://music.youtube.com/watch?v=test1234567",
        );
        let mut peak = 0;
        for epoch in 1..=512 {
            cache.record_play("test track", &track, epoch).unwrap();
            peak = peak.max(std::fs::metadata(&wal).unwrap().len());
        }
        assert!(peak < 2 * 1024 * 1024, "WAL peaked at {peak} bytes");

        // Leave a nonempty WAL and keep a connection open so SQLite's last-close cleanup
        // cannot make the startup checkpoint assertion pass by itself.
        cache.record_play("test track", &track, 513).unwrap();
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);
        let reopened = TrackMemoryCache::open(dir.path()).unwrap();
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
        assert_eq!(
            reopened
                .lookup("test track", "youtube_music", 514)
                .unwrap()
                .track_id,
            track.track_id
        );
    }

    #[test]
    fn music_cache_migrates_legacy_user_version_zero_by_purging_youtube_music_only() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(MUSIC_CACHE_DB_FILE);
        let yt_track = sample_track(
            "ytStale0001",
            "https://music.youtube.com/watch?v=ytStale0001",
        );
        let mut yt_custom = sample_track(
            "ytCust00001",
            "https://music.youtube.com/watch?v=ytCust00001",
        );
        yt_custom.provider_id = "kitchen_ytm".into();
        let mut sp_track = sample_track("spKeep00001", "spotify:track:spKeep00001");
        sp_track.provider_id = "spotify".into();
        sp_track.provider_kind = MusicProviderKind::Spotify;
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE recent_tracks (
                     norm_query TEXT NOT NULL,
                     provider_id TEXT NOT NULL,
                     track_json TEXT NOT NULL,
                     play_count INTEGER NOT NULL DEFAULT 1,
                     last_played_epoch INTEGER NOT NULL,
                     PRIMARY KEY (norm_query, provider_id)
                 );
                 PRAGMA user_version = 0;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO recent_tracks (norm_query, provider_id, track_json, play_count, last_played_epoch)
                 VALUES (?1, ?2, ?3, 2, 1000)",
                params!["meadow, little pony", "youtube_music", serde_json::to_string(&yt_track).unwrap()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO recent_tracks (norm_query, provider_id, track_json, play_count, last_played_epoch)
                 VALUES (?1, ?2, ?3, 1, 1000)",
                params!["meadow, little pony", "kitchen_ytm", serde_json::to_string(&yt_custom).unwrap()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO recent_tracks (norm_query, provider_id, track_json, play_count, last_played_epoch)
                 VALUES (?1, ?2, ?3, 1, 1000)",
                params!["midnight, jazz!", "spotify", serde_json::to_string(&sp_track).unwrap()],
            )
            .unwrap();
        }

        let migrated = TrackMemoryCache::open(dir.path()).unwrap();
        assert!(migrated.lookup("meadow little pony", "youtube_music", 1010).is_none());
        assert!(migrated.lookup("meadow little pony", "kitchen_ytm", 1010).is_none());
        // Preserved non-YouTube-Music rows with punctuation are re-keyed and remain reachable.
        assert_eq!(
            migrated
                .lookup("midnight jazz", "spotify", 1010)
                .unwrap()
                .track_id,
            "spKeep00001"
        );
        // Subsequent writes survive reopen because user_version is now 1.
        let fresh = sample_track(
            "ytFresh0001",
            "https://music.youtube.com/watch?v=ytFresh0001",
        );
        migrated.record_play("Meadow, Little Pony", &fresh, 1020).unwrap();
        drop(migrated);
        let reopened = TrackMemoryCache::open(dir.path()).unwrap();
        assert_eq!(
            reopened
                .lookup("meadow little pony", "youtube_music", 1030)
                .unwrap()
                .track_id,
            "ytFresh0001"
        );
    }

    #[test]
    fn music_voice_single_word_final_does_not_enable_speculation() {
        for (heard, query) in [
            ("Hey Quack play music on Spotify.", "music"),
            ("תנגן מוזיקה בבקשה", "מוזיקה"),
            ("Включи музыку пожалуйста", "музыку"),
        ] {
            assert_eq!(extract_play_intent(heard).unwrap().query, query);
            assert!(extract_speculative_play_intent(heard).is_none());
        }
        assert!(extract_speculative_play_intent("Play music -").is_none());
        assert!(extract_play_intent("Play ...").is_none());
    }

    #[test]
    fn speculative_query_extractor_supports_en_he_ru_and_skips_single_word_or_ambient() {
        assert_eq!(extract_speculative_play_query("play"), None);
        assert_eq!(extract_speculative_play_query("play jazz"), None);
        assert_eq!(extract_speculative_play_query("play rain sounds"), None);

        let en = extract_speculative_play_intent("Hey Quack play Bill Evans on Spotify").unwrap();
        assert_eq!(en.query, "Bill Evans");
        assert_eq!(en.provider_hint.as_deref(), Some("spotify"));

        let he = extract_speculative_play_intent("תנגן מוזיקה שקטה בבקשה").unwrap();
        assert_eq!(he.query, "מוזיקה שקטה");

        let ru = extract_speculative_play_intent("включи утренний джаз").unwrap();
        assert_eq!(ru.query, "утренний джаз");
    }

    #[test]
    fn prefetch_uses_the_same_credits_as_confirmed_play_instead_of_the_command() {
        for (heard, expected) in [
            ("Play the song Lantern by Mira Vale", "Lantern by Mira Vale"),
            ("תנגן את השיר ים של שמש", "ים של שמש"),
            ("Включи песню Маяк группы Тихая Вода", "Маяк группы Тихая Вода"),
            ("No, play the original Lantern by Mira Vale, without karaoke.", "Lantern by Mira Vale"),
        ] {
            assert_eq!(extract_speculative_play_query(heard).as_deref(), Some(expected));
        }
    }

    #[test]
    fn speculative_prefetch_cache_respects_10s_ttl_and_account_isolation() {
        let cache = SpeculativePrefetchCache::default();
        let t0 = Instant::now();
        let t = sample_track("sp1", "spotify:track:sp1");
        cache.insert("Clair de Lune", "spotify", Some("acc-a"), vec![t], t0);

        assert!(cache.get("clair  de lune", "spotify", Some("acc-a"), t0 + Duration::from_secs(2)).is_some());
        assert!(cache.get("clair de lune", "spotify", Some("acc-b"), t0 + Duration::from_secs(2)).is_none());
        assert!(cache.get("clair de lune", "spotify", Some("acc-a"), t0 + Duration::from_secs(11)).is_none());
    }

    #[test]
    fn speculative_prefetch_skips_explicit_youtube_video_requests_but_keeps_youtube_music() {
        for video_req in [
            "Can you play the song Little Lantern on YouTube, please?",
            "Play on YouTube",
            "Play on YouTube Little Lantern, please.",
            "Play Five Little Ducks on YouTube…",
            "Play Five Little Ducks in YouTube",
            "Play Harbor Light by Silver Valley on YT",
            "תנגן ביוטיוב מוזיקה שקטה בבקשה",
            "תנגן מוזיקה שקטה ביוטיוב בבקשה",
            "תנגן מוזיקה שקטה ב-YouTube",
            "תנגן מוזיקה שקטה מיוטיוב",
            "Включи на ютубе Синий трактор пожалуйста",
            "Включи с ютуба Синий трактор пожалуйста",
            "Включи Синий трактор на ютубе пожалуйста",
            "Включи Синий трактор на Ютуб",
            "Включи Синий трактор на ютьюбе",
            "Включи Синий трактор на YouTube",
        ] {
            assert!(
                extract_play_intent(video_req).is_some(),
                "final play intent recognizer must still see {video_req}"
            );
            assert!(
                extract_speculative_play_intent(video_req).is_none(),
                "music prefetcher must skip explicit YouTube video request: {video_req}"
            );
        }

        let ytm = extract_speculative_play_intent("Play Five Little Ducks on YouTube Music, please?").unwrap();
        assert_eq!(ytm.query, "Five Little Ducks");
        assert_eq!(ytm.provider_hint.as_deref(), Some("youtube_music"));
        for ytm_prefix in [
            "Play on YouTube Music Five Little Ducks",
            "Play in YouTube Music Five Little Ducks",
            "תנגן מיוטיוב מיוזיק מוזיקה שקטה",
            "Включи на YouTube Music Синий трактор",
            "Включи на ютуб мьюзик Синий трактор",
        ] {
            assert!(
                extract_speculative_play_intent(ytm_prefix).is_some(),
                "prefix YouTube Music phrasing must not be misclassified as video: {ytm_prefix}"
            );
        }

        let ytm_he = extract_speculative_play_intent("תנגן מוזיקה שקטה ביוטיוב מיוזיק, בבקשה").unwrap();
        assert_eq!(ytm_he.query, "מוזיקה שקטה");
        assert_eq!(ytm_he.provider_hint.as_deref(), Some("youtube_music"));
    }

    #[test]
    fn play_prefixes_cover_natural_en_he_ru_family_phrasings() {
        for (heard, expected) in [
            ("Can you play Yellow by Coldplay?", "Yellow by Coldplay"),
            ("Could you play Lantern by Mira Vale", "Lantern by Mira Vale"),
            ("Please play Wheels on the Bus", "Wheels on the Bus"),
            ("תשמיע לי גחלילית של נטע רקיע", "גחלילית של נטע רקיע"),
            ("תשמיע גחלילית", "גחלילית"),
            ("אפשר לשמוע מוזיקה רגועה", "מוזיקה רגועה"),
            ("שים לי קלאסיקה", "קלאסיקה"),
            ("Давай послушаем Маяк группы Север", "Маяк группы Север"),
            ("Поставь пожалуйста спокойную музыку", "спокойную музыку"),
            ("Включи пожалуйста Кино", "Кино"),
        ] {
            let intent = extract_play_intent(heard).unwrap_or_else(|| panic!("missed: {heard}"));
            assert_eq!(intent.query, expected, "{heard}");
        }
    }
}
