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

/// Preserve an explicit title/artist boundary if the model elided a field or repeated
/// the title. Never reinterpret discovery, corrections, unrelated wording or routing.
pub(super) fn ground_song_query(name: &str, args: &mut serde_json::Value, heard: &str) {
    if !((name == "music" && args["action"] == "play")
        || (name == "music.play" && args["discover"] != true))
    {
        return;
    }
    let Some(query) = args["query"].as_str() else { return };
    let Some(intent) = extract_speculative_play_intent(heard) else { return };
    let Some((title, separator, artist)) = title_and_artist(&intent.query) else { return };
    let tokens = |s: &str| {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect::<Vec<_>>()
    };
    let mut model = tokens(query);
    let title_words = tokens(title);
    let artist_words = tokens(artist);
    if title_words.is_empty() || artist_words.is_empty() || model.is_empty() {
        return;
    }
    let joined = [title_words.as_slice(), artist_words.as_slice()].concat();
    if model != joined && model != title_words && model != artist_words {
        model.dedup();
        if model != joined {
            return;
        }
    }
    args["query"] = serde_json::Value::String(format!("{title}{separator}{artist}"));
}

fn title_and_artist(raw: &str) -> Option<(&str, &str, &str)> {
    if raw.chars().count() > 160 || raw.contains([',', ';', '?', '!']) {
        return None;
    }
    let lower = raw.to_lowercase();
    let (index, separator) = [" by ", " של ", " от ", " в исполнении "]
        .into_iter().find_map(|sep| lower.find(sep).map(|i| (i, sep)))?;
    let title = raw.get(..index)?.trim();
    let artist = raw.get(index + separator.len()..)?.trim();
    let title = ["the song ", "the track ", "השיר ", "שיר ", "песню ", "трек "]
        .into_iter()
        .find_map(|prefix| lower.starts_with(prefix).then(|| title.get(prefix.len()..)).flatten())
        .unwrap_or(title)
        .trim();
    if title.is_empty() || artist.is_empty() || matches!(title.to_lowercase().as_str(),
        "a song" | "the song" | "song" | "songs" | "some songs" | "music" | "a track" |
        "some music" | "something" | "anything" | "שיר" | "שירים" | "משהו" |
        "מוזיקה" | "песню" | "песни" | "что-нибудь" | "музыку")
    {
        return None;
    }
    Some((title, separator, artist))
}

#[cfg(test)]
mod tests {
    use super::*;
    use quack_agent::music::{MusicConfig, MusicProviderKind, MusicSourceConfig};

    #[test]
    fn kitchen_replay_keeps_the_requested_title_and_artist_once() {
        use serde_json::json;
        for (heard, model, want) in [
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
        for (name, action) in [("sounds","play"), ("music","discover"), ("music","seek"), ("youtube","play")] {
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
