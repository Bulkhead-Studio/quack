// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Shared-room response admission for the assistant and the synthetic dialogue runner.
//! One grant per turn. Voice activity and model output alone cannot authorize playback.
//! Keep the state text-free and let the bridge own the bounded buffer and device effects.

use crate::asr_filter::{AsrFilterOutcome, asr_match_text, classify_input_transcript};

pub const MAX_RECOGNITION_WAIT_MS: u64 = 800;
/// Silence after confirmed speech before the appliance can offer a local endpoint.
pub const LOCAL_COMMIT_SILENCE_MS: u32 = 1_000;

/// A provider can stream words, begin a reply and only then close the
/// transcript. The second window is for sealing those words only.
/// A silent or VAD-only turn still has the original 800 ms budget.
pub fn recognition_budget_ms(partial_words: bool) -> u64 {
    if partial_words {
        1_600
    } else {
        MAX_RECOGNITION_WAIT_MS
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Admission {
    #[default]
    Pending,
    Heard,
    NativeRequest,
    /// Only the exact read is authorized. Nothing can be spoken yet.
    LocalLookup,
    LocalReading,
    Noise,
    Aside,
}

impl Admission {
    /// Local silence can close a recognized question, never stand in for words.
    pub fn local_lookup(
        text: &str,
        spoken: &[String],
        followup: bool,
        awaiting_answer: bool,
    ) -> Self {
        if super::lookup::Question::parse(&super::spoken::key(text)).is_some()
            && admit(text, spoken, followup, awaiting_answer, false) == Self::Heard
        {
            Self::LocalLookup
        } else {
            Self::Pending
        }
    }

    pub fn is_local(self) -> bool {
        matches!(self, Self::LocalLookup | Self::LocalReading)
    }

    /// This constraint only narrows a local grant. Normal turns keep their own checks.
    pub fn conflicts_with_lookup(self, text: &str, name: &str, args: &serde_json::Value) -> bool {
        self == Self::LocalReading
            || (self == Self::LocalLookup
                && !super::lookup::Question::parse(&super::spoken::key(text))
                    .is_some_and(|q| q.matches(name, args)))
    }

    /// A result can arrive after the speaker has continued the question.
    pub fn confirm_reading(
        &mut self,
        text: &str,
        name: &str,
        args: &serde_json::Value,
        data: &serde_json::Value,
    ) {
        if *self == Self::LocalLookup
            && let Some(q) = super::lookup::Question::parse(&super::spoken::key(text))
            && q.matches(name, args)
            && q.read(data).is_some()
        {
            *self = Self::LocalReading;
        }
    }

    pub fn observe_words(&mut self, delta: &str) {
        if *self == Self::LocalReading && delta.chars().any(char::is_alphanumeric) {
            *self = Self::LocalLookup;
        }
    }

    /// A native handoff can precede the rest of a streamed user sentence.
    /// A rejected prefix keeps the bounded hold alive until the final arrives.
    /// Treating it as a rejected *utterance* would discard its own tool call.
    pub fn delegated_prefix(
        text: &str,
        spoken: &[String],
        followup: bool,
        awaiting_answer: bool,
    ) -> Self {
        match admit(text, spoken, followup, awaiting_answer, true) {
            Self::Noise | Self::Aside => Self::Pending,
            allowed => allowed,
        }
    }

    pub fn allows_reply(self) -> bool {
        matches!(self, Self::Heard | Self::NativeRequest | Self::LocalReading)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Heard => "heard",
            Self::NativeRequest => "delegated",
            Self::LocalLookup | Self::LocalReading => "local_lookup",
            Self::Noise => "noise",
            Self::Aside => "aside",
        }
    }
}

/// A completed answer is a weaker invitation than a fresh wake or a question.
/// A native delegation can carry the entire request independently of ASR.
pub fn admit(
    text: &str,
    spoken: &[String],
    followup: bool,
    awaiting_answer: bool,
    native_request: bool,
) -> Admission {
    if text.trim().is_empty() {
        return if native_request {
            Admission::NativeRequest
        } else {
            Admission::Pending
        };
    }
    let AsrFilterOutcome::Accepted(clean) = classify_input_transcript(text, spoken) else {
        return Admission::Noise;
    };
    if followup && !awaiting_answer && repeated_reaction(&clean) {
        return Admission::Noise;
    }
    if followup && !awaiting_answer && likely_room_statement(&clean) {
        return Admission::Aside;
    }
    if native_request {
        Admission::NativeRequest
    } else {
        Admission::Heard
    }
}

/// Some recognizers spell a repeated syllable as a real short word
/// (Hebrew בא or English go). Only a whole, changing coo pattern after
/// an answer is weak evidence. A name or command anywhere keeps the turn.
fn repeated_reaction(text: &str) -> bool {
    if text.len() > 160 || text.contains('?') || text.chars().any(char::is_numeric) {
        return false;
    }
    let key = asr_match_text(text).to_lowercase();
    let mut ba = 0;
    let mut coo = 0;
    let mut clipped = false;
    let mut previous = "";
    let mut repeats = 0;
    let mut words = key
        .split(|c: char| !c.is_alphabetic())
        .filter(|t| !t.is_empty())
        .peekable();
    while let Some(token) = words.next() {
        repeats += usize::from(previous == token);
        previous = token;
        match token {
            "באא" | "bah" => ba += 1,
            // Joined ga-ga can be a name, including in an artist request.
            "ga" | "га" | "gah" | "גוו" | "גוג" | "агу" | "agoo" | "agu" => coo += 1,
            "googo" => coo += 2,
            // A split vowel in "а гу" is only weak evidence inside a
            // repeated two-part reaction. Never drop an isolated word.
            _ if ba >= 2
                && coo >= 1
                && matches!(
                    (token, words.peek().copied()),
                    ("а", Some("гу")) | ("a", Some("goo" | "gu")) | ("א", Some("גו"))
                ) => {}
            // A clipped consonant can also be a word. Only count it in a
            // longer pattern with two repetitions and both syllable groups.
            "בב" | "בו" => {
                ba += 1;
                clipped = true;
            }
            "גב" | "גוב" | "גג" => {
                coo += 1;
                clipped = true;
            }
            _ => {
                // The same syllable may be joined, hyphenated or spaced.
                // Consume the complete word or leave the whole utterance alone.
                let copies = |units: &[&str]| {
                    units.iter().find_map(|&s| {
                        token
                            .trim_start_matches(s)
                            .is_empty()
                            .then(|| token.len() / s.len())
                    })
                };
                if let Some(n) = copies(&["בא", "בה", "ba", "ба"]) {
                    ba += n;
                } else if let Some(n) = copies(&["goo", "gu", "go", "גו", "גה", "גא", "гу"])
                {
                    coo += n;
                } else {
                    return false;
                }
            }
        }
    }
    ba >= 2 && coo >= 2 && (!clipped || (ba + coo >= 5 && repeats >= 2))
}

/// Limit this veto to evidence of a declarative aside. A score based solely on
/// length, intensity or the absence of a wake word would discard real commands.
fn likely_room_statement(clean: &str) -> bool {
    if clean.contains('?') || clean.chars().any(|c| c.is_ascii_digit()) {
        return false;
    }
    let lower = asr_match_text(clean).to_lowercase();
    let words: Vec<_> = lower
        .split(|c: char| !c.is_alphabetic())
        .filter(|s| !s.is_empty())
        .collect();
    if words.len() < 4
        || words.iter().any(|w| {
            matches!(
                *w,
                "quack"
                    | "קוואק"
                    | "квак"
                    | "please"
                    | "בבקשה"
                    | "пожалуйста"
                    | "you"
                    | "your"
                    | "ты"
                    | "тебя"
                    | "вы"
                    | "אתה"
                    | "אותך"
                    | "שלך"
                    | "help"
                    | "remember"
                    | "remind"
                    | "play"
                    | "set"
                    | "tell"
                    | "show"
                    | "stop"
                    | "תזכור"
                    | "תזכר"
                    | "תזכיר"
                    | "תנגן"
                    | "תשמיע"
                    | "תראה"
                    | "תפסיק"
                    | "תפעיל"
                    | "תגיד"
                    | "напомни"
                    | "запомни"
                    | "включи"
                    | "поставь"
                    | "скажи"
                    | "покажи"
                    | "останови"
            )
        })
    {
        return false;
    }
    // Skip a bounded adverb only where it modifies the statement verb,
    // keeping all the original request and question exceptions above.
    let [first, rest @ ..] = words.as_slice() else {
        return false;
    };
    let verb = match rest {
        ["только", "что", v, ..] | ["just" | "already" | "уже" | "כבר", v, ..] => *v,
        [v, ..] => *v,
        [] => return false,
    };
    match *first {
        "i" | "we" | "they" | "he" | "she" => matches!(
            verb,
            "put"
                | "left"
                | "went"
                | "told"
                | "brought"
                | "took"
                | "finished"
                | "cleaned"
                | "moved"
                | "washed"
                | "sent"
                | "made"
                | "packed"
                | "bought"
                | "dropped"
        ),
        "я" | "мы" | "он" | "она" | "они" => {
            let stem = verb.trim_end_matches(['а', 'и', 'о']);
            stem.chars().count() >= 3
                && stem.ends_with('л')
                && !matches!(stem, "хотел" | "забыл" | "просил" | "сказал" | "имел")
        }
        _ => {
            let verb = if matches!(*first, "אני" | "אנחנו" | "כבר") {
                verb
            } else {
                *first
            };
            verb.chars().all(|c| ('א'..='ת').contains(&c))
                && (verb.chars().count() >= 5 || matches!(verb, "שמתי" | "קמתי"))
                && verb.ends_with("תי")
                && !matches!(
                    verb,
                    "רציתי"
                        | "התכוונתי"
                        | "ביקשתי"
                        | "בקשתי"
                        | "אמרתי"
                        | "שאלתי"
                        | "שכחתי"
                        | "טעיתי"
                )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_weather_needs_a_home_reading_for_the_unrevised_question() {
        use serde_json::json;
        let question = "How warm is it outside?";
        let mut grant = Admission::local_lookup(question, &["en".into()], false, false);
        let get = json!({"action":"get"});
        assert!(!grant.conflicts_with_lookup(question, "weather", &get));
        assert!(grant.conflicts_with_lookup(
            question,
            "weather",
            &json!({"action":"get","city":"London"})
        ));
        assert!(!grant.allows_reply());
        let mut data = json!({"available":true,"is_home":false,"temperature":24,"unit":"°C"});
        grant.confirm_reading(question, "weather", &get, &data);
        assert!(!grant.allows_reply());
        data["is_home"] = json!(true);
        grant.confirm_reading(question, "weather", &get, &data);
        grant.observe_words("?");
        assert!(grant.allows_reply());
        assert!(grant.conflicts_with_lookup(question, "weather", &get));
        grant.observe_words(" in London");
        assert!(!grant.allows_reply());
    }

    #[test]
    fn named_song_requests_allow_foreign_spellings_within_household_commands() {
        let langs = ["en".to_owned(), "he".to_owned(), "ru".to_owned()];
        for request in [
            "Play Étoile by Brönd",
            "תנגן את Étoile של Brönd",
            "Включи Étoile от Brönd",
        ] {
            assert_eq!(admit(request, &langs, true, false, false), Admission::Heard);
        }
        assert_eq!(
            admit("Qué tal estás", &langs, true, false, false),
            Admission::Noise
        );
    }

    #[test]
    fn ambiguous_short_words_need_a_full_reaction_pattern_after_a_statement() {
        let langs = ["en".into(), "he".into(), "ru".into()];
        for text in [
            "בא בא בא גו גו גא",
            "באבא גוגו גה",
            "ba ba go go gah",
            "баба гу агу",
        ] {
            assert_eq!(
                admit(text, &langs, true, false, false),
                Admission::Noise,
                "{text}"
            );
        }
        for text in [
            "בא",
            "בא בא בא",
            "באבא",
            "אבא גו גו",
            "בא בא נגן גו גו",
            "go go",
            "go go go",
            "play Gaga",
            "go go ba ba stop",
            "Gaga ба ба ба",
            "Гага ба ба ба",
            "баба",
            "баба гу гу стоп",
        ] {
            assert_eq!(
                admit(text, &langs, true, false, false),
                Admission::Heard,
                "{text}"
            );
        }
    }

    #[test]
    fn coo_segmentation_does_not_grant_a_followup_but_real_words_do() {
        let langs = ["en".into(), "he".into(), "ru".into()];
        for (reaction, command) in [
            ("Ба ба ба, гу гу, а гу.", "ещё"),
            ("Бабаба гугу а-гу.", "стоп"),
            ("ba-ba ba goo goo a goo", "again"),
            ("ba ba ba googo agoo", "pause"),
            ("בא בא בא גו גו א גו", "עוד"),
            ("באבאבא גוגו א-גו", "תפסיק"),
        ] {
            assert_eq!(
                admit(reaction, &langs, true, false, false),
                Admission::Noise,
                "{reaction}"
            );
            assert_eq!(
                Admission::delegated_prefix(reaction, &langs, true, false),
                Admission::Pending
            );
            for utterance in [
                format!("{reaction} {command}"),
                format!("{command} {reaction}"),
            ] {
                assert_eq!(
                    admit(&utterance, &langs, true, false, false),
                    Admission::Heard,
                    "{utterance}"
                );
            }
        }
    }

    #[test]
    fn clipped_repetitions_need_both_sound_groups_and_a_completed_statement() {
        let langs = ["en".into(), "he".into(), "ru".into()];
        // Two short bursts separated by a change in consonant. A recognizer can
        // double the consonant or attach a stray final bet to each syllable.
        for pattern in [
            "בה בה בה, גב גב גה",
            "בּב בּב בה, גו גו גו",
            "בא בא בא גוב גוב",
        ] {
            assert_eq!(
                admit(pattern, &langs, true, false, false),
                Admission::Noise,
                "{pattern}"
            );
            assert_eq!(
                Admission::delegated_prefix(pattern, &langs, true, false),
                Admission::Pending
            );
            for (followup, asked) in [(false, false), (true, true)] {
                assert_eq!(
                    admit(pattern, &langs, followup, asked, false),
                    Admission::Heard
                );
            }
            for extra in [
                "כן",
                "אבא",
                "בוא",
                "בוב",
                "שוב",
                "די",
                "עוד",
                "ברווז",
                "Gaga",
                "да",
                "2",
            ] {
                assert_eq!(
                    admit(&format!("{pattern} {extra}"), &langs, true, false, false),
                    Admission::Heard,
                    "{extra}"
                );
            }
        }
        for answer in [
            "גב",
            "בו",
            "בא בא גב גב",
            "בוב בוב בוב גו גו",
            "אבא אבא גו גו גו",
            "בוא בוא בוא גו גו גו",
            "בו בו בו",
            "בה בה בה גב גב גה?",
            "הגב שלי כואב",
        ] {
            assert_eq!(
                admit(answer, &langs, true, false, false),
                Admission::Heard,
                "{answer}"
            );
        }
    }

    #[test]
    fn marked_babble_holds_a_prefix_and_a_real_word_reopens_the_turn() {
        let langs = ["en".into(), "he".into(), "ru".into()];
        for coo in ["גּוּ־גּוּ־גָּה", "А\u{301}гу-а\u{301}гу", "ba גּוּ га"]
        {
            assert_eq!(admit(coo, &langs, true, false, false), Admission::Noise);
            assert_eq!(admit(coo, &langs, false, true, true), Admission::Noise);
            assert_eq!(
                Admission::delegated_prefix(coo, &langs, false, false),
                Admission::Pending
            );
            let request = format!("{coo} כֵּן");
            assert_eq!(
                admit(&request, &langs, true, false, false),
                Admission::Heard
            );
            assert_eq!(
                admit(&request, &langs, false, false, true),
                Admission::NativeRequest
            );
        }
    }

    #[test]
    fn closed_answer_never_invites_other_peoples_conversation() {
        let langs = ["en".into(), "he".into(), "ru".into()];
        for text in [
            "They brought the bags upstairs.",
            "אני סידרתי את השולחן.",
            "Он закрыл окно в спальне.",
            "We already brought the groceries upstairs.",
            "I just washed the last glass.",
            "כבר שמתי את הקניות בארון.",
            "אני כבר שמתי את האוכל על השולחן",
            "Мы уже отнесли пакеты наверх.",
            "Я только что помыла чашки.",
            "אֲנִי סִידַּרְתִּי אֶת הַשֻּׁלְחָן.",
            "כְּבָר שַׂמְתִּי אֶת־הַכְּלִים בָּאָרוֹן.",
            "Я то\u{301}лько что помы\u{301}ла ча\u{301}шки.",
        ] {
            assert_eq!(admit(text, &langs, true, false, false), Admission::Aside);
            assert_eq!(admit(text, &langs, true, true, false), Admission::Heard);
            assert_eq!(admit(text, &langs, false, false, false), Admission::Heard);
        }
        for text in [
            "How do I put this together?",
            "I left my umbrella, will it rain?",
            "I need a new timer",
            "Quack, I put my keys upstairs",
            "I meant the acoustic recording",
            "I already asked you to stop",
            "Where did I put my phone",
            "כבר ביקשתי שיר אחר",
            "אני כבר רוצה לשמוע סיפור",
            "Я уже просил другую песню",
            "No, the original",
            "Again",
            "stop",
            "רציתי לשמוע שיר אחר",
            "אני שכחתי מה השעה",
            "תזכור שסידרתי את השולחן",
            "טעיתי, זה השיר השני",
            "כלב",
            "עוד",
            "כן",
            "Я хотел послушать другую версию",
            "Я забыл который час",
            "Я купил молоко, запомни это",
            "Я купил молоко, запо\u{301}мни это",
            "כְּבָר בִּקַּשְׁתִּי שִׁיר אַחֵר",
            "אֲנִי שַׂמְתִּי אֶת הַסֵּפֶר, תִּזְכֹּר אֶת זֶה",
            "Ещё",
            "да",
            "нет",
        ] {
            assert_eq!(
                admit(text, &langs, true, false, false),
                Admission::Heard,
                "{text}"
            );
        }
        assert_eq!(admit("", &langs, true, false, false), Admission::Pending);
        assert_eq!(
            admit("", &langs, true, false, true),
            Admission::NativeRequest
        );
        assert_eq!(
            admit("ba ba ba", &langs, false, true, true),
            Admission::Noise
        );
    }
}
