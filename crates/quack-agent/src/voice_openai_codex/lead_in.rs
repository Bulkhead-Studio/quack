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
    faint_mode: bool,
    spoke_at: Option<Instant>,
    pre_roll: Vec<i16>,
    dropped_packets: u32,
    peak_power: u64,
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

    /// Voiced speech at 24 kHz has strong lag-1 sample correlation (r1 >= 0.50);
    /// broadband Opus comfort hiss is uncorrelated (r1 ~ 0.0).
    fn is_voiced_correlated(pcm: &[i16]) -> bool {
        if pcm.len() < 2 {
            return false;
        }
        let mut num = 0i64;
        let mut den = 0i64;
        for pair in pcm.windows(2) {
            let a = i64::from(pair[0]);
            let b = i64::from(pair[1]);
            num += a * b;
            den += a * a;
        }
        den > 0 && num * 2 >= den
    }

    /// Audio to play now. Noise before the first word is not.
    pub fn hear(&mut self, pcm: &[i16], now: Instant) -> Option<Vec<i16>> {
        let faint = self.caption_began.is_some_and(|at| now >= at + FAINT_AFTER);
        let use_faint_floor = self.faint_mode || (self.spoke_at.is_none() && faint);
        let floor = if use_faint_floor { FAINT_SPEECH_POWER } else { SPEECH_POWER };
        let power = pcm.iter().map(|&s| (i64::from(s) * i64::from(s)) as u64).sum::<u64>();
        let mean_power = power / pcm.len().max(1) as u64;
        let loud = if mean_power >= SPEECH_POWER {
            true
        } else if use_faint_floor && mean_power >= floor {
            Self::is_voiced_correlated(pcm)
        } else {
            false
        };
        self.loud = (self.loud << 1 | u8::from(loud)) & 0b1_1111;
        // One click is not a word, and one soft packet does not end it.
        let needed = if self.spoke_at.is_some() { 2 } else { 3 };
        if loud && self.loud.count_ones() >= needed {
            if self.spoke_at.is_none() && mean_power < SPEECH_POWER {
                self.faint_mode = true;
            }
            self.spoke_at = Some(now);
        }
        self.pre_roll.extend_from_slice(pcm);
        if self.spoke_at.is_none() {
            self.dropped_packets = self.dropped_packets.saturating_add(1);
            self.peak_power = self.peak_power.max(mean_power);
            let extra = self.pre_roll.len().saturating_sub(PRE_ROLL_SAMPLES);
            self.pre_roll.drain(..extra);
            return None;
        }
        Some(std::mem::take(&mut self.pre_roll))
    }

    /// Zero-PII stats when a Sound Pack lead-in closed without ever crossing the speech floor.
    pub fn silent_drop_stats(&self) -> Option<(u32, f32)> {
        if self.spoke_at.is_some() || self.dropped_packets == 0 {
            return None;
        }
        let rms = (self.peak_power as f64).sqrt();
        let dbfs = if rms > 0.0 {
            (20.0 * (rms / 32_768.0).log10()) as f32
        } else {
            -120.0
        };
        Some((self.dropped_packets, dbfs))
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

    /// 20 ms broadband white-noise hiss packet at `db` dBFS (zero harmonic speech structure).
    fn hiss_packet(db: f32, seed: &mut u64) -> [i16; 480] {
        let target_rms = 32_768.0 * 10f32.powf(db / 20.0);
        let mut raw = [0.0f32; 480];
        let mut sum_sq = 0.0f64;
        for slot in &mut raw {
            *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let v = ((*seed >> 32) as i32 as f32) / (i32::MAX as f32);
            *slot = v;
            sum_sq += f64::from(v) * f64::from(v);
        }
        let scale = target_rms / ((sum_sq / 480.0).sqrt() as f32).max(1e-6);
        let mut out = [0i16; 480];
        for (o, r) in out.iter_mut().zip(raw) {
            *o = (r * scale).clamp(-32_768.0, 32_767.0) as i16;
        }
        out
    }

    /// 20 ms voiced 220 Hz sine-wave packet at `db` dBFS.
    fn voice_packet(db: f32, packet_idx: usize) -> [i16; 480] {
        let amp = 32_768.0 * 10f32.powf(db / 20.0) * std::f32::consts::SQRT_2;
        let mut out = [0i16; 480];
        for (i, o) in out.iter_mut().enumerate() {
            let t = (packet_idx * 480 + i) as f32 / 24_000.0;
            *o = (amp * (2.0 * std::f32::consts::PI * 220.0 * t).sin())
                .clamp(-32_768.0, 32_767.0) as i16;
        }
        out
    }

    #[test]
    fn sustained_hiss_after_faint_after_is_rejected_and_faint_speech_keeps_faint_floor() {
        // 1. Stationary -43 dBFS broadband hiss after FAINT_AFTER (800 ms) must NEVER trigger speech.
        let start = Instant::now();
        let mut hiss_lead = LeadIn::new("Here's a cow.");
        hiss_lead.caption("Here's a cow.", start);
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut now = start;
        let mut played_hiss = 0usize;
        for _ in 0..55 {
            let pkt = hiss_packet(-43.0, &mut seed);
            played_hiss += hiss_lead.hear(&pkt, now).map_or(0, |p| p.len() / 480);
            now += Duration::from_millis(20);
        }
        assert_eq!(played_hiss, 0, "stationary -43 dBFS broadband hiss must not count as faint speech");
        assert!(hiss_lead.silent_drop_stats().is_some());

        // 2. Genuine continuous -44 dBFS voiced speech keeps updating `spoke_at` past packet 3
        //    instead of snapping the floor back up to -36 dBFS and closing 300 ms early.
        let mut faint_lead = LeadIn::new("Here's a cow.");
        faint_lead.caption("Here's a cow.", start);
        let mut now = start;
        for i in 0..70 {
            let pkt = voice_packet(-44.0, i);
            let _ = faint_lead.hear(&pkt, now);
            now += Duration::from_millis(20);
        }
        let last_voice = now - Duration::from_millis(20);
        assert_eq!(
            faint_lead.over_at(),
            Some(last_voice + QUIET_CLOSE),
            "continuous faint voice must keep advancing spoke_at past initial detection"
        );
    }
}
