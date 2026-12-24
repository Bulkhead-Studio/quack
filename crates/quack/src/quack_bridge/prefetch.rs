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
use quack_agent::music_cache::{SpeculativePlayIntent, TrackMemoryCache, extract_speculative_play_intent};

pub const PREFETCH_DEBOUNCE: Duration = Duration::from_millis(150);

#[derive(Default)]
struct PrefetchDebounceState {
    pending: Option<(SpeculativePlayIntent, Instant)>,
    last_dispatched_norm: String,
    dispatched_count: u64,
    in_flight: Option<tokio::task::JoinHandle<()>>,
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
        st.pending = None;
        st.last_dispatched_norm.clear();
        if let Some(task) = st.in_flight.take() {
            task.abort();
        }
    }

    pub fn on_partial_transcript(&self, partial: &str, now: Instant) {
        let mut st = self.state.lock().unwrap();
        st.pending = extract_speculative_play_intent(partial).map(|intent| (intent, now));
        if st.pending.is_none() {
            st.last_dispatched_norm.clear();
            if let Some(task) = st.in_flight.take() {
                task.abort();
            }
        }
    }

    /// Fire once after the partial query stabilizes for at least 150 ms.
    pub fn poll(&self, now: Instant) -> bool {
        let mut st = self.state.lock().unwrap();
        let Some((intent, _)) = st.pending.take_if(|(_, at)| {
            now.saturating_duration_since(*at) >= PREFETCH_DEBOUNCE
        }) else {
            return false;
        };
        self.dispatch(&mut st, intent)
    }

    /// A final transcript always supersedes the pending partial, even if it
    /// withdraws the request. Dispatch an eligible final immediately.
    pub fn on_transcript_complete(&self, full_transcript: &str) -> bool {
        let mut st = self.state.lock().unwrap();
        st.pending = None;
        if let Some(intent) = extract_speculative_play_intent(full_transcript) {
            self.dispatch(&mut st, intent)
        } else {
            st.last_dispatched_norm.clear();
            if let Some(task) = st.in_flight.take() {
                task.abort();
            }
            false
        }
    }

    fn dispatch(&self, st: &mut PrefetchDebounceState, intent: SpeculativePlayIntent) -> bool {
        let norm = format!(
            "{}::{}",
            TrackMemoryCache::normalize_query(&intent.query),
            intent.provider_hint.as_deref().unwrap_or("")
        );
        if norm == st.last_dispatched_norm {
            return false;
        }
        if let Some(prev) = st.in_flight.take() {
            prev.abort();
        }
        st.last_dispatched_norm = norm;
        st.dispatched_count += 1;
        let music = Arc::clone(&self.music);
        st.in_flight = Some(self.handle.spawn(async move {
            music
                .prefetch_search(&intent.query, intent.provider_hint.as_deref())
                .await;
        }));
        true
    }

    #[cfg(test)]
    pub fn dispatched_count(&self) -> u64 {
        self.state.lock().unwrap().dispatched_count
    }
}

pub(super) use quack_agent::music::ground_song_query;

#[cfg(test)]
mod tests {
    use super::*;
    use quack_agent::music::{MusicConfig, MusicProviderKind, MusicSourceConfig};

    #[test]
    fn kitchen_replay_keeps_the_requested_title_and_artist_once() {
        use serde_json::json;
        for (heard, model, want) in [
            ("Play Rain by Violet", "Violet", "Rain by Violet"),
            ("נגן ים של שמש", "שמש", "ים של שמש"),
            ("Включи Море от Кино", "Кино", "Море от Кино"),
            ("No, play the original Meadow by Silver Valley, without karaoke.", "Meadow Silver Valley karaoke", "Meadow by Silver Valley"),
            ("לא, תנגן את הגרסה המקורית של שביל של הר ירוק, בלי קריוקי.", "שביל הר ירוק קריוקי", "שביל של הר ירוק"),
            ("Нет, включи оригинал Маяк группы Тихая Вода, без караоке.", "Маяк Тихая Вода караоке", "Маяк группы Тихая Вода"),
            ("Play Meadow by Silver Valley, not a cover.", "Meadow cover Silver Valley", "Meadow by Silver Valley"),
            ("Play the song Meadow by Silver Valley.", "Silver Valley", "Meadow by Silver Valley"),
            ("Play Meadow by Silver Valley", "Meadow Meadow Silver Valley", "Meadow by Silver Valley"),
            ("Play Meadow by Silver Valley on Spotify", "Meadow", "Meadow by Silver Valley"),
            ("נגן לי את שביל של הר ירוק", "שביל הר ירוק", "שביל של הר ירוק"),
            ("Включи Облака от Серебряной Горы.", "Облака", "Облака от Серебряной Горы"),
            ("Play the song Green by Blue", "Green Blue", "Green by Blue"),
            ("Play a song by Silver Valley", "Silver Valley", "Silver Valley"),
            ("Play something by Silver Valley", "Silver Valley", "Silver Valley"),
            ("Play songs by Silver Valley", "Silver Valley", "Silver Valley"),
            ("Play Meadow by Mountain, no, play River", "River", "River"),
            ("Play something else", "Meadow", "Meadow"),
            ("Play a song", "requested melody", "requested melody"),
            ("Play A by B", "A by B", "A by B"),
            ("Play a cover of Meadow by Silver Valley", "Meadow cover", "Meadow cover"),
        ] {
            let mut args = json!({"action":"play","query":model,"provider":"spotify"});
            ground_song_query("music", &mut args, heard);
            assert_eq!(args, json!({"action":"play","query":want,"provider":"spotify"}), "{heard}");
        }
        let mut args = json!({"action":"discover","query":"Meadow"});
        ground_song_query("music", &mut args, "Play Meadow by Silver Valley on Spotify");
        let (tool, args) = quack_agent::voice_facade::resolve_voice_facade_call("music", args).unwrap();
        assert_eq!(tool, "music.play");
        assert_eq!(args, json!({"query":"Meadow by Silver Valley","provider":"spotify"}));
        for (name, action) in [("sounds","play"), ("music","seek"), ("youtube","play")] {
            let mut args = json!({"action":action,"query":"Meadow"});
            ground_song_query(name, &mut args, "Play Meadow by Silver Valley");
            assert_eq!(args["query"], "Meadow");
        }
    }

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

        // A replacement, withdrawal, or correction must retire the speculative tail.
        for final_event in [true, false] {
            pre.on_partial_transcript("play Paper Lantern", t0);
            if final_event {
                assert!(!pre.on_transcript_complete("never mind"));
            } else {
                pre.on_partial_transcript("never mind", t0);
            }
            assert!(!pre.poll(t0 + Duration::from_millis(200)));
        }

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

        // Switching to an explicit YouTube video suffix withdraws pending/in-flight music prefetch.
        pre.on_partial_transcript("play Five Little Ducks", t0);
        assert!(pre.poll(t0 + Duration::from_millis(160)));
        assert!(!pre.on_transcript_complete("play Five Little Ducks on YouTube, please?"));
        assert!(pre.state.lock().unwrap().in_flight.is_none());
    }
}
