// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! A controlled catalog with incorrect performers, alternate recordings and an
//! artist-only hit ahead of the requested original. Nothing is fetched or played.
//! The real MusicService selector decides which track the device would dispatch.

use crate::music::{MusicProviderKind, MusicTrack, select_catalog_recording};
use crate::pack_index::{PackIndex, PackRecord, multilingual_aliases_for};
use serde_json::{Value, json};

/// Exercise the real timer facade and store without persistence or an alarm
/// output. Never dispatch another tool (including local alarms) in a replay.
pub fn timer_reply(
    store: &crate::state::TimerStore,
    effects: &mut crate::voice::TimerEffects,
    args: &Value,
    record: &mut Value,
) -> Option<Value> {
    let (tool, mut args) =
        crate::voice_facade::resolve_voice_facade_call("timer", args.clone()).ok()?;
    crate::voice::TimerEffects::bind_extension(store, &tool, &mut args);
    if let Some(reply) = effects.check_and_record(&tool, &args) {
        record["deduplicated"] = json!(true);
        return Some(reply);
    }
    let target = || args["id"].as_str();
    let timer = match tool.as_str() {
        "timer.set" => store
            .set(
                args["duration_secs"].as_u64()?,
                args["label"].as_str().map(String::from),
            )
            .ok()?,
        "timer.pause" => store.pause(target()?).ok()?,
        "timer.resume" => store.resume(target()?).ok()?,
        "timer.add_secs" => store
            .add_seconds(target()?, args["delta_secs"].as_u64()?)
            .ok()?,
        "timer.cancel" => {
            return Some(json!({"ok":true, "cancelled":store.cancel(target()?).ok()?}));
        }
        "timer.list" => return Some(json!({"ok":true, "timers":store.list()})),
        _ => return None,
    };
    let reply = json!({"ok":true, "timer":timer, "paused":timer.is_paused()});
    effects.record_success(&tool, &args, &reply);
    Some(reply)
}

pub fn timer_state(store: &crate::state::TimerStore) -> &'static str {
    match store.list().as_slice() {
        [] => "empty",
        [one] if one.is_paused() => "paused",
        [_] => "running",
        _ => "multiple",
    }
}

#[test]
fn timer_contract_requires_the_real_id_and_retains_state_within_the_session() {
    let store = crate::state::TimerStore::default();
    let mut effects = crate::voice::TimerEffects::default();
    let mut call = |args: Value| timer_reply(&store, &mut effects, &args, &mut json!({}));
    let timer = call(json!({"action":"set","duration_secs":420})).unwrap();
    let id = &timer["timer"]["id"];
    assert!(id.is_string());
    assert_eq!(timer_state(&store), "running");
    assert!(call(json!({"action":"cancel","id":"absent"})).is_none());
    let updated = call(json!({"action":"add_secs","id":id,"duration_secs":15})).unwrap();
    assert_eq!(updated["timer"]["duration_secs"], 435);
    let retry = call(json!({"action":"add_secs","id":id,"delta_secs":15})).unwrap();
    assert_eq!(retry["deduplicated"], true);
    assert_eq!(store.list()[0].duration_secs, 435);
    assert_eq!(timer_state(&store), "running");
    for (action, status) in [
        ("pause", "paused"),
        ("list", "paused"),
        ("resume", "running"),
        ("cancel", "empty"),
    ] {
        assert!(call(json!({"action":action,"id":id})).is_some());
        assert_eq!(timer_state(&store), status);
    }
    assert!(call(json!({"action":"set","duration_secs":0})).is_none());
    assert_eq!(timer_state(&store), "empty");
}

#[test]
fn extension_retry_by_label_and_id_changes_only_one_timer_once() {
    let store = crate::state::TimerStore::default();
    let tea = store.set(180, Some("Tea".into())).unwrap();
    let soup = store.set(180, Some("Soup".into())).unwrap();
    let mut effects = crate::voice::TimerEffects::default();
    let mut extend = |target: &str| {
        timer_reply(
            &store,
            &mut effects,
            &json!({"action":"add_secs","id":target,"duration_secs":60}),
            &mut json!({}),
        )
    };
    assert_eq!(extend("tea").unwrap()["timer"]["duration_secs"], 240);
    let retry = extend(&tea.id).unwrap();
    let actual = store.list().into_iter().find(|t| t.id == tea.id).unwrap();
    assert_eq!(actual.duration_secs, 240);
    assert_eq!(retry["deduplicated"], true);
    assert_eq!(extend("TEA").unwrap()["deduplicated"], true);
    assert_eq!(extend(&soup.id).unwrap()["timer"]["duration_secs"], 240);
    assert_eq!(extend("Soup").unwrap()["deduplicated"], true);
    assert!(store.list().iter().all(|timer| timer.duration_secs == 240));
    store.set(180, Some("Tea".into())).unwrap();
    assert!(extend("Tea").is_none(), "an ambiguous label cannot confirm a retry");
}

#[test]
fn timer_set_retries_ignore_label_case_and_whitespace_but_keep_word_boundaries() {
    let store = crate::state::TimerStore::default();
    let mut effects = crate::voice::TimerEffects::default();
    let mut set = |label: &str| {
        let args = json!({"action":"set","duration_secs":420,"label":label});
        timer_reply(&store, &mut effects, &args, &mut json!({})).unwrap()
    };
    let first = set("Green Tea");
    for label in ["green  tea", " GREEN\t\u{a0}Tea "] {
        let retry = set(label);
        assert_eq!(store.list().len(), 1);
        assert_eq!(retry["status"], "already_applied");
        assert!(crate::voice::is_silent_tool_response_payload(&retry));
    }
    assert_eq!(store.list()[0].label, "Green Tea");
    assert_ne!(set("Greentea")["timer"]["id"], first["timer"]["id"]);
    assert_eq!(store.list().len(), 2);
}

#[test]
fn repeated_timer_proposals_are_visible_but_only_apply_once_per_turn() {
    let store = crate::state::TimerStore::default();
    let mut effects = crate::voice::TimerEffects::default();
    let args = json!({"action":"set","duration_secs":180});
    let mut first = json!({"arguments":args});
    let mut retry = first.clone();
    let receipt = timer_reply(&store, &mut effects, &args, &mut first).unwrap();
    let blocked = timer_reply(&store, &mut effects, &args, &mut retry).unwrap();
    assert_eq!(first, json!({"arguments":args}));
    assert_eq!(retry, json!({"arguments":args,"deduplicated":true}));
    assert_eq!(blocked["ok"], true);
    assert!(crate::voice::is_silent_tool_response_payload(&blocked));
    for label in ["טיימר", receipt["timer"]["label"].as_str().unwrap()] {
        let named = json!({"action":"set","duration_secs":180,"label":label});
        let reply = timer_reply(&store, &mut effects, &named, &mut json!({})).unwrap();
        assert_eq!(reply["status"], "already_applied");
    }
    assert_eq!(timer_state(&store), "running");
    let mut next_turn = crate::voice::TimerEffects::default();
    let next = timer_reply(&store, &mut next_turn, &args, &mut json!({})).unwrap();
    assert_ne!(next["timer"]["id"], receipt["timer"]["id"]);
    assert_eq!(store.list().len(), 2);
}

#[test]
fn corrected_sound_selects_a_concrete_take_and_replays_it() {
    let sounds = Sounds::new().unwrap();
    assert_eq!(sounds.select_take("play", "cat"), "initial");
    assert_eq!(sounds.select_take("play", "dog"), "initial");
    assert_eq!(sounds.select_take("replay", "dog"), "same");
    assert_eq!(sounds.select_take("different", "dog"), "changed");
    assert_eq!(sounds.select_take("play", "unavailable"), "unknown");
}

/// A new in-memory index per session, never the user's installed library.
pub(super) struct Sounds {
    index: PackIndex,
    takes: crate::state::SoundsCatalog,
    active: std::sync::Mutex<Option<(String, usize, usize)>>,
}

impl Sounds {
    pub fn new() -> Result<Self, String> {
        let index = PackIndex::open_in_memory()?;
        let takes = crate::state::SoundsCatalog::with_default_packs();
        for subject in [
            "cat", "dog", "frog", "owl", "wolf", "whale", "chicken", "rooster", "cow",
        ] {
            let (aliases_en, aliases_he, aliases_ru) = match subject {
                "cow" => ("cow".into(), "פרה".into(), "корова, коровы".into()),
                _ => multilingual_aliases_for(subject),
            };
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
            // Both catalogs must describe the same playable subjects. The
            // production selector needs identities only, never actual files.
            takes.register_pack(crate::state::SoundPackEntry {
                id: subject.into(),
                subject: subject.into(),
                takes: (1..=2)
                    .map(|n| crate::state::SoundTake::new(format!("{subject}-{n}"), ""))
                    .collect(),
                ..Default::default()
            });
        }
        Ok(Self {
            index,
            takes,
            active: Default::default(),
        })
    }

    /// Use the production take history without opening any media. Advance it
    /// once for the committed action, never while comparing a proposed call.
    pub fn select_take(&self, action: &str, subject: &str) -> &'static str {
        let Some(pack) = self.takes.get_pack(subject) else {
            return "unknown";
        };
        let mut active = self.active.lock().unwrap();
        let previous = active.as_ref().filter(|(id, _, _)| id == &pack.id);
        let (image, take) = match (action, previous) {
            ("play", _) => self.takes.select_indices_for_play(&pack),
            ("replay", Some((_, image, take))) => (*image, *take),
            ("different", Some((_, image, take))) => self
                .takes
                .select_indices_for_different(&pack, *image, *take),
            _ => return "unknown",
        };
        let relation = match previous {
            None => "initial",
            Some((_, _, old)) if *old == take => "same",
            Some(_) => "changed",
        };
        *active = Some((pack.id, image, take));
        relation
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
        let chosen = self.index.resolve_sound_request(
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
fn cow_fixture_selects_localized_take_without_digit_alias() {
    let sounds = Sounds::new().unwrap();
    for (noun, lang) in [("cow", "en"), ("פרה", "he"), ("корова", "ru"), ("ספרה", "he")] {
        let mut args = json!({"action":"play", "subject":noun, "lang":lang});
        let mut record = json!({});
        sounds.apply(&mut args, Some("cow"), &mut record).unwrap();
        assert_eq!(record["sound_match"], noun != "ספרה");
        if noun == "ספרה" {
            assert!(args["subject"].is_null());
        } else {
            assert_ne!(sounds.select_take("play", args["subject"].as_str().unwrap()), "unknown");
        }
    }
}

#[test]
fn repeat_must_preserve_the_take_and_different_must_change_it() {
    let index = Sounds::new().unwrap();
    assert_eq!(index.select_take("replay", "duck"), "unknown");
    assert_eq!(index.select_take("play", "duck"), "initial");
    assert_eq!(index.select_take("replay", "duck"), "same");
    assert_eq!(index.select_take("play", "duck"), "changed");
    assert_eq!(index.select_take("different", "duck"), "changed");
    assert_eq!(index.select_take("replay", "duck"), "same");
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
