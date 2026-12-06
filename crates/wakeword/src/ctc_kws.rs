// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Exact Per-Phone Zero-Blank-Dilution Bayesian Forward CTC Subsequence Aligner + Siri/Nest
//! Utterance-Onset False-Trigger Mitigation (FTM).
//!
//! Why Bayesian Forward CTC beats Viterbi-Max and greedy IPA edit-distance:
//! - In spiky CTC models (`ZIPA`), every phoneme's rising and falling boundary frames split
//!   probability mass between the phoneme and `<blk>` (e.g. `p(k) = 0.60, p(<blk>) = 0.36`,
//!   total `0.96` -> `-0.04` nats). Viterbi-Max discards the runner-up branch (`-0.52` nats per
//!   edge × ~15 edges = `-0.8..1.2` nats/phone artificial loss). Bayesian Forward `log_add_exp`
//!   recombines `p(phone) + p(<blk>) = 0.96` naturally while keeping wrong inserted phonemes at
//!   full `-6..-8 / L` penalty (zero blank dilution).
//! - Enforces the exact Graves CTC collapse rule: consecutive slots sharing any token ID MUST
//!   pass through a pure `<blk>` frame between emissions.
//! - Charges Siri/Nest utterance-onset FTM (`onset_weight * prior_nonblank_density * L`) right
//!   at the `i == 0` start transition so clean post-pause starts beat noisy mid-sentence starts.

/// One phoneme slot in a compiled wake phrase, accepting any of its accent-tolerant IPA token IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoneSlot {
    /// Non-empty list of ZIPA IPA token IDs (`1..vocab_size`) acceptable for this phoneme slot.
    pub variants: Vec<usize>,
}

impl PhoneSlot {
    pub fn new(variants: Vec<usize>) -> Self {
        Self { variants }
    }
}

/// A compiled arbitrary wake phrase ready for real-time CTC scoring (zero training).
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledPhrase {
    /// Stable identifier (e.g. `"hey_quack"` or `"phrase_computer"`).
    pub id: String,
    /// Original user-typed display phrase (any script: Latin, Hebrew, Cyrillic, mixed).
    pub phrase: String,
    /// Optional ISO-639-1 spoken language hint inferred from script (`None` for multilingual brand).
    pub language_hint: Option<String>,
    /// One or more alternate IPA phoneme-slot sequences (e.g. accent variants).
    pub pronunciations: Vec<Vec<PhoneSlot>>,
    /// Base normal-sensitivity score threshold (negative nats per phone; higher/closer to 0 = stricter).
    pub base_threshold: f32,
}

/// Output of scoring one compiled phrase against a `T × V` CTC log-probability matrix.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CtcScoreResult {
    /// Final score after onset FTM (`raw_ctc - onset_penalty`, <= 0.0; closer to 0.0 is stronger).
    pub score: f32,
    /// Per-phone zero-blank-dilution CTC alignment score (`<= 0.0`).
    pub raw_ctc: f32,
    /// Siri/Nest utterance-onset FTM penalty (`>= 0.0`).
    pub onset_penalty: f32,
    /// Matched start frame index (`0..T`).
    pub start_frame: usize,
    /// Matched end frame index (`0..T`).
    pub end_frame: usize,
    /// Number of target phoneme slots `L`.
    pub slot_count: usize,
}

impl Default for CtcScoreResult {
    fn default() -> Self {
        Self {
            score: f32::NEG_INFINITY,
            raw_ctc: f32::NEG_INFINITY,
            onset_penalty: 0.0,
            start_frame: 0,
            end_frame: 0,
            slot_count: 0,
        }
    }
}

/// Default Siri/Nest utterance-onset FTM penalty weight (empirically optimal across EN/HE/RU).
pub const DEFAULT_ONSET_WEIGHT: f32 = 0.35;
/// Preceding window checked for continuous mid-sentence speech (`10` ZIPA frames ≈ `200 ms`).
const ONSET_LOOKBACK_FRAMES: usize = 10;

#[inline]
fn log_add_exp(a: f32, b: f32) -> f32 {
    if !a.is_finite() {
        return b;
    }
    if !b.is_finite() {
        return a;
    }
    let (hi, lo) = if a >= b { (a, b) } else { (b, a) };
    let diff = lo - hi;
    if diff < -30.0 {
        hi
    } else {
        hi + diff.exp().ln_1p()
    }
}

#[derive(Clone, Copy)]
struct FwdState {
    /// Cumulative penalized log-probability (`<= 0.0`, `raw_sum - onset_pen * L`).
    pen_score: f32,
    /// Unpenalized cumulative forward log-probability (`<= 0.0`).
    raw_sum: f32,
    /// Onset penalty paid at `start_frame` (per-phone units).
    onset_pen: f32,
    /// Start frame of the dominant alignment path contributing to this state.
    start_frame: usize,
}

impl FwdState {
    const NEG_INF: Self = Self {
        pen_score: f32::NEG_INFINITY,
        raw_sum: f32::NEG_INFINITY,
        onset_pen: 0.0,
        start_frame: 0,
    };

    #[inline]
    fn is_valid(self) -> bool {
        self.pen_score.is_finite()
    }

    /// Bayesian forward recombination (`log_add_exp`) for paths belonging to the same match
    /// (preserves the dominant path's `start_frame` and `onset_pen`).
    #[inline]
    fn combine(a: Self, b: Self) -> Self {
        if !a.is_valid() {
            return b;
        }
        if !b.is_valid() {
            return a;
        }
        let dom = if a.pen_score >= b.pen_score { a } else { b };
        Self {
            pen_score: log_add_exp(a.pen_score, b.pen_score).min(0.0),
            raw_sum: log_add_exp(a.raw_sum, b.raw_sum).min(0.0),
            onset_pen: dom.onset_pen,
            start_frame: dom.start_frame,
        }
    }

    #[inline]
    fn add_logp(self, lp: f32) -> Self {
        if !self.is_valid() {
            return Self::NEG_INF;
        }
        Self {
            pen_score: self.pen_score + lp,
            raw_sum: (self.raw_sum + lp).min(0.0),
            onset_pen: self.onset_pen,
            start_frame: self.start_frame,
        }
    }
}

/// Scores a single phoneme-slot sequence against a row-major `[num_frames, vocab_size]` CTC
/// log-probability matrix (token `0` = `<blk>`).
pub fn score_ctc_sequence(
    log_probs: &[f32],
    num_frames: usize,
    vocab_size: usize,
    slots: &[PhoneSlot],
    onset_weight: f32,
) -> CtcScoreResult {
    let l = slots.len();
    if l == 0 || num_frames < l || vocab_size < 2 || log_probs.len() < num_frames * vocab_size {
        return CtcScoreResult::default();
    }

    // Maximum allowed phrase duration in ZIPA frames (20 ms/frame).
    let max_span = (l * 8).clamp(24, 80);
    let onset_w = onset_weight.max(0.0);
    let l_f32 = l as f32;
    let inv_l = 1.0 / l_f32;

    // Precompute whether consecutive slots share any token ID (Graves CTC requires a pure `<blk>`
    // separator whenever `overlaps_prev[i]` is true).
    let mut overlaps_prev = vec![false; l];
    for i in 1..l {
        overlaps_prev[i] = slots[i]
            .variants
            .iter()
            .any(|v| slots[i - 1].variants.contains(v));
    }

    // Precompute per-frame effective blank/modifier log-prob and prior non-blank density for O(1)
    // onset FTM lookup. In ZIPA's 127-token IPA vocabulary, token `0` is `<blk>`, token `3` is
    // the word-boundary marker `▁`, and tokens `107..=121` are IPA phonetic modifiers/diacritics
    // (`ʰ`, `ʲ`, `ʷ`, `ː`, `˞`, etc.) — none of these represent inserted wrong words/phonemes.
    let is_zipa_vocab = vocab_size == 127;
    let mut blk = vec![0.0f32; num_frames];
    let mut nb_prefix = vec![0.0f32; num_frames + 1];
    for t in 0..num_frames {
        let row = &log_probs[t * vocab_size..(t + 1) * vocab_size];
        let mut b = row[0].min(0.0);
        if is_zipa_vocab {
            b = log_add_exp(b, row[3].min(0.0));
            for &lp_d in &row[107..=121] {
                b = log_add_exp(b, lp_d.min(0.0));
            }
            b = b.min(0.0);
        }
        blk[t] = b;
        nb_prefix[t + 1] = nb_prefix[t] + (1.0 - b.exp()).clamp(0.0, 1.0);
    }

    let prior_density = |start_t: usize| -> f32 {
        if start_t == 0 {
            0.0
        } else {
            let win_start = start_t.saturating_sub(ONSET_LOOKBACK_FRAMES);
            (nb_prefix[start_t] - nb_prefix[win_start]) / ((start_t - win_start) as f32)
        }
    };

    let mut prev_emit = vec![FwdState::NEG_INF; l];
    let mut prev_blank = vec![FwdState::NEG_INF; l];
    let mut cur_emit = vec![FwdState::NEG_INF; l];
    let mut cur_blank = vec![FwdState::NEG_INF; l];

    let mut best = CtcScoreResult::default();

    for t in 0..num_frames {
        let row = &log_probs[t * vocab_size..(t + 1) * vocab_size];
        let b_t = blk[t];

        for i in 0..l {
            // Marginal log-probability of slot `i`'s phoneme equivalence class at frame `t`.
            let mut s_ti = f32::NEG_INFINITY;
            for &vid in &slots[i].variants {
                if vid > 0 && vid < vocab_size {
                    s_ti = log_add_exp(s_ti, row[vid].min(0.0));
                }
            }
            s_ti = s_ti.min(0.0);

            // 1. Emit state for slot `i`:
            cur_emit[i] = if i == 0 {
                // Fresh start at frame `t` (with onset FTM charged immediately) vs continuing an
                // active slot-0 emission/diphthong. Take MAX across distinct start frames so
                // mutually-exclusive start alignments never sum probability > 1.0.
                let op = onset_w * prior_density(t);
                let fresh = FwdState {
                    pen_score: s_ti - op * l_f32,
                    raw_sum: s_ti,
                    onset_pen: op,
                    start_frame: t,
                };
                let mut cont = prev_emit[0];
                if prev_blank[0].is_valid() {
                    // Absorb spiky-CTC diphthong continuation (`o <blk> ʊ`) inside slot 0.
                    cont = FwdState::combine(cont, prev_blank[0]);
                }
                let cont = if cont.is_valid() && t.saturating_sub(cont.start_frame) <= max_span {
                    cont.add_logp(s_ti)
                } else {
                    FwdState::NEG_INF
                };
                if fresh.pen_score >= cont.pen_score {
                    fresh
                } else {
                    cont
                }
            } else {
                // Advance from slot `i - 1`:
                //   - Always allowed from `prev_blank[i - 1]` (post-blank separator).
                //   - Allowed directly from `prev_emit[i - 1]` ONLY when `!overlaps_prev[i]`
                //     (Graves CTC blank rule for identical consecutive phones).
                let mut incoming = FwdState::NEG_INF;
                if prev_blank[i - 1].is_valid()
                    && t.saturating_sub(prev_blank[i - 1].start_frame) <= max_span
                {
                    incoming = FwdState::combine(incoming, prev_blank[i - 1]);
                }
                if !overlaps_prev[i]
                    && prev_emit[i - 1].is_valid()
                    && t.saturating_sub(prev_emit[i - 1].start_frame) <= max_span
                {
                    incoming = FwdState::combine(incoming, prev_emit[i - 1]);
                }
                // Self-loop on slot `i` (sustained multi-frame phone or spiky-CTC diphthong glide).
                if prev_emit[i].is_valid()
                    && t.saturating_sub(prev_emit[i].start_frame) <= max_span
                {
                    incoming = FwdState::combine(incoming, prev_emit[i]);
                }
                if prev_blank[i].is_valid()
                    && t.saturating_sub(prev_blank[i].start_frame) <= max_span
                {
                    incoming = FwdState::combine(incoming, prev_blank[i]);
                }
                incoming.add_logp(s_ti)
            };

            // 2. Post-emission blank state for slot `i`: recombines `prev_blank[i]` and
            //    `prev_emit[i]` via Bayesian `log_add_exp`, multiplying by `b_t` (near 0 for
            //    blank/modifier frames; heavily negative `-6..-8` for inserted wrong phones).
            let mut blk_in = FwdState::NEG_INF;
            if prev_blank[i].is_valid()
                && t.saturating_sub(prev_blank[i].start_frame) <= max_span
            {
                blk_in = FwdState::combine(blk_in, prev_blank[i]);
            }
            if prev_emit[i].is_valid() && t.saturating_sub(prev_emit[i].start_frame) <= max_span {
                blk_in = FwdState::combine(blk_in, prev_emit[i]);
            }
            cur_blank[i] = blk_in.add_logp(b_t);
        }

        // Evaluate completed phrase ending at `cur_emit[l - 1]` (or trailing blank recombined at
        // the final slot's falling edge).
        let fin = cur_emit[l - 1];
        if fin.is_valid() && t >= fin.start_frame && (t - fin.start_frame) <= max_span {
            let final_score = fin.pen_score * inv_l;
            if final_score > best.score {
                best = CtcScoreResult {
                    score: final_score,
                    raw_ctc: fin.raw_sum * inv_l,
                    onset_penalty: fin.onset_pen,
                    start_frame: fin.start_frame,
                    end_frame: t,
                    slot_count: l,
                };
            }
        }

        std::mem::swap(&mut prev_emit, &mut cur_emit);
        std::mem::swap(&mut prev_blank, &mut cur_blank);
    }

    best
}

/// Scores all alternate pronunciations of a [`CompiledPhrase`] and returns the strongest match.
pub fn score_compiled_phrase(
    log_probs: &[f32],
    num_frames: usize,
    vocab_size: usize,
    phrase: &CompiledPhrase,
    onset_weight: f32,
) -> CtcScoreResult {
    let mut best = CtcScoreResult::default();
    for pron in &phrase.pronunciations {
        let res = score_ctc_sequence(log_probs, num_frames, vocab_size, pron, onset_weight);
        if res.score > best.score {
            best = res;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_lp(frames: usize, vocab: usize, active: &[(usize, usize)]) -> Vec<f32> {
        let mut lp = vec![-9.0f32; frames * vocab];
        for t in 0..frames {
            lp[t * vocab] = -0.01;
        }
        for &(t, tok) in active {
            lp[t * vocab] = -7.0;
            lp[t * vocab + tok] = -0.05;
        }
        lp
    }

    #[test]
    fn exact_phrase_scores_near_zero_and_inserted_wrong_phoneme_is_heavily_penalized() {
        let vocab = 16;
        let slots = vec![
            PhoneSlot::new(vec![1]),
            PhoneSlot::new(vec![2, 3]),
            PhoneSlot::new(vec![4]),
            PhoneSlot::new(vec![5]),
        ];

        let clean = make_lp(30, vocab, &[(12, 1), (15, 3), (18, 4), (21, 5)]);
        let res_clean = score_ctc_sequence(&clean, 30, vocab, &slots, DEFAULT_ONSET_WEIGHT);
        assert!(
            res_clean.score > -0.15,
            "clean isolated match should score near 0, got {:?}",
            res_clean
        );
        assert!(res_clean.onset_penalty < 0.02);

        let inserted = make_lp(
            30,
            vocab,
            &[(12, 1), (14, 9), (15, 3), (17, 10), (18, 4), (21, 5)],
        );
        let res_ins = score_ctc_sequence(&inserted, 30, vocab, &slots, DEFAULT_ONSET_WEIGHT);
        assert!(
            res_ins.score < -2.5,
            "inserted wrong phonemes must be heavily penalized, got {:?}",
            res_ins
        );
        assert!(res_clean.score - res_ins.score > 2.5);
    }

    #[test]
    fn identical_consecutive_slots_require_intervening_blank() {
        let vocab = 16;
        let slots = vec![PhoneSlot::new(vec![5]), PhoneSlot::new(vec![5])];

        // Two adjacent frames emitting token 5 with NO blank collapse to a single phone in CTC:
        // must NOT score near 0 as two separate target slots!
        let sustained = make_lp(10, vocab, &[(4, 5), (5, 5)]);
        let res_sust = score_ctc_sequence(&sustained, 10, vocab, &slots, 0.0);
        assert!(
            res_sust.score < -3.0,
            "single sustained token must not satisfy two identical slots without blank, got {:?}",
            res_sust
        );

        // Two emissions separated by a blank at frame 5 DO represent two distinct phones.
        let separated = make_lp(10, vocab, &[(4, 5), (6, 5)]);
        let res_sep = score_ctc_sequence(&separated, 10, vocab, &slots, 0.0);
        assert!(
            res_sep.score > -0.15,
            "blank-separated identical tokens must score near 0, got {:?}",
            res_sep
        );
    }

    #[test]
    fn onset_ftm_charged_at_start_selects_clean_start_over_noisy_start() {
        let vocab = 16;
        let slots = vec![PhoneSlot::new(vec![1]), PhoneSlot::new(vec![2])];

        let mut lp = make_lp(30, vocab, &[]);
        for t in 0..10 {
            lp[t * vocab] = -7.0;
            lp[t * vocab + 11] = -0.05;
        }
        lp[10 * vocab] = -7.0;
        lp[10 * vocab + 1] = -0.01;
        lp[22 * vocab] = -7.0;
        lp[22 * vocab + 1] = -0.05;
        lp[24 * vocab] = -7.0;
        lp[24 * vocab + 2] = -0.05;

        let res = score_ctc_sequence(&lp, 30, vocab, &slots, DEFAULT_ONSET_WEIGHT);
        assert_eq!(
            res.start_frame, 22,
            "DP must prefer clean post-pause start (22) over noisy mid-sentence start (10): {:?}",
            res
        );
        assert!(res.score > -0.10, "expected clean score near 0, got {:?}", res);
    }

    #[test]
    fn onset_ftm_penalizes_mid_sentence_collisions_without_hurting_isolated_calls() {
        let vocab = 16;
        let slots = vec![
            PhoneSlot::new(vec![1]),
            PhoneSlot::new(vec![2]),
            PhoneSlot::new(vec![3]),
            PhoneSlot::new(vec![4]),
        ];

        let iso = make_lp(30, vocab, &[(14, 1), (16, 2), (18, 3), (20, 4)]);
        let res_iso = score_ctc_sequence(&iso, 30, vocab, &slots, DEFAULT_ONSET_WEIGHT);

        let mut mid_active: Vec<(usize, usize)> = (4..14).map(|t| (t, 11)).collect();
        mid_active.extend([(14, 1), (16, 2), (18, 3), (20, 4)]);
        let mid = make_lp(30, vocab, &mid_active);
        let res_mid = score_ctc_sequence(&mid, 30, vocab, &slots, DEFAULT_ONSET_WEIGHT);

        assert!(
            res_mid.onset_penalty >= 0.30,
            "expected ~0.35 onset penalty for mid-sentence collision, got {:?}",
            res_mid
        );
        assert!(
            res_iso.score - res_mid.score >= 0.30,
            "isolated call ({:.3}) must clearly beat mid-sentence collision ({:.3})",
            res_iso.score,
            res_mid.score
        );
    }

    #[test]
    fn diphthong_inside_overlapping_slot_does_not_lose_probability_mass() {
        // Slot 0 = {1} ("k"), Slot 1 = {2, 3, 4} ("e" covering e/ɪ/ɛ), Slot 2 = {4, 5} ("æ" sharing ɛ=4).
        // Spiky CTC emits `k` (1), `e` (2), `<blk>`, `ɪ` (3), `<blk>`, `æ` (5): must score near 0.0
        // even though slot 1 and slot 2 overlap on token 4.
        let vocab = 16;
        let slots = vec![
            PhoneSlot::new(vec![1]),
            PhoneSlot::new(vec![2, 3, 4]),
            PhoneSlot::new(vec![4, 5]),
        ];
        let lp = make_lp(20, vocab, &[(2, 1), (4, 2), (6, 3), (8, 5)]);
        let res = score_ctc_sequence(&lp, 20, vocab, &slots, 0.0);
        assert!(
            res.score > -0.25,
            "diphthong inside overlapping slot must not drop probability mass: {:?}",
            res
        );

        // An inserted wrong phoneme (token 9) inside the diphthong between `e` and `ɪ` must still
        // penalize because slot 0 anchored at frame 2 must pass through frame 5.
        let lp_wrong = make_lp(20, vocab, &[(2, 1), (4, 2), (5, 9), (6, 3), (8, 5)]);
        let res_wrong = score_ctc_sequence(&lp_wrong, 20, vocab, &slots, 0.0);
        assert!(
            res_wrong.score < -1.5,
            "inserted wrong phoneme inside diphthong must still be penalized: {:?}",
            res_wrong
        );
    }
}
