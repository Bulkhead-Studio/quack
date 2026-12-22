// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Tells the spoken introduction of a Sound Pack from the noise around it.
//! WHY: ChatGPT's voice arrives inside a hiss of -80 to -41 dBFS. Counted as speech, 40 ms of it
//! released a recording before anyone had announced it, and 700 ms of it held back the next one.

use super::{ASSISTANT_COMMENTARY_CAPTION_QUIET_CLOSE, ASSISTANT_STREAM_QUIET_CLOSE, normalize_utterance_key};
use std::time::{Duration, Instant};

/// Mean square of -36 dBFS over one 20 ms packet. Words measure about -25.
const SPEECH_POWER: u64 = 270_000;
/// -50 dBFS, for a voice so quiet that its captions arrive long before any packet counts as speech.
const FAINT_SPEECH_POWER: u64 = 10_700;
const FAINT_AFTER: Duration = Duration::from_millis(800);
/// The onset of a word can precede the first packet that counts.
const PRE_ROLL_SAMPLES: usize = 2_400;
/// Every word has been said, so a short silence is the end.
const QUIET_CLOSE: Duration = Duration::from_millis(300);

#[derive(Default)]
pub(super) struct LeadIn {
    phrase: String,
    caption: String,
    caption_began: Option<Instant>,
    caption_at: Option<Instant>,
    /// Which of the last five packets were loud, newest first.
    loud: u8,
    spoke_at: Option<Instant>,
    pre_roll: Vec<i16>,
}

impl LeadIn {
    pub fn new(phrase: &str) -> Self {
        Self { phrase: normalize_utterance_key(phrase), ..Self::default() }
    }

    pub fn caption(&mut self, delta: &str, now: Instant) {
        self.caption.push_str(delta);
        self.caption_began.get_or_insert(now);
        self.caption_at = Some(now);
    }

    /// Audio to play now. Noise before the first word is not.
    pub fn hear(&mut self, pcm: &[i16], now: Instant) -> Option<Vec<i16>> {
        let faint = self.caption_began.is_some_and(|at| now >= at + FAINT_AFTER);
        let floor = if self.spoke_at.is_none() && faint { FAINT_SPEECH_POWER } else { SPEECH_POWER };
        let power = pcm.iter().map(|&s| (i64::from(s) * i64::from(s)) as u64).sum::<u64>();
        let loud = power / pcm.len().max(1) as u64 >= floor;
        self.loud = (self.loud << 1 | u8::from(loud)) & 0b1_1111;
        // One click is not a word, and one soft packet does not end it.
        let needed = if self.spoke_at.is_some() { 2 } else { 3 };
        if loud && self.loud.count_ones() >= needed {
            self.spoke_at = Some(now);
        }
        self.pre_roll.extend_from_slice(pcm);
        if self.spoke_at.is_none() {
            let extra = self.pre_roll.len().saturating_sub(PRE_ROLL_SAMPLES);
            self.pre_roll.drain(..extra);
            return None;
        }
        Some(std::mem::take(&mut self.pre_roll))
    }

    fn is_complete(&self) -> bool {
        self.caption.trim_end().ends_with(['.', '!', '?', '…'])
            || normalize_utterance_key(&self.caption) == self.phrase
    }

    /// When the introduction is over, unless more of it arrives. `None` before it has begun.
    pub fn over_at(&self) -> Option<Instant> {
        let tail = match self.spoke_at {
            None => ASSISTANT_COMMENTARY_CAPTION_QUIET_CLOSE,
            Some(_) if self.is_complete() => QUIET_CLOSE,
            Some(_) => ASSISTANT_STREAM_QUIET_CLOSE,
        };
        Some(self.spoke_at.max(self.caption_at)? + tail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 20 ms packets at these levels in dBFS, from `start`. Returns what plays and the last instant.
    fn feed(lead_in: &mut LeadIn, start: Instant, levels: &[f32]) -> (usize, Instant) {
        let (mut packets, mut now) = (0, start);
        for db in levels {
            let sample = (32_768.0 * 10f32.powf(db / 20.0)) as i16;
            packets += lead_in.hear(&[sample; 480], now).map_or(0, |pcm| pcm.len() / 480);
            now += Duration::from_millis(20);
        }
        (packets, now)
    }

    #[test]
    fn hiss_is_neither_the_announcement_nor_a_part_of_it() {
        let start = Instant::now();
        let mut lead_in = LeadIn::new("Here's a cow.");
        // The run of 2026-12-22 that played the cow after 40 ms of this.
        let (played, now) = feed(&mut lead_in, start, &[-81.0, -79.0, -66.0, -43.0, -90.0, -41.0, -53.0, -61.0]);
        assert_eq!((played, lead_in.over_at()), (0, None));
        // A click is not a word either.
        let (played, now) = feed(&mut lead_in, now, &[-20.0, -60.0, -60.0, -60.0, -60.0]);
        assert_eq!((played, lead_in.over_at()), (0, None));

        let (played, spoken) = feed(&mut lead_in, now, &[-25.0; 30]);
        assert_eq!(played, 30 + 3, "the onset plays too, with 100 ms of pre-roll");
        lead_in.caption("Here’s a cow.", spoken - Duration::from_millis(200));
        // 700 ms of hiss followed these words.
        let last_word = spoken - Duration::from_millis(20);
        feed(&mut lead_in, spoken, &[-43.0; 35]);
        assert_eq!(lead_in.over_at(), Some(last_word + QUIET_CLOSE));
    }

    #[test]
    fn a_pause_before_the_last_word_does_not_end_the_phrase() {
        let start = Instant::now();
        let mut lead_in = LeadIn::new("הנה פרה.");
        let (_, now) = feed(&mut lead_in, start, &[-22.0; 12]);
        lead_in.caption("הנה", now);
        assert_eq!(lead_in.over_at(), Some(now + ASSISTANT_STREAM_QUIET_CLOSE));
        lead_in.caption(" פרה", now);
        assert_eq!(lead_in.over_at(), Some(now + QUIET_CLOSE), "the whole phrase, without a full stop");
        // Other words still count as an ending once they stop.
        let mut other = LeadIn::new("Вот корова.");
        feed(&mut other, start, &[-22.0; 12]);
        other.caption("Слушаем корову", now);
        assert_eq!(other.over_at(), Some(now + ASSISTANT_STREAM_QUIET_CLOSE));
        other.caption(".", now);
        assert_eq!(other.over_at(), Some(now + QUIET_CLOSE));
    }

    #[test]
    fn a_faint_voice_is_still_heard_once_its_captions_prove_it_is_speaking() {
        let start = Instant::now();
        let mut lead_in = LeadIn::new("Here's a cow.");
        lead_in.caption("Here's", start);
        assert_eq!(lead_in.over_at(), Some(start + ASSISTANT_COMMENTARY_CAPTION_QUIET_CLOSE));
        let (played, now) = feed(&mut lead_in, start, &[-44.0; 40]);
        assert_eq!(played, 0);
        assert!(feed(&mut lead_in, now, &[-44.0; 10]).0 >= 10);
    }
}
