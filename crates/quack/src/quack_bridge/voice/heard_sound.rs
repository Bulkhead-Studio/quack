// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Ground an existing sound play proposal against one final spoken noun.

use quack_agent::pack_index::{PackIndex, PackRecord, normalize_exact_phrase};
use quack_agent::voice::spoken::key;
use serde_json::{Value, json};

#[derive(Debug, PartialEq)]
struct HeardSound {
    noun: String,
    explicit_question: bool,
    after_meant: bool,
}

fn extract_heard_sound_noun(raw_heard: &str) -> Option<HeardSound> {
    // Preserve the comma until we can distinguish a correction from a denial.
    let raw = raw_heard.trim().to_lowercase();
    let text = [
        "היי, קוואק",
        "היי קוואק",
        "קוואק",
        "hey, quack",
        "hey quack",
        "hi quack",
        "quack",
        "привет, квак",
        "привет квак",
        "эй, квак",
        "эй квак",
        "квак",
        "кряк",
    ]
    .into_iter()
    .find_map(|wake| {
        raw.strip_prefix(wake)
            .filter(|tail| !tail.starts_with(char::is_alphanumeric))
    })
    .unwrap_or(&raw)
    .trim_start_matches(|c: char| c.is_whitespace() || c == ',');
    let text = text
        .strip_prefix("לא,")
        .or_else(|| text.strip_prefix("no,"))
        .unwrap_or(text);
    let normalized = key(text);
    let words: Vec<_> = normalized.split_whitespace().collect();
    let words = words.strip_prefix(&["нет"]).unwrap_or(&words);
    let (noun, explicit_question, after_meant) = match words {
        ["איזה", "קול" | "צליל", "עושה", noun]
        | ["איך" | "מה", "עושה", noun]
        | ["what", "sound" | "noise", "does", noun, "make"]
        | [
            "what",
            "sound" | "noise",
            "does",
            "a" | "an" | "the",
            noun,
            "make",
        ]
        | ["what", "does", noun, "sound", "like"]
        | ["what", "does", "a" | "an" | "the", noun, "sound", "like"]
        | ["how", "does", noun, "sound"]
        | ["how", "does", "a" | "an" | "the", noun, "sound"]
        | ["какой", "звук", "издает", noun]
        | ["как", "звучит" | "говорит", noun]
        | ["какой", "голос", "у", noun] => (*noun, true, false),
        ["התכוונתי", noun] => (*noun, false, true),
        ["אמרתי", noun]
        | ["i", "said" | "meant", noun]
        | ["i", "said" | "meant", "a" | "an" | "the", noun]
        | ["я", "сказал" | "сказала", noun] => (*noun, false, false),
        [noun] if !raw_heard.contains('?') && !is_discourse_word(noun) => (*noun, false, false),
        _ => return None,
    };
    if !noun.chars().any(char::is_alphabetic)
        || matches!(
            noun,
            "לא" | "no" | "not" | "не" | "нет" | "a" | "an" | "the"
        )
    {
        return None;
    }
    Some(HeardSound {
        noun: noun.to_owned(),
        explicit_question,
        after_meant,
    })
}

fn is_discourse_word(word: &str) -> bool {
    matches!(
        word,
        "טובה"
            | "למה"
            | "שלום"
            | "בסדר"
            | "כן"
            | "אוקיי"
            | "תודה"
            | "עצור"
            | "good"
            | "why"
            | "hello"
            | "ok"
            | "okay"
            | "yes"
            | "stop"
            | "thanks"
            | "мама"
            | "музыка"
            | "привет"
            | "да"
            | "стоп"
            | "спасибо"
    )
}

// The play resolver ranks a single winner. For a spoken override, a second
// identity (including evicted packs) must veto even a hit ranked first by
// language or recency, and multi-word aliases must only match whole phrases.
fn exact_matches<'a>(records: &'a [PackRecord], noun: &str) -> Vec<&'a PackRecord> {
    let needle = normalize_exact_phrase(noun);
    records
        .iter()
        .filter(|pack| {
            if needle.is_empty() {
                return false;
            }
            if pack.canonical_id == noun
                || normalize_exact_phrase(&pack.subject) == needle
                || normalize_exact_phrase(&pack.title) == needle
            {
                return true;
            }
            [&pack.aliases_en, &pack.aliases_he, &pack.aliases_ru]
                .into_iter()
                .any(|aliases| {
                    aliases
                        .split([',', ';'])
                        .any(|a| normalize_exact_phrase(a) == needle)
                })
        })
        .take(2)
        .collect()
}

fn within_one_edit(a: &str, b: &str) -> bool {
    let mut a = a.chars().peekable();
    let mut b = b.chars().peekable();
    while a.peek() == b.peek() {
        if a.next().is_none() {
            return true;
        }
        b.next();
    }
    // At the first difference a single insertion, deletion or substitution
    // must leave identical suffixes, including for non-ASCII letters.
    a.clone().eq(b.clone().skip(1)) || a.clone().skip(1).eq(b.clone()) || a.skip(1).eq(b.skip(1))
}

fn plausible_proposal(pack: &PackRecord, noun: &str) -> bool {
    let needle = normalize_exact_phrase(noun);
    [
        &pack.subject,
        &pack.title,
        &pack.aliases_en,
        &pack.aliases_he,
        &pack.aliases_ru,
    ]
    .into_iter()
    .any(|field| {
        normalize_exact_phrase(field)
            .split_whitespace()
            .any(|word| within_one_edit(word, &needle))
    })
}

/// Return a clarification receipt only when dispatch must be skipped. Exact
/// corrections update the proposal in place and follow normal tool admission.
pub(super) fn ground(
    name: &str,
    args: &mut Value,
    heard: &str,
    index: &PackIndex,
    slip_blocked: &mut bool,
) -> Option<Value> {
    if name != "sounds.play" && !(name == "sounds" && args["action"].as_str() == Some("play")) {
        return None;
    }
    let request = extract_heard_sound_noun(heard)?;
    let subject = args["subject"]
        .as_str()
        .or_else(|| args["query"].as_str())?;
    let qualifier = args["qualifier"]
        .as_str()
        .map(str::trim)
        .filter(|q| !q.is_empty());
    let lang = args["lang"].as_str();
    let records = index.list_all_records().ok()?;
    let mut noun = request.noun.as_str();
    let mut exact = exact_matches(&records, noun);
    if exact.is_empty()
        && request.after_meant
        && let Some(stripped) = noun.strip_prefix('ל')
    {
        noun = stripped;
        exact = exact_matches(&records, noun);
    }

    let proposed = || {
        let mut hit = index.resolve_for_play_for_lang(subject, qualifier, lang)?;
        if hit.is_none() && qualifier.is_some() {
            hit = index.resolve_for_play_for_lang(subject, None, lang)?;
        }
        Ok::<_, String>(hit)
    };
    if let [matched] = exact.as_slice()
        && matched.local_path.is_some()
    {
        if let Some(hit) = proposed().ok()?
            && (hit.canonical_id == matched.canonical_id
                || records
                    .iter()
                    .any(|p| p.canonical_id == hit.canonical_id && plausible_proposal(p, noun)))
        {
            return None;
        }
        args["subject"] = json!(matched.subject);
        if name == "sounds.play" && args.get("query").is_some() {
            args["query"] = json!(matched.subject);
        }
        if let Some(obj) = args.as_object_mut() {
            obj.remove("qualifier");
            obj.remove("ambient_bed");
        }
        log::info!(event = "quack_voice_heard_sound_grounded", mode = "exact_override",
            pack_id = matched.canonical_id.as_str();
            "Grounded a spoken sound in a unique installed pack");
        return None;
    }
    if !exact.is_empty() || !request.explicit_question || *slip_blocked {
        return None;
    }
    let (hits, partial_token_only) = index.find_close_candidates_classified(noun, 4).ok()?;
    let [hit] = hits.as_slice() else { return None };
    if partial_token_only
        || proposed().ok()?.is_some_and(|p| {
            p.canonical_id == hit.canonical_id
                || records
                    .iter()
                    .any(|rec| rec.canonical_id == p.canonical_id && plausible_proposal(rec, noun))
        })
    {
        return None;
    }
    *slip_blocked = true;
    log::info!(event = "quack_voice_heard_sound_grounded", mode = "slip_ambiguous_miss",
        candidate_id = hit.canonical_id.as_str();
        "Requested clarification for a possible sound transcription slip");
    Some(json!({
        "ok": true, "status": "ambiguous_miss", "cache_hit": false,
        "rehydrated": false, "rehydrate_unavailable": false,
        "subject": subject, "qualifier": qualifier, "reply_lang": lang,
        "presentation_id": Value::Null, "create_job": Value::Null,
        "candidates": [{
            "id": hit.canonical_id, "subject": hit.subject, "title": hit.title,
            "custom": hit.generated, "variant_labels": hit.variant_labels,
        }],
        "hint": "Briefly ask if they meant the candidate sound. Do not play an unrelated sound."
    }))
}

#[cfg(test)]
mod tests {
    use super::super::TurnToolLoopGuard;
    use super::*;

    fn packs() -> PackIndex {
        let index = PackIndex::open_in_memory().unwrap();
        for (id, he, ru) in [
            ("rhinoceros", "קרנף, קרנפים", "носорог"),
            ("hornet", "צרעה", "шершень"),
            ("snail", "חילזון", "улитка"),
            ("deer", "אייל, צבי", "олень"),
            ("ram", "אייל", "баран"),
            ("grasshopper", "ארבה", "кузнечик"),
            ("lion", "אריה", "лев"),
            ("llama", "למה", "лама"),
            ("tuba", "טובה", "туба"),
            ("cow", "פרה", "корова"),
            ("fire", "אש", "огонь"),
            ("fire_truck", "כבאית", "пожарная машина"),
            ("sea", "ים", "море"),
            ("sea_lion", "אריה ים, ארי ים", "морской лев"),
        ] {
            index
                .upsert(&PackRecord {
                    canonical_id: id.into(),
                    subject: id.replace('_', " "),
                    title: id.replace('_', " "),
                    aliases_he: he.into(),
                    aliases_ru: ru.into(),
                    local_path: Some(format!("packs/{id}")),
                    ..Default::default()
                })
                .unwrap();
        }
        index
    }

    #[test]
    fn extracts_only_complete_single_noun_sound_questions() {
        for (heard, expected) in [
            ("איזה קול עושה קרנף?", "קרנף"),
            ("היי קוואק, איזה צליל עושה קרנף", "קרנף"),
            ("קוואק, איך עושה קרנף?", "קרנף"),
            ("לא, מה עושה קרנף", "קרנף"),
            ("Hey Quack, what sound does a cow make?", "cow"),
            ("What noise does an animal make?", "animal"),
            ("no, what sound does cow make", "cow"),
            ("what does the cow sound like?", "cow"),
            ("Quack, what does cow sound like?", "cow"),
            ("how does a cow sound", "cow"),
            ("how does cow sound?", "cow"),
            ("Эй Квак, какой звук издаёт корова?", "корова"),
            ("какой звук издает корова", "корова"),
            ("нет, как звучит корова?", "корова"),
            ("как говорит корова", "корова"),
            ("какой голос у коровы?", "коровы"),
        ] {
            let found = extract_heard_sound_noun(heard).unwrap_or_else(|| panic!("{heard}"));
            assert_eq!(found.noun, expected, "{heard}");
            assert!(found.explicit_question && !found.after_meant, "{heard}");
        }
    }

    #[test]
    fn comma_and_repair_words_control_negation_and_prefix_removal() {
        for (heard, expected, after_meant) in [
            ("לא, התכוונתי לקרנף", "לקרנף", true),
            ("התכוונתי קרנף", "קרנף", true),
            ("קוואק, לא, אמרתי קרנף", "קרנף", false),
            ("לא, קרנף", "קרנף", false),
            ("No, I said a cow", "cow", false),
            ("no, I meant the cow", "cow", false),
            ("no, cow", "cow", false),
            ("I said cow", "cow", false),
            ("I meant cow", "cow", false),
            ("я сказал носорог", "носорог", false),
            ("я сказала носорог", "носорог", false),
            ("нет носорог", "носорог", false),
            ("нет, носорог", "носорог", false),
        ] {
            let found = extract_heard_sound_noun(heard).unwrap_or_else(|| panic!("{heard}"));
            assert_eq!(found.noun, expected, "{heard}");
            assert_eq!(found.after_meant, after_meant, "{heard}");
            assert!(!found.explicit_question, "{heard}");
        }
        for heard in [
            "לא התכוונתי לקרנף",
            "לא קרנף",
            "לא אמרתי קרנף",
            "לא. קרנף",
            "היי קוואק, לא אמרתי קרנף",
            "no cow",
            "not cow",
            "no I said cow",
            "I didn't say cow",
            "didn't mean cow",
            "I didn’t mean cow",
            "не корова",
            "я не сказал корова",
            "я не сказала корова",
            "sea lion",
            "כלב ים",
            "איך עושה כלב ים?",
            "what sound does a sea lion make?",
            "I meant a sea lion",
            "какой звук издаёт морской лев?",
            "cow?",
            "?cow",
            "למה?",
            "why?",
            "123",
            "",
        ] {
            assert_eq!(extract_heard_sound_noun(heard), None, "{heard}");
        }
    }

    fn unchanged(index: &PackIndex, heard: &str, subject: &str) {
        let original = json!({"action": "play", "subject": subject});
        let mut args = original.clone();
        let mut blocked = false;
        assert!(
            ground("sounds", &mut args, heard, index, &mut blocked).is_none(),
            "{heard}"
        );
        assert_eq!(args, original, "{heard}");
        assert!(!blocked, "{heard}");
    }

    #[test]
    fn exact_installed_pack_replaces_unrelated_subject_and_drops_stale_qualifier() {
        let index = packs();
        for (heard, expected) in [
            ("איזה קול עושה קרנף?", "rhinoceros"),
            ("לא, התכוונתי לקרנף", "rhinoceros"),
            ("אמרתי הקרנף", "rhinoceros"),
            ("קרנף", "rhinoceros"),
            ("no, I meant the rhinoceros", "rhinoceros"),
            ("нет носорог", "rhinoceros"),
            ("איזה קול עושה למה?", "llama"),
            ("איזה קול עושה טובה?", "tuba"),
            ("התכוונתי למה", "llama"),
        ] {
            let mut args =
                json!({"action": "play", "subject": "hornet", "qualifier": "buzz", "lang": "he"});
            assert!(ground("sounds", &mut args, heard, &index, &mut false).is_none());
            assert_eq!(
                args,
                json!({"action": "play", "subject": expected, "lang": "he"}),
                "{heard}"
            );
        }
        let mut args = json!({"query": "snail", "qualifier": "slow", "ambient_bed": "rain"});
        assert!(ground("sounds.play", &mut args, "קרנף", &index, &mut false).is_none());
        assert_eq!(
            args,
            json!({"subject": "rhinoceros", "query": "rhinoceros"})
        );
    }

    #[test]
    fn leaves_negations_discourse_and_non_play_calls_alone() {
        let index = packs();
        for heard in [
            "לא התכוונתי לקרנף",
            "לא קרנף",
            "לא אמרתי קרנף",
            "אמרתי לקרנף",
            "לקרנף",
            "התכוונתי לחרנף",
            "חרנף",
            "אמרתי חרנף",
            "I meant חרנף",
            "я сказал חרנף",
            "טובה",
            "למה",
            "למה?",
            "שלום",
            "בסדר",
            "כן",
            "לא",
            "אוקיי",
            "good",
            "why",
            "hello",
            "ok",
            "okay",
            "yes",
            "no",
            "stop",
            "мама",
            "музыка",
            "привет",
            "да",
            "нет",
        ] {
            unchanged(&index, heard, "hornet");
        }
        for action in ["replay", "stop", "search", "different", "create"] {
            for heard in ["קרנף", "איזה קול עושה חרנף?"] {
                let original = json!({"action": action, "subject": "snail"});
                let mut args = original.clone();
                assert!(ground("sounds", &mut args, heard, &index, &mut false).is_none());
                assert_eq!(args, original);
            }
        }
    }

    #[test]
    fn ambiguous_aliases_compound_packs_and_one_edit_neighbors_preserve_the_proposal() {
        let index = packs();
        for (heard, subject) in [
            ("אייל", "hornet"),
            ("התכוונתי לאייל", "hornet"),
            ("fire", "fire_truck"),
            ("sea", "sea_lion"),
            ("אריה", "grasshopper"),
            ("ארבה", "lion"),
            ("איזה קול עושה קרנף?", "rhinoceros"),
            ("איזה קול עושה חרנף?", "rhinoceros"),
        ] {
            unchanged(&index, heard, subject);
        }
        index.mark_evicted("ram").unwrap();
        let mut args = json!({"subject": "snail"});
        assert!(ground("sounds.play", &mut args, "אייל", &index, &mut false).is_none());
        assert_eq!(args["subject"], "snail");
        index.mark_evicted("rhinoceros").unwrap();
        unchanged(&index, "איזה קול עושה קרנף?", "hornet");
        unchanged(&index, "איזה קול עושה חרנף?", "snail");
    }

    #[test]
    fn real_catalog_grounds_common_animals_and_never_hijacks_evicted_packs() {
        let raw = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packs/packs-catalog.toml"),
        )
        .unwrap();
        let doc: toml::Value = toml::from_str(&raw).unwrap();
        let index = PackIndex::open_in_memory().unwrap();
        for entry in doc["packs"].as_array().unwrap() {
            let id = entry["canonical_id"].as_str().unwrap();
            let title = entry["titles"]["en"].as_str().unwrap_or(id);
            let join_aliases = |lang: &str| {
                entry["aliases"]
                    .get(lang)
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default()
            };
            index
                .upsert(&PackRecord {
                    canonical_id: id.into(),
                    subject: id.replace('_', " "),
                    title: title.into(),
                    aliases_en: join_aliases("en"),
                    aliases_he: join_aliases("he"),
                    aliases_ru: join_aliases("ru"),
                    local_path: Some(format!("packs/{id}")),
                    ..Default::default()
                })
                .unwrap();
        }

        // All 16 single-word Hebrew/Russian names that also appear inside multi-word aliases
        // (e.g. sea_lion = ["אריה ים"]) must still ground uniquely when the model proposes hornet.
        for (heard, expected_subject) in [
            ("איזה קול עושה כלב?", "dog"),
            ("איזה קול עושה אריה?", "lion"),
            ("איזה קול עושה חזיר?", "pig"),
            ("איזה קול עושה צפרדע?", "frog"),
            ("איזה קול עושה שור?", "bull"),
            ("איזה קול עושה עורב?", "crow"),
            ("איזה קול עושה אופנוע?", "motorcycle"),
            ("איזה קול עושה גיטרה?", "guitar"),
            ("איזה קול עושה חשמלית?", "tram"),
            ("איזה קול עושה יער?", "forest"),
            ("איזה קול עושה ים?", "ocean waves"),
            ("как говорит лев?", "lion"),
            ("как говорит олень?", "deer"),
            ("как говорит мышь?", "mouse"),
            ("как говорит змея?", "snake"),
            ("как говорит свинка?", "pig"),
        ] {
            let mut args = json!({"action": "play", "subject": "hornet"});
            assert!(
                ground("sounds", &mut args, heard, &index, &mut false).is_none(),
                "{heard}"
            );
            assert_eq!(args["subject"], expected_subject, "{heard}");
        }

        // Words that only appear as tokens inside multi-word aliases must never falsely override.
        for bare in ["שלג", "часы", "שחור"] {
            unchanged(&index, bare, "hornet");
        }

        // Evicted packs must never be hijacked to a compound neighbor or blocked with a slip ask,
        // including Russian genitive forms like "какой голос у собаки?" against evicted `dog`.
        for (evicted_id, heard_list) in [
            ("lion", &["איזה קול עושה אריה?", "what sound does a lion make?"][..]),
            (
                "dog",
                &[
                    "איזה קול עושה כלב?",
                    "what sound does a dog make?",
                    "какой голос у собаки?",
                ][..],
            ),
            ("mouse", &["как говорит мышь?", "what sound does a mouse make?"][..]),
            ("pig", &["איזה קול עושה חזיר?", "what sound does a pig make?"][..]),
        ] {
            index.mark_evicted(evicted_id).unwrap();
            for heard in heard_list {
                unchanged(&index, heard, evicted_id);
            }
        }
    }

    #[test]
    fn a_single_slip_candidate_asks_once_per_turn_and_never_starts_playback() {
        let index = packs();
        index
            .set_variant_labels("rhinoceros", "calf, adult")
            .unwrap();
        let heard = "איזה קול עושה חרנף?";
        let mut guard = TurnToolLoopGuard::default();
        let original =
            json!({"action": "play", "subject": "hornet", "qualifier": "buzz", "lang": "he"});
        let mut args = original.clone();
        let receipt = ground(
            "sounds",
            &mut args,
            heard,
            &index,
            &mut guard.heard_sound_slip_blocked_in_turn,
        )
        .unwrap();
        assert_eq!(args, original);
        assert_eq!(receipt["ok"], true);
        assert_eq!(receipt["status"], "ambiguous_miss");
        for field in ["cache_hit", "rehydrated", "rehydrate_unavailable"] {
            assert_eq!(receipt[field], false);
        }
        assert_eq!(receipt["subject"], "hornet");
        assert_eq!(receipt["qualifier"], "buzz");
        assert_eq!(receipt["reply_lang"], "he");
        assert_eq!(receipt.get("presentation_id"), Some(&Value::Null));
        assert_eq!(receipt.get("create_job"), Some(&Value::Null));
        assert_eq!(
            receipt["candidates"],
            json!([{
                "id": "rhinoceros", "subject": "rhinoceros", "title": "rhinoceros",
                "custom": false, "variant_labels": ["calf", "adult"]
            }])
        );
        assert!(receipt["hint"].as_str().unwrap().contains("ask"));
        assert!(
            ground(
                "sounds",
                &mut args,
                heard,
                &index,
                &mut guard.heard_sound_slip_blocked_in_turn
            )
            .is_none()
        );
        assert_eq!(args, original);
        guard.reset();
        let mut args = json!({"subject": "snail"});
        let receipt = ground(
            "sounds.play",
            &mut args,
            heard,
            &index,
            &mut guard.heard_sound_slip_blocked_in_turn,
        )
        .unwrap();
        assert_eq!(receipt.get("qualifier"), Some(&Value::Null));
        assert_eq!(receipt["candidates"][0]["id"], "rhinoceros");
    }

    #[test]
    fn multiple_close_candidates_are_never_a_single_slip() {
        let index = packs();
        let (hits, _) = index.find_close_candidates_classified("ארצה", 4).unwrap();
        assert!(hits.len() > 1);
        unchanged(&index, "איזה קול עושה ארצה?", "snail");
    }
}
