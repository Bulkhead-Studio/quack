// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! A controlled catalog with incorrect performers, alternate recordings and an
//! artist-only hit ahead of the requested original. Nothing is fetched or played.
//! The real MusicService selector decides which track the device would dispatch.

use crate::music::{MusicProviderKind, MusicTrack, select_catalog_recording};
use crate::pack_index::{PackIndex, PackRecord, multilingual_aliases_for};
use serde_json::{Value, json};

/// A new in-memory index per session, never the user's installed library.
pub(super) struct Sounds(PackIndex);

impl Sounds {
    pub fn new() -> Result<Self, String> {
        let index = PackIndex::open_in_memory()?;
        for subject in [
            "cat", "dog", "frog", "owl", "wolf", "whale", "chicken", "rooster",
        ] {
            let (aliases_en, aliases_he, aliases_ru) = multilingual_aliases_for(subject);
            index.upsert(&PackRecord {
                canonical_id: subject.into(),
                subject: subject.into(),
                title: subject.into(),
                category: "animals".into(),
                aliases_en,
                aliases_he,
                aliases_ru,
                local_path: Some(format!("packs/{subject}")),
                ..Default::default()
            })?;
        }
        Ok(Self(index))
    }

    /// The expected target is used for comparison only. The chosen presentation,
    /// including when the qualifier changes it, drives the next replay request.
    pub fn apply(
        &self,
        args: &mut Value,
        expected: Option<&str>,
        record: &mut Value,
    ) -> Result<(), String> {
        if args["action"] != "play" {
            return Ok(());
        }
        let chosen = self.0.resolve_sound_request(
            args["subject"].as_str().unwrap_or_default(),
            args["qualifier"].as_str(),
            args["lang"].as_str(),
        )?;
        let id = chosen.as_ref().map(|hit| hit.canonical_id.as_str());
        if let Some(target) = expected {
            record["sound_match"] = json!(id == Some(target));
            record["effective_query_match"] = record["sound_match"].clone();
        }
        args["subject"] = json!(id);
        Ok(())
    }
}

#[test]
fn qualify_the_sound_that_would_play_even_when_the_subject_looks_correct() {
    let index = Sounds::new().unwrap();
    for (qualifier, actual) in [
        ("cat", "cat"),
        ("חתול", "cat"),
        ("кошка", "cat"),
        ("", "dog"),
    ] {
        let mut args = json!({"action":"play","subject":"dog","qualifier":qualifier});
        let mut rec = json!({"query_match":true});
        index.apply(&mut args, Some("dog"), &mut rec).unwrap();
        assert_eq!(args["subject"], actual);
        assert_eq!(rec["sound_match"], actual == "dog");
        assert_eq!(rec["effective_query_match"], rec["sound_match"]);
        let mut active = String::new();
        crate::voice_openai_codex::mock_prod_facade_tool_response("sounds", &args, &mut active);
        assert_eq!(active, actual);
    }
    for (subject, qualifier, expected) in [
        ("dog", "in a cave", Value::Null),
        ("chicken", "rooster", json!("rooster")),
        ("duck", "", json!("duck")),
    ] {
        let mut args = json!({"action":"play","subject":subject,"qualifier":qualifier});
        index.apply(&mut args, None, &mut json!({})).unwrap();
        assert_eq!(args["subject"], expected);
    }
}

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
