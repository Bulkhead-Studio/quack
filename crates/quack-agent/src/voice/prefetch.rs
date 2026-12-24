// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Strictly read-only pause-partial speculative candidate prefetch (`pack_index` cache).
//!
//! Hard invariants:
//! - Zero side effects before the final transcript: never starts audio playback, never mutates
//!   timers/settings/HA/canvas/sounds state, and never speculates on mutating tools.
//! - Zero hardcoded language NLU regexes: intent remains strictly with the model (music cache
//!   prefetching continues to be coordinated solely by `SpeculativeMusicPrefetcher`).
//! - Matches `sounds.search` `PackSort::PinnedFirst` ranking and requested limit without silent
//!   truncation.
//! - Discards all speculative entries immediately on final transcript mismatch or `packs_revision` bump.
//! - Emits zero-PII `log::kv` telemetry (`event="quack_voice_speculation"`, `outcome`, `saved_ms`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::pack_index::{
    PackIndex, PackLibraryQuery, PackSearchResponse, PackSort, PackSourceFilter,
};

/// Quiet pause duration required before warming read-only lookup caches from an interim partial.
pub const PAUSE_PARTIAL_STABLE_MS: u64 = 200;
pub const PAUSE_PARTIAL_STABLE: Duration = Duration::from_millis(PAUSE_PARTIAL_STABLE_MS);
pub const SPECULATION_CACHE_TTL: Duration = Duration::from_secs(10);
pub const MAX_PACK_SPECULATION_ENTRIES: usize = 8;
pub const DEFAULT_PREFETCH_PACK_LIMIT: usize = 20;

/// Outcome of reconciling a final transcript against a pause-partial speculative warm-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeculationReconcile {
    /// No speculative entry was active for this turn.
    None,
    /// The final transcript matches the warmed prefix; entry stays hot for the imminent read.
    Matched,
    /// The final transcript diverged; all speculative cache entries were discarded immediately.
    Discarded,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpeculationStats {
    pub warmed: u64,
    pub hits: u64,
    pub misses: u64,
    pub discarded: u64,
    pub total_saved_ms: u64,
}

#[derive(Debug, Clone)]
struct WarmedPackEntry {
    normalized_query: String,
    packs_revision: u64,
    warmed_limit: usize,
    response: PackSearchResponse,
    lookup_ms: u64,
    fetched_at: Instant,
}

#[derive(Default)]
struct PrefetchState {
    pending: Option<(String, Instant)>, // (normalized_partial, updated_at)
    last_warmed_norm: Option<String>,
    pack_entries: VecDeque<WarmedPackEntry>,
    stats: SpeculationStats,
}

/// Normalize whitespace and ASCII case without imposing language-specific regex rules.
pub fn normalize_partial_key(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Strictly read-only pause-partial prefetcher shared by voice transports (`voice_openai_codex`
/// and `voice_modular`).
pub struct PausePartialPrefetcher {
    pack_index: Arc<PackIndex>,
    packs_revision: Arc<dyn Fn() -> u64 + Send + Sync>,
    state: Mutex<PrefetchState>,
}

impl PausePartialPrefetcher {
    pub fn new(
        pack_index: Arc<PackIndex>,
        packs_revision: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Self {
        Self {
            pack_index,
            packs_revision,
            state: Mutex::new(PrefetchState::default()),
        }
    }

    /// Record an interim partial transcript. Resets the stability timer whenever the normalized
    /// partial changes; preserves it when duplicate deltas arrive during a pause.
    pub fn on_partial(&self, partial: &str, now: Instant) {
        let norm = normalize_partial_key(partial.trim());
        let mut st = self.state.lock().unwrap();
        if norm.chars().count() < 2 || norm.len() > 160 {
            st.pending = None;
            return;
        }
        if st
            .pending
            .as_ref()
            .is_some_and(|(existing_norm, _)| existing_norm == &norm)
        {
            return;
        }
        st.pending = Some((norm, now));
    }

    /// Warm strictly read-only `pack_index` cache once an interim partial has been stable for at
    /// least [`PAUSE_PARTIAL_STABLE_MS`] (`200 ms`). Returns `true` if a new read-only lookup ran.
    pub fn poll_stable(&self, now: Instant) -> bool {
        let norm = {
            let mut st = self.state.lock().unwrap();
            let Some((norm, updated_at)) = st.pending.as_ref() else {
                return false;
            };
            if now.saturating_duration_since(*updated_at) < PAUSE_PARTIAL_STABLE {
                return false;
            }
            if st.last_warmed_norm.as_deref() == Some(norm.as_str()) {
                return false;
            }
            let norm_owned = norm.clone();
            st.last_warmed_norm = Some(norm_owned.clone());
            norm_owned
        };
        self.warm_read_only(&norm, now)
    }

    fn warm_read_only(&self, norm: &str, now: Instant) -> bool {
        let rev = (self.packs_revision)();
        let started = Instant::now();
        let pack_resp = self
            .pack_index
            .query_library(&PackLibraryQuery {
                sort: PackSort::PinnedFirst,
                source: PackSourceFilter::All,
                category: None,
                query: Some(norm.to_string()),
                limit: Some(DEFAULT_PREFETCH_PACK_LIMIT),
            })
            .ok();
        let lookup_ms = started.elapsed().as_millis() as u64;

        let mut st = self.state.lock().unwrap();
        // Verify another final/reset did not supersede this key while SQLite read ran.
        if st.last_warmed_norm.as_deref() != Some(norm) {
            return false;
        }
        if let Some(response) = pack_resp {
            st.pack_entries.retain(|e| {
                e.normalized_query != norm
                    && now.saturating_duration_since(e.fetched_at) <= SPECULATION_CACHE_TTL
            });
            st.pack_entries.push_back(WarmedPackEntry {
                normalized_query: norm.to_string(),
                packs_revision: rev,
                warmed_limit: DEFAULT_PREFETCH_PACK_LIMIT,
                response,
                lookup_ms,
                fetched_at: now,
            });
            while st.pack_entries.len() > MAX_PACK_SPECULATION_ENTRIES {
                st.pack_entries.pop_front();
            }
            st.stats.warmed += 1;
        }
        true
    }

    /// Reconcile a final transcript against any speculative pause-partial warm-up.
    /// Divergent finals discard all speculative entries for the turn immediately.
    pub fn reconcile_final(&self, final_transcript: &str) -> SpeculationReconcile {
        let final_norm = normalize_partial_key(final_transcript);
        let mut st = self.state.lock().unwrap();
        st.pending = None;
        let Some(warmed) = st.last_warmed_norm.take() else {
            return SpeculationReconcile::None;
        };
        let matched = !final_norm.is_empty()
            && (final_norm == warmed
                || final_norm.starts_with(&format!("{warmed} "))
                || warmed.starts_with(&format!("{final_norm} ")));
        if matched {
            return SpeculationReconcile::Matched;
        }
        st.pack_entries.clear();
        st.stats.discarded += 1;
        log::info!(
            event = "quack_voice_speculation",
            outcome = "discarded",
            saved_ms = 0u64;
            "Discarded speculative pause-partial prefetch on divergent final"
        );
        SpeculationReconcile::Discarded
    }

    /// Consume a fresh read-only `pack_index` hit matching `query`, current `packs_revision`,
    /// and `requested_limit` without ever silently truncating matches.
    pub fn take_pack_hit(
        &self,
        query: &str,
        requested_limit: usize,
        now: Instant,
    ) -> Option<PackSearchResponse> {
        let norm = normalize_partial_key(query);
        if norm.is_empty() {
            return None;
        }
        let rev = (self.packs_revision)();
        let mut st = self.state.lock().unwrap();
        st.pack_entries.retain(|e| {
            now.saturating_duration_since(e.fetched_at) <= SPECULATION_CACHE_TTL
                && e.packs_revision == rev
        });
        if let Some(pos) = st.pack_entries.iter().position(|e| {
            e.normalized_query == norm
                && (requested_limit <= e.warmed_limit || e.response.matches.len() < e.warmed_limit)
        }) {
            let mut entry = st.pack_entries.remove(pos)?;
            entry.response.matches.truncate(requested_limit);
            st.stats.hits += 1;
            st.stats.total_saved_ms = st.stats.total_saved_ms.saturating_add(entry.lookup_ms);
            log::info!(
                event = "quack_voice_speculation",
                outcome = "hit",
                saved_ms = entry.lookup_ms;
                "Served read-only pack search from pause-partial prefetch"
            );
            return Some(entry.response);
        }
        st.stats.misses += 1;
        log::debug!(
            event = "quack_voice_speculation",
            outcome = "miss",
            saved_ms = 0u64;
            "No warm pause-partial prefetch entry matched query"
        );
        None
    }

    /// Discard all speculative state.
    pub fn reset(&self) {
        let mut st = self.state.lock().unwrap();
        st.pending = None;
        st.last_warmed_norm = None;
        st.pack_entries.clear();
    }

    pub fn stats(&self) -> SpeculationStats {
        self.state.lock().unwrap().stats.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{QuackRuntime, QuackRuntimeConfig};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[tokio::test]
    async fn pause_partial_prefetch_warms_read_only_caches_and_discards_on_divergent_final() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = QuackRuntimeConfig::new(dir.path().join("rt"));
        let rt = QuackRuntime::new(cfg).unwrap();
        let rev = Arc::new(AtomicU64::new(1));
        let rev_reader = Arc::clone(&rev);
        let pre = PausePartialPrefetcher::new(
            Arc::clone(&rt.ctx.pack_index),
            Arc::new(move || rev_reader.load(Ordering::Acquire)),
        );

        let t0 = Instant::now();
        // 1. Partial under 200 ms stability does not fire.
        pre.on_partial("duck", t0);
        assert!(!pre.poll_stable(t0 + Duration::from_millis(120)));

        // 2. Stable >= 200 ms warms read-only pack search without playing any sound or mutating state.
        assert!(pre.poll_stable(t0 + Duration::from_millis(210)));
        assert!(rt.ctx.sounds.active().is_none(), "prefetch must never play audio");
        assert!(!rt.ctx.music.now_playing().playing, "prefetch must never start music");
        assert_eq!(pre.reconcile_final("duck"), SpeculationReconcile::Matched);
        // Earlier `now` across threads must not panic (uses saturating_duration_since).
        let hit = pre.take_pack_hit("duck", 20, t0);
        assert!(hit.is_some(), "matching final must yield warm read-only hit");
        assert_eq!(pre.stats().hits, 1);

        // 3. Multi-pause turn ending in divergent final clears ALL speculative entries.
        let t1 = t0 + Duration::from_secs(1);
        pre.on_partial("duck", t1);
        assert!(pre.poll_stable(t1 + Duration::from_millis(250)));
        pre.on_partial("lion", t1 + Duration::from_millis(300));
        assert!(pre.poll_stable(t1 + Duration::from_millis(550)));
        assert_eq!(
            pre.reconcile_final("set a timer for 5 minutes"),
            SpeculationReconcile::Discarded
        );
        assert!(
            pre.take_pack_hit("duck", 20, t1 + Duration::from_millis(600)).is_none(),
            "earlier turn partial must be evicted on divergent final"
        );
        assert!(
            pre.take_pack_hit("lion", 20, t1 + Duration::from_millis(600)).is_none(),
            "latest turn partial must be evicted on divergent final"
        );
        assert_eq!(pre.stats().discarded, 1);
        assert!(rt.ctx.timers.list().is_empty());

        // 4. packs_revision bump invalidates stale warm entries.
        let t2 = t0 + Duration::from_secs(2);
        pre.on_partial("cow", t2);
        assert!(pre.poll_stable(t2 + Duration::from_millis(250)));
        rev.store(2, Ordering::Release);
        assert!(
            pre.take_pack_hit("cow", 20, t2 + Duration::from_millis(300))
                .is_none(),
            "packs_revision bump must invalidate cached pack search"
        );
    }
}
