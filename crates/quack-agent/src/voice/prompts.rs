// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Small, immutable speech clips for built-in games and exact tool receipts.
//! Reading keys come from validated local values. Keep the other scripts
//! separate so neither a title nor provider text can choose a reading.
//! Grok uses the verified sound scripts with the live session voice.

use serde::Deserialize;
use std::sync::LazyLock;

pub(super) const MAX_SECONDS: usize = 3;
const DATA: &[u8] = include_bytes!("../../assets/spoken/clips.bin");
static INDEX: LazyLock<Vec<Prompt>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../assets/spoken/manifest.json")).unwrap_or_default()
});

#[derive(Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Game,
    Timer,
    Sound,
    Reading,
}

#[derive(Deserialize)]
struct Prompt {
    kind: Kind,
    lang: String,
    name: String,
    text: String,
    #[serde(default)]
    receipt: Option<String>,
    start: usize,
    size: usize,
    sha256: String,
}

impl Prompt {
    fn clip(&self) -> Option<&'static [u8]> {
        let slice = DATA.get(self.start..self.start.checked_add(self.size)?)?;
        (crate::security::sha256_hex(slice) == self.sha256).then_some(slice)
    }
}

/// Return the matching spoken script and its original Opus recording together.
pub fn game(lang: &str, name: &str) -> Option<(&'static str, &'static [u8])> {
    let p = INDEX
        .iter()
        .find(|p| p.kind == Kind::Game && p.lang == lang && p.name == name)?;
    Some((&p.text, p.clip()?))
}

/// An unfamiliar title (including a generated one) is data, never a script.
/// Preserve normal continuations for compound answers and unsupported languages.
pub(crate) fn device_reply_plan(
    answered: &[(String, String, serde_json::Value)],
) -> super::ToolReplyPlan {
    use super::ToolReplyPlan;
    let plan = super::classify_tool_response_batch(answered);
    let ToolReplyPlan::SoundLeadIn { ref text } = plan else {
        return plan;
    };
    // The classifier uses the last non-silent sound in presentation order.
    let lang = answered
        .iter()
        .rev()
        .find(|(_, _, val)| !super::is_silent_tool_response_payload(val))
        .and_then(|(_, _, val)| val["reply_lang"].as_str());
    match verified_sound_lead_in(text, lang) {
        Some(text) => ToolReplyPlan::SoundLeadIn { text: text.into() },
        None => ToolReplyPlan::Continue,
    }
}

/// Return only a shipped script, including the neutral fallback for unknown titles.
/// No recording is loaded or decoded when verifying text for a live voice.
pub(crate) fn verified_sound_lead_in(text: &str, lang: Option<&str>) -> Option<&'static str> {
    let lang = lang.map(crate::state::normalize_lang_tag);
    let mut generic = None;
    for p in INDEX.iter().filter(|p| p.kind == Kind::Sound) {
        let script = p.receipt.as_deref().unwrap_or(&p.text);
        if lang.as_ref().is_none_or(|l| l == &p.lang) && script == text {
            return Some(script);
        }
        if p.lang == lang.as_deref().unwrap_or("en") && p.name == "generic" {
            generic = Some(script);
        }
    }
    generic
}

/// Only trusted, settled actions may call this. Match the entire reply, including
/// every digit and the unit. No fuzzy matching or duration inference here.
pub(crate) fn receipt(kind: Kind, text: &str) -> Option<Vec<u8>> {
    let p = INDEX.iter().find(|p| {
        matches!(p.kind, Kind::Sound | Kind::Timer)
            && p.kind == kind
            && p.receipt.as_deref().unwrap_or(&p.text) == text
    })?;
    decode(p)
}

pub(super) fn reading(lang: &str, key: &str) -> Option<Vec<u8>> {
    let part = INDEX
        .iter()
        .find(|p| p.kind == Kind::Reading && p.lang == lang && p.name == key)?;
    decode(part)
}

fn decode(p: &Prompt) -> Option<Vec<u8>> {
    let (samples, rate) = crate::cloud_media::decode_ogg_to_mono_f32(p.clip()?.to_vec()).ok()?;
    if rate != 48_000 || samples.len() > MAX_SECONDS * 48_000 {
        return None;
    }
    // Opus carries a mono 24 kHz source. Low pass before returning to the
    // voice mixer's 24 kHz clock. Bound both the queue and peak amplitude.
    let mut pcm = Vec::with_capacity(samples.len());
    for (i, pair) in samples.chunks_exact(2).enumerate() {
        let prev = samples[(i * 2).saturating_sub(1)];
        let s = (prev + pair[0] * 2. + pair[1]) * 0.25;
        pcm.extend_from_slice(&((s * f32::from(i16::MAX)).round() as i16).to_le_bytes());
    }
    Some(pcm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_script_is_unique_bounded_and_decodes_to_audible_unclipped_speech() {
        let mut keys = std::collections::HashSet::new();
        let mut longest = std::collections::HashMap::new();
        let mut pos = 0;
        for p in INDEX.iter() {
            assert_eq!(pos, p.start);
            pos += p.size;
            assert!(matches!(p.lang.as_str(), "en" | "he" | "ru"));
            assert!(keys.insert((&p.lang, &p.name, std::mem::discriminant(&p.kind))));
            let (samples, rate) =
                crate::cloud_media::decode_ogg_to_mono_f32(p.clip().unwrap().to_vec()).unwrap();
            assert_eq!(rate, 48_000);
            assert!((rate as usize / 4..=rate as usize * 8).contains(&samples.len()));
            assert!(samples.iter().all(|v| v.is_finite() && v.abs() < 0.999));
            assert!(samples.iter().filter(|v| v.abs() > 0.025).count() > 600);
            if p.kind == Kind::Reading {
                assert!(samples.len() <= MAX_SECONDS * 48_000);
                let (hour, minute) = longest.entry(&p.lang).or_insert((0, 0));
                if p.name.starts_with("hour") {
                    *hour = samples.len().max(*hour);
                } else if p.name.starts_with("minute") {
                    *minute = samples.len().max(*minute);
                }
            }
        }
        // The longest pair bounds every clock without decoding 4,320 answers.
        for (lang, (hour, minute)) in longest {
            assert!(hour + minute <= MAX_SECONDS * 48_000, "{lang}");
        }
        assert_eq!(pos, DATA.len());
        for lang in ["en", "he", "ru"] {
            for name in [
                "quiz", "ear", "memory", "story", "pond", "meadow", "ending", "victory",
            ] {
                assert!(game(lang, name).is_some(), "missing {lang}/{name}");
            }
        }
    }

    #[test]
    fn fallback_for_unknown_sounds_uses_only_recorded_localized_words() {
        use super::super::ToolReplyPlan;
        use serde_json::json;
        for lang in ["en", "he", "ru"] {
            let synthetic = json!({"status":"replaying","reply_lang":lang,
                "presentation":{"playing":true,"presentation_id":1,"title":"sounds.play({})"}});
            let result = ("c".into(), "sounds.replay".into(), synthetic);
            let ToolReplyPlan::SoundLeadIn { text } = device_reply_plan(&[result.clone()]) else {
                panic!("expected verified introduction");
            };
            assert_eq!(text, super::super::format_sound_lead_in("", Some(lang)));
            assert!(receipt(Kind::Sound, &text).is_some());
            let query = ("q".into(), "clock".into(), json!({"time":"12:00"}));
            assert_eq!(device_reply_plan(&[result, query]), ToolReplyPlan::Continue);
        }
    }

    #[test]
    fn exact_receipts_only_and_game_scripts_are_disjoint() {
        for text in [
            "Here's a duck.",
            "הנה ברווז.",
            "Вот утка.",
            "Here's a dog.",
            "הנה כלב.",
            "Вот собака.",
        ] {
            let pcm = receipt(Kind::Sound, text).unwrap();
            assert!((12000..=144000).contains(&pcm.len()));
            assert!(
                pcm.chunks_exact(2)
                    .any(|f| i16::from_le_bytes([f[0], f[1]]).unsigned_abs() > 1024)
            );
            assert!(receipt(Kind::Timer, text).is_none());
        }
        assert!(receipt(Kind::Timer, "Timer paused.").is_some());
        assert!(receipt(Kind::Timer, "Timer paused. Timer set.").is_none());
        assert!(receipt(Kind::Sound, "Here's a duck!").is_none());
        assert!(receipt(Kind::Game, game("en", "quiz").unwrap().0).is_none());
        assert!(game("en", "duck").is_none());
        assert!(game("fr", "quiz").is_none());
    }
}
