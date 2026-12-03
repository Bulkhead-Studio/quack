// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Read-only partial-transcript speculative music prefetch coordinator.
//!
//! Watches streaming `VoiceEvent::InputTranscript` deltas, extracts EN/HE/RU play intent via
//! [`quack_agent::extract_speculative_play_intent`], waits for 150 ms stabilization (or immediate
//! transcript completion), and triggers strictly read-only [`MusicService::prefetch_search`].

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use quack_agent::music::MusicService;
use quack_agent::music_cache::{TrackMemoryCache, extract_speculative_play_intent};

pub const PREFETCH_DEBOUNCE: Duration = Duration::from_millis(150);

#[derive(Default)]
struct PrefetchDebounceState {
    pending_query: Option<String>,
    pending_provider: Option<String>,
    last_delta_at: Option<Instant>,
    last_dispatched_norm: String,
    dispatched_count: u64,
}

/// Non-mutating background prefetcher overlapping ASR end-of-speech with music catalog lookup.
pub struct SpeculativeMusicPrefetcher {
    music: Arc<MusicService>,
    handle: tokio::runtime::Handle,
    state: Mutex<PrefetchDebounceState>,
}

impl SpeculativeMusicPrefetcher {
    pub fn new(music: Arc<MusicService>, handle: tokio::runtime::Handle) -> Self {
        Self {
            music,
            handle,
            state: Mutex::new(PrefetchDebounceState::default()),
        }
    }

    pub fn reset(&self) {
        let mut st = self.state.lock().unwrap();
        st.pending_query = None;
        st.pending_provider = None;
        st.last_delta_at = None;
        st.last_dispatched_norm.clear();
    }

    pub fn on_partial_transcript(&self, partial: &str, now: Instant) {
        let Some(intent) = extract_speculative_play_intent(partial) else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        st.pending_query = Some(intent.query);
        st.pending_provider = intent.provider_hint;
        st.last_delta_at = Some(now);
    }

    /// Fire read-only `prefetch_search` once the partial query stabilizes for `>= 150 ms`.
    pub fn poll(&self, now: Instant) -> bool {
        let dispatch = {
            let mut st = self.state.lock().unwrap();
            let Some(q) = st.pending_query.clone() else {
                return false;
            };
            let Some(at) = st.last_delta_at else {
                return false;
            };
            if now.saturating_duration_since(at) < PREFETCH_DEBOUNCE {
                return false;
            }
            let norm = format!(
                "{}::{}",
                TrackMemoryCache::normalize_query(&q),
                st.pending_provider.as_deref().unwrap_or("")
            );
            if norm == st.last_dispatched_norm {
                return false;
            }
            st.last_dispatched_norm = norm;
            st.dispatched_count += 1;
            Some((q, st.pending_provider.clone()))
        };
        if let Some((q, prov)) = dispatch {
            let music = Arc::clone(&self.music);
            self.handle.spawn(async move {
                music.prefetch_search(&q, prov.as_deref()).await;
            });
            return true;
        }
        false
    }

    /// Trigger immediate read-only `prefetch_search` on transcript completion (zero debounce wait).
    pub fn on_transcript_complete(&self, full_transcript: &str) -> bool {
        let Some(intent) = extract_speculative_play_intent(full_transcript) else {
            return false;
        };
        let norm = format!(
            "{}::{}",
            TrackMemoryCache::normalize_query(&intent.query),
            intent.provider_hint.as_deref().unwrap_or("")
        );
        {
            let mut st = self.state.lock().unwrap();
            if norm == st.last_dispatched_norm {
                return false;
            }
            st.last_dispatched_norm = norm;
            st.dispatched_count += 1;
        }
        let music = Arc::clone(&self.music);
        self.handle.spawn(async move {
            music
                .prefetch_search(&intent.query, intent.provider_hint.as_deref())
                .await;
        });
        true
    }

    #[cfg(test)]
    pub fn dispatched_count(&self) -> u64 {
        self.state.lock().unwrap().dispatched_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quack_agent::music::{MusicConfig, MusicProviderKind, MusicSourceConfig};

    #[tokio::test]
    async fn speculative_prefetcher_debounces_150ms_and_never_starts_playback() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = MusicConfig {
            default_provider: Some("spotify".into()),
            allow_fixture_fallback: true,
            sources: vec![MusicSourceConfig {
                id: "spotify".into(),
                kind: MusicProviderKind::Spotify,
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let music = Arc::new(MusicService::from_config(&cfg, dir.path()).unwrap());
        let pre = SpeculativeMusicPrefetcher::new(Arc::clone(&music), tokio::runtime::Handle::current());

        let t0 = Instant::now();
        // Incomplete 1-word query does not schedule prefetch.
        pre.on_partial_transcript("play jazz", t0);
        assert!(!pre.poll(t0 + Duration::from_millis(200)));

        // >= 2 content words wait cleanly 150 ms, then populate read-only cache without starting audio.
        pre.on_partial_transcript("play midnight kitchen jazz on spotify", t0);
        assert!(!pre.poll(t0 + Duration::from_millis(100)));
        assert!(pre.poll(t0 + Duration::from_millis(160)));
        assert_eq!(pre.dispatched_count(), 1);
        tokio::time::sleep(Duration::from_millis(40)).await;

        assert!(
            !music.now_playing().playing,
            "speculative prefetch must NEVER start audio playback"
        );
        assert!(
            music
                .prefetch_cache()
                .get("midnight kitchen jazz", "spotify", None, Instant::now())
                .is_some()
        );
    }
}
