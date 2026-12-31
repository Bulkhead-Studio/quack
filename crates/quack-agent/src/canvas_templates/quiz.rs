// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Deal locally from installed recordings. Keep picture recency separate from
//! clue frequency so seeing a distractor never costs it a turn as the answer.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};

use super::{
    ChoiceOption, ChoiceQuizPack, FastPackPayload, MemoryPair, PackSearchHit, QuizRound,
    installed_sound, local, music_patterns, normalize_canvas_lang, sound_hint, sound_opening,
};

const CATEGORIES: [&str; 3] = ["animals", "vehicles", "instruments"];
const WIDTH: usize = 4;

#[derive(Clone, Debug, Default)]
struct Usage {
    category: &'static str,
    clues: u64,
    shown: u64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct QuizHistory {
    usage: HashMap<String, Usage>,
    turn: u64,
    last_category: Option<&'static str>,
    opening: Option<(String, usize)>,
    pub category: Option<&'static str>,
    pub distinct_pictures: usize,
}

// Do not ask a child to distinguish overlapping names or virtually identical
// calls. Members can still be clues on separate boards.
fn family(id: &str) -> &str {
    match id {
        "acoustic_guitar" | "electric_guitar" | "bass_guitar" => "guitar",
        "snare_drum" | "steel_drum" => "drums",
        "steam_train" | "subway" | "tram" => "train",
        "school_bus" => "bus",
        "dump_truck" | "garbage_truck" => "truck",
        "fire_truck" | "ambulance" | "police_car" => "siren",
        "jet" => "airplane",
        "race_car" | "car_horn" => "car",
        "ship" | "tugboat" | "sailboat" => "boat",
        "portuguese_water_dog" => "dog",
        "bull" => "cow",
        "ram" => "sheep",
        "bullfrog" | "toad" => "frog",
        "chick" | "rooster" => "chicken",
        _ => id,
    }
}

struct Pool<'a> {
    category: &'static str,
    hits: Vec<&'a PackSearchHit>,
    cards: Vec<MemoryPair>,
    labels: HashSet<String>,
    width: usize,
    reserved: usize,
}

impl Pool<'_> {
    // Read manifests and validate audio lazily, never scan the entire library
    // on every Play Again. The first four valid cards are reserved as clues.
    fn draw(&mut self, lang: &str) -> bool {
        while let Some(hit) = self.hits.pop() {
            let Some(card) = installed_sound(hit, lang, Some(self.category)) else {
                continue;
            };
            if self
                .labels
                .insert(crate::pack_index::normalize_exact_phrase(&card.label))
            {
                self.cards.push(card);
                return true;
            }
        }
        false
    }

    fn round(
        &mut self,
        index: usize,
        start: u64,
        lang: &str,
        history: &mut QuizHistory,
        shuffle: &RandomState,
    ) -> QuizRound {
        let mut choices = vec![option(&self.cards[index])];
        let mut candidates: Vec<_> = (0..self.cards.len()).collect();
        candidates.sort_by_cached_key(|&i| {
            let card = &self.cards[i];
            (
                history.last_shown(&card.id),
                i > index && i < self.reserved,
                shuffle.hash_one((index, &card.id)),
            )
        });
        let add = |choices: &mut Vec<ChoiceOption>, card: &MemoryPair| {
            if choices.len() < WIDTH && !choices.iter().any(|c| family(&c.id) == family(&card.id)) {
                choices.push(option(card));
            }
        };
        // Save upcoming clues and avoid faces already on a board in this
        // game. A similar face may force another draw (e.g. bus/school bus).
        for &i in &candidates {
            let card = &self.cards[i];
            if i >= self.reserved && history.last_shown(&card.id) <= start {
                add(&mut choices, card);
            }
        }
        while choices.len() < WIDTH && self.draw(lang) {
            add(&mut choices, self.cards.last().unwrap());
        }
        // A small library can run out of new faces. Prefer the least recent
        // compatible ones, saving future clues when recency is tied.
        for i in candidates {
            add(&mut choices, &self.cards[i]);
        }
        let answer = &self.cards[index];
        history.turn += 1;
        for card in &choices {
            let usage = history.usage.entry(card.id.clone()).or_default();
            usage.category = self.category;
            usage.shown = history.turn;
        }
        history.usage.get_mut(&answer.id).unwrap().clues += 1;
        history.last_category = Some(self.category);
        let prompt = match self.category {
            "animals" => local(
                lang,
                "Which animal makes this sound?",
                "איזו חיה משמיעה את הקול הזה?",
                "Какое животное издаёт этот звук?",
            ),
            "vehicles" => local(
                lang,
                "Which vehicle did you hear?",
                "איזה כלי רכב שמעתם?",
                "Какой транспорт ты слышишь?",
            ),
            _ => local(
                lang,
                "Which instrument did you hear?",
                "איזה כלי נגינה שמעתם?",
                "Какой инструмент звучит?",
            ),
        };
        QuizRound {
            id: format!("round-{}", history.turn),
            prompt: prompt.into(),
            hint: sound_hint(answer, lang),
            audio_cue: answer.audio_cue.clone(),
            image_uri: None,
            choices,
            correct_choice_id: answer.id.clone(),
        }
    }
}

fn option(card: &MemoryPair) -> ChoiceOption {
    ChoiceOption {
        id: card.id.clone(),
        label: card.label.clone(),
        sublabel: String::new(),
        emoji: card.emoji.clone(),
        image_uri: card.image_uri.clone(),
        audio_cue: None,
    }
}

impl QuizHistory {
    fn last_shown(&self, id: &str) -> u64 {
        self.usage.get(id).map_or(0, |u| u.shown)
    }

    // Prefer new pictures, shuffle older pictures together and put the last
    // game's pictures at the back. Exact timestamps would replay old deals.
    fn recency(&self, id: &str) -> u8 {
        match self.last_shown(id) {
            0 => 0,
            turn if self.turn - turn < WIDTH as u64 => 2,
            _ => 1,
        }
    }

    pub(crate) fn deal(
        &mut self,
        packs: &[PackSearchHit],
        lang: &str,
        category: Option<&str>,
    ) -> Result<FastPackPayload, String> {
        let lang = normalize_canvas_lang(lang);
        let theme = match category {
            None | Some("mixed") => None,
            Some(raw) => Some(
                CATEGORIES
                    .into_iter()
                    .find(|c| *c == raw)
                    .ok_or("unsupported Guess the Sound category")?,
            ),
        };
        // Bound history to the current library while retaining other themes
        // on a category-specific lookup.
        let current: HashSet<_> = packs.iter().map(|p| p.canonical_id.as_str()).collect();
        self.usage.retain(|id, usage| {
            theme.is_some_and(|category| category != usage.category)
                || current.contains(id.as_str())
        });
        let start = self.turn;
        let shuffle = RandomState::new();
        let mut pools = vec![];
        for category in CATEGORIES {
            if theme.is_some_and(|c| c != category) {
                continue;
            }
            let mut hits: Vec<_> = packs
                .iter()
                .filter(|p| p.local_cached && p.category == category)
                .collect();
            hits.sort_by_cached_key(|hit| {
                let id = &hit.canonical_id;
                std::cmp::Reverse((
                    self.usage.get(id).map_or(0, |u| u.clues),
                    self.opening.as_ref().is_some_and(|(last, _)| last == id),
                    self.recency(id),
                    shuffle.hash_one(id),
                ))
            });
            let mut pool = Pool {
                category,
                hits,
                cards: vec![],
                labels: HashSet::new(),
                width: 0,
                reserved: 0,
            };
            let mut groups = HashSet::new();
            while groups.len() < WIDTH && pool.draw(lang) {
                groups.insert(family(&pool.cards.last().unwrap().id).to_owned());
            }
            pool.width = groups.len();
            if pool.width >= 2 {
                pools.push(pool);
            }
        }
        let width = pools.iter().map(|p| p.width).max().unwrap_or(0);
        pools.retain(|p| p.width == width);
        self.category = theme;
        if pools.is_empty() && theme.is_some() {
            return Err(local(
                lang,
                "This quiz needs at least two different installed sounds in that category.",
                "לחידון דרושים לפחות שני צלילים שונים מהקטגוריה הזאת.",
                "Для викторины нужны как минимум два разных звука этой категории.",
            )
            .into());
        }
        let quiz = if pools.is_empty() {
            counting_quiz(lang, self.opening.as_ref(), &shuffle)
        } else {
            // Pick each round independently so the set and order of themes
            // vary too. Count the picks before dealing to save future clues.
            let mut previous = self.last_category;
            let mut plan = Vec::with_capacity(width);
            for i in 0..width {
                let (pool, picked) = pools
                    .iter_mut()
                    .enumerate()
                    .min_by_key(|(_, p)| {
                        (
                            previous == Some(p.category),
                            shuffle.hash_one((i, p.category)),
                        )
                    })
                    .unwrap();
                previous = Some(picked.category);
                plan.push((pool, picked.reserved));
                picked.reserved += 1;
            }
            for pool in &mut pools {
                pool.hits.sort_by_cached_key(|hit| {
                    std::cmp::Reverse((
                        self.recency(&hit.canonical_id),
                        shuffle.hash_one((&hit.canonical_id, "picture")),
                    ))
                });
            }
            let mut rounds = Vec::with_capacity(width);
            let mut slots: Vec<_> = (0..width).collect();
            slots.sort_by_cached_key(|s| shuffle.hash_one(s));
            if self
                .opening
                .as_ref()
                .is_some_and(|(_, slot)| *slot == slots[0])
            {
                slots.swap(0, 1);
            }
            for (i, slot) in slots.into_iter().enumerate() {
                let (pool, index) = plan[i];
                let mut round = pools[pool].round(index, start, lang, self, &shuffle);
                round.choices[1..].sort_by_cached_key(|c| shuffle.hash_one((i, &c.id)));
                round.choices.swap(0, slot);
                rounds.push(round);
            }
            ChoiceQuizPack {
                title: local(lang, "Guess the Sound", "נחשו את הקול", "Угадай звук").into(),
                subtitle: local(
                    lang,
                    "Listen, then say a name or number, or tap.",
                    "הקשיבו, אמרו שם או מספר או לחצו על התשובה.",
                    "Послушай и назови ответ или номер либо нажми на картинку.",
                )
                .into(),
                lang: lang.into(),
                age_band: "early".into(),
                host_mode: "sfx_only".into(),
                character_id: Some("alfred".into()),
                rounds,
            }
        };
        self.opening = sound_opening(&quiz);
        self.distinct_pictures = quiz
            .rounds
            .iter()
            .flat_map(|r| &r.choices)
            .filter(|c| c.image_uri.is_some())
            .map(|c| &c.id)
            .collect::<HashSet<_>>()
            .len();
        Ok(FastPackPayload::ChoiceQuiz(quiz))
    }
}

fn counting_quiz(
    lang: &str,
    previous: Option<&(String, usize)>,
    shuffle: &RandomState,
) -> ChoiceQuizPack {
    let sounds = music_patterns(lang);
    let choices: Vec<_> = sounds.iter().map(option).collect();
    let mut rounds: Vec<_> = sounds
        .iter()
        .enumerate()
        .map(|(idx, p)| QuizRound {
            id: format!("round-{}", idx + 1),
            prompt: local(
                lang,
                "Which tune did you hear?",
                "איזו מנגינה שמעתם?",
                "Какая мелодия прозвучала?",
            )
            .into(),
            hint: local(
                lang,
                "Listen again and tap along with each note.",
                "הקשיבו שוב והקישו עם כל צליל.",
                "Послушай ещё раз и хлопни на каждую ноту.",
            )
            .into(),
            audio_cue: p.audio_cue.clone(),
            image_uri: None,
            choices: choices.clone(),
            correct_choice_id: p.id.clone(),
        })
        .collect();
    rounds.sort_by_cached_key(|r| shuffle.hash_one(&r.correct_choice_id));
    if previous.is_some_and(|(id, _)| rounds[0].correct_choice_id == *id) {
        rounds.swap(0, 1);
    }
    ChoiceQuizPack {
        title: local(
            lang,
            "Musical Patterns",
            "דפוסים מוזיקליים",
            "Музыкальные узоры",
        )
        .into(),
        subtitle: local(
            lang,
            "Listen and count the notes.",
            "הקשיבו וספרו את הצלילים.",
            "Послушай и сосчитай ноты.",
        )
        .into(),
        lang: lang.into(),
        age_band: "early".into(),
        host_mode: "sfx_only".into(),
        character_id: Some("alfred".into()),
        rounds,
    }
}
