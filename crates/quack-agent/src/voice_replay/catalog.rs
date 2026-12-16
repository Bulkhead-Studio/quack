// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! A controlled catalog with incorrect performers, alternate recordings and an
//! artist-only hit ahead of the requested original. Nothing is fetched or played.
//! The real MusicService selector decides which track the device would dispatch.

use crate::music::{MusicProviderKind, MusicTrack, select_catalog_recording};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    pub title: String,
    pub artist: String,
}

impl Target {
    /// Report only agreement with fixture metadata. Raw request and ASR stay in memory.
    pub(super) fn shape(&self, text: &str) -> serde_json::Value {
        serde_json::json!({
            "title": super::spike_query_matches(&self.title, text),
            "artist": super::spike_query_matches(&self.artist, text),
            "words": text.split_whitespace().count(),
        })
    }

    pub(super) fn valid(&self) -> bool {
        [&self.title, &self.artist]
            .into_iter()
            .all(|s| !s.trim().is_empty() && s.len() <= 128)
    }

    pub(super) fn outcome(&self, query: &str) -> &'static str {
        let make = |id: &str, title: &str, artist: &str| MusicTrack {
            track_id: id.into(),
            provider_id: "fixture".into(),
            provider_kind: MusicProviderKind::YouTubeMusic,
            title: title.into(),
            artist: artist.into(),
            channel_id: None,
            album: None,
            duration_ms: Some(160_000),
            cover_url: None,
            play_uri: format!("fixture:{id}"),
        };
        let candidates = vec![
            make("other_song", "Other track", &self.artist),
            make(
                "other_artist",
                &self.title,
                &format!("{} Orchestra", self.artist),
            ),
            make(
                "karaoke",
                &format!("{} (Karaoke)", self.title),
                &self.artist,
            ),
            make("live", &format!("{} (Live)", self.title), &self.artist),
            make("cover", &format!("{} (Cover)", self.title), &self.artist),
            make("studio", &self.title, &self.artist),
        ];
        match select_catalog_recording(query, candidates)
            .as_ref()
            .map(|t| t.track_id.as_str())
        {
            Some("studio") => "requested",
            Some("other_song") => "wrong_title",
            Some("other_artist") => "wrong_artist",
            Some(_) => "wrong_version",
            None => "no_match",
        }
    }
}

#[test]
fn grade_the_selected_recording_not_the_presence_of_artist_words() {
    let target = Target {
        title: "Meadow".into(),
        artist: "Silver Valley".into(),
    };
    assert_eq!(target.outcome("Meadow by Silver Valley"), "requested");
    assert_eq!(
        target.outcome("Meadow Silver Valley karaoke"),
        "wrong_version"
    );
    assert_eq!(
        target.outcome("Meadow Silver Valley Orchestra"),
        "wrong_artist"
    );
    assert_eq!(target.outcome("Silver Valley"), "wrong_title");
    assert_eq!(target.outcome("Unknown other track"), "no_match");
}
