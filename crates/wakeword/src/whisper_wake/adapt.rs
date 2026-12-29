// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Safety-gated online household MAP adaptation for `WhisperWake` phrase probes.
//!
//! Rotates a calibrated linear phrase probe toward confirmed household voices and away from
//! button-reported false alarms while enforcing strict invariance on global sensitivity
//! (`cand.bias <= base.bias`, `||cand.weights|| <= ||base.weights||`), background negative-bank
//! distribution (`max` and `p90` drift caps), and canonical positive recall.

use super::{NegativeEmbeddingBank, WhisperPhraseProbe};

/// Maximum number of confirmed household positive turns and false-wake negatives retained per slot.
pub(super) const MAX_ADAPT_POSITIVES: usize = 24;
pub(super) const MAX_ADAPT_FALSE_WAKES: usize = 24;
/// Maximum L2 drift from the shipped base hyperplane allowed during online adaptation.
pub(super) const MAX_ADAPT_DRIFT: f32 = 3.0;
/// Minimum cosine alignment with the shipped base hyperplane required for any adapted probe.
/// Prevents misattributed false-wake feedback from rotating the detector away from the wake phrase.
pub const ADAPT_MIN_BASE_COSINE: f32 = 0.90;
/// Maximum allowed drop in logit score along the canonical base wake direction (`u_base`).
/// Guarantees online adaptation can never deafen the appliance to real wake-word utterances.
pub const ADAPT_MAX_BASE_SCORE_DROP: f32 = 0.20;
/// Maximum allowed downward shift in scalar probe bias (`base.bias - cand.bias`).
/// Depressing the global intercept uniformly penalizes every real wake utterance across the room;
/// false-wake suppression must tilt the 3,840-dim hyperplane direction instead.
pub const ADAPT_MAX_BIAS_DROP: f32 = 0.12;
/// Maximum allowed upward shift in scalar probe bias (`cand.bias - base.bias`).
/// WHY: positive-only adaptation (`adapt_fp == 0`) previously raised `bias` by `+0.13` and inflated
/// `||w||` by `+0.25`, lowering the effective cosine threshold `(thr - b) / ||w||` across all
/// room sounds and multiplying live false wakes 2.5-3.5x. Online adaptation must rotate `w`
/// without lowering the calibrated global threshold.
pub const ADAPT_MAX_BIAS_RISE: f32 = 0.001;
/// Maximum allowed weight-norm ratio (`||cand_w|| / ||base_w||`).
pub const ADAPT_MAX_NORM_RATIO: f32 = 1.001;
/// Strict minimum headroom below `base.threshold` required for every row in `neg_bank`.
pub const ADAPT_NEG_BANK_MIN_MARGIN: f32 = 0.55;
/// Maximum upward rise in `neg_bank` max score allowed relative to the unadapted base probe.
pub const ADAPT_NEG_BANK_MAX_RISE: f32 = 0.08;
/// Tighter max-row barrier onset rise inside the convex optimizer so updates stay below the cap.
const ADAPT_NEG_BANK_BARRIER_RISE: f32 = 0.05;
/// Per-row background drift barrier onset on every row of `neg_bank` (`0.0` = zero deadzone) so
/// positive-only updates immediately resist lifting any everyday speech direction and only rotate
/// into directions orthogonal to or negatively correlated with `neg_bank`.
const ADAPT_NEG_BANK_ROW_BARRIER_RISE: f32 = 0.0;
/// Hard cap on the 90th percentile of per-row `(adapted - base)` shifts across `neg_bank`.
pub const ADAPT_NEG_BANK_MAX_P90_RISE: f32 = 0.02;
/// Target positive margin and sharpness (`softplus(beta * (margin - (z - thr))) / beta`) for
/// online adaptation: weak/borderline calls get full directional pull while calls already clearing
/// `+0.70` decay rapidly so loud household calls don't overfit non-wake voice/room acoustics.
const ADAPT_POS_MARGIN: f64 = 0.70;
const ADAPT_POS_BETA: f64 = 4.0;

/// Optional convex constraints used by online adaptation (leaving from-scratch custom-phrase
/// enrollment in `enroll.rs`, where `w_prior == 0`, completely unconstrained).
#[derive(Default)]
struct OnlineAdaptConstraints<'a> {
    max_weight_norm: Option<f64>,
    min_bias: Option<f64>,
    max_bias: Option<f64>,
    pos_margin_beta: Option<(f64, f64)>,
    neg_bank_base_scores: Option<&'a [f64]>,
    neg_bank_row_barrier_rise: f64,
}

/// Pure-Rust margin-centered MAP logistic solver (Barzilai-Borwein gradient descent with Armijo
/// backtracking). Zero BLAS dependencies; solves `512 x 3840` in `~25-50 ms` on Cortex-A53.
///
/// Minimizes the strictly convex objective anchored to `(w_prior, b_prior)`:
/// - Prior: `0.5 * lam * (||w - w_prior||^2 + 4 * (b - b_prior)^2)`
/// - Positives: `pos_weight * softplus(pos_margin - (x·w + b - threshold))`
/// - False-wake hard negatives: `hard_neg_weight * softplus((x·w + b - threshold) + neg_margin)`
/// - Background negative bank: quadratic barrier `0.5 * neg_bank_weight * max(0, x·w + b - (threshold - bank_margin))^2`
///   so already-safe background rows exert zero downward bias drag while any encroaching negative
///   hits a stiff wall.
#[allow(clippy::too_many_arguments)]
pub fn solve_map_logreg(
    dims: usize,
    w_prior: &[f32],
    b_prior: f32,
    threshold: f32,
    pos_embs: &[Vec<f32>],
    pos_weight: f64,
    hard_neg_embs: &[Vec<f32>],
    hard_neg_weight: f64,
    neg_bank: Option<&NegativeEmbeddingBank>,
    neg_bank_weight: f64,
    lam: f64,
    max_iters: usize,
) -> Result<(Vec<f32>, f32), String> {
    let bank_cap = (threshold as f64) - (ADAPT_NEG_BANK_MIN_MARGIN as f64);
    solve_map_logreg_with_bank_cap(
        dims,
        w_prior,
        b_prior,
        threshold,
        pos_embs,
        pos_weight,
        hard_neg_embs,
        hard_neg_weight,
        neg_bank,
        neg_bank_weight,
        bank_cap,
        lam,
        max_iters,
        &OnlineAdaptConstraints::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn solve_map_logreg_with_bank_cap(
    dims: usize,
    w_prior: &[f32],
    b_prior: f32,
    threshold: f32,
    pos_embs: &[Vec<f32>],
    pos_weight: f64,
    hard_neg_embs: &[Vec<f32>],
    hard_neg_weight: f64,
    neg_bank: Option<&NegativeEmbeddingBank>,
    neg_bank_weight: f64,
    bank_cap: f64,
    lam: f64,
    max_iters: usize,
    constraints: &OnlineAdaptConstraints<'_>,
) -> Result<(Vec<f32>, f32), String> {
    if w_prior.len() != dims || dims == 0 {
        return Err("invalid prior dimension".into());
    }
    if let Some(nb) = neg_bank
        && nb.dims != dims
    {
        return Err(format!("neg_bank dims {} != probe dims {dims}", nb.dims));
    }

    const POS_MARGIN: f64 = 1.5;
    const NEG_MARGIN: f64 = 1.0;
    let thr = threshold as f64;
    let has_projection = constraints.max_weight_norm.is_some()
        || constraints.min_bias.is_some()
        || constraints.max_bias.is_some();

    let project = |wc: &mut [f64], bc: &mut f64| {
        if let Some(max_norm) = constraints.max_weight_norm {
            let norm = wc.iter().map(|&x| x * x).sum::<f64>().sqrt();
            if norm > max_norm && norm > 1e-12 {
                let s = max_norm / norm;
                for x in wc.iter_mut() {
                    *x *= s;
                }
            }
        }
        if let Some(min_b) = constraints.min_bias {
            *bc = (*bc).max(min_b);
        }
        if let Some(max_b) = constraints.max_bias {
            *bc = (*bc).min(max_b);
        }
    };

    let mut w: Vec<f64> = w_prior.iter().map(|&x| x as f64).collect();
    let mut b: f64 = b_prior as f64;
    project(&mut w, &mut b);
    let mut grad_w = vec![0.0f64; dims];
    let mut prev_w = vec![0.0f64; dims];
    let mut prev_g = vec![0.0f64; dims];
    let mut prev_b = b;
    let mut prev_gb = 0.0f64;

    let eval_obj_and_grad = |w_cur: &[f64], b_cur: f64, gw: &mut [f64]| -> (f64, f64) {
        // Regularize bias 4x tighter than weights so false-wake suppression rotates the 3,840-dim
        // hyperplane direction rather than dragging the global intercept down across all real wakes.
        let lam_b = lam * 4.0;
        let b_diff = b_cur - b_prior as f64;
        let mut obj = 0.5 * lam_b * b_diff * b_diff;
        let mut gb = lam_b * b_diff;
        for d in 0..dims {
            let diff = w_cur[d] - w_prior[d] as f64;
            obj += 0.5 * lam * diff * diff;
            gw[d] = lam * diff;
        }
        // Confirmed household positives: push score >= threshold + margin. Online adaptation uses
        // a sharper softplus centered at `ADAPT_POS_MARGIN` (`0.70`, `beta = 4.0`) so borderline
        // calls get full directional pull while already-strong calls decay rapidly.
        let (pos_margin, pos_beta) = constraints.pos_margin_beta.unwrap_or((POS_MARGIN, 1.0));
        for x in pos_embs {
            if x.len() != dims {
                continue;
            }
            let mut z = b_cur;
            for d in 0..dims {
                z += (x[d] as f64) * w_cur[d];
            }
            let u = pos_beta * (pos_margin - (z - thr)); // want u <= 0
            let uc = u.clamp(-30.0, 30.0);
            let loss = (if u > 0.0 {
                u + (-u).exp().ln_1p()
            } else {
                u.exp().ln_1p()
            }) / pos_beta;
            let sig = 1.0 / (1.0 + (-uc).exp());
            obj += pos_weight * loss;
            let err = -pos_weight * sig;
            gb += err;
            for d in 0..dims {
                gw[d] += err * (x[d] as f64);
            }
        }
        // Real false-wake hard negatives: push score <= threshold - NEG_MARGIN.
        for x in hard_neg_embs {
            if x.len() != dims {
                continue;
            }
            let mut z = b_cur;
            for d in 0..dims {
                z += (x[d] as f64) * w_cur[d];
            }
            let u = (z - thr) + NEG_MARGIN; // want u <= 0
            let uc = u.clamp(-30.0, 30.0);
            let loss = if u > 0.0 {
                u + (-u).exp().ln_1p()
            } else {
                u.exp().ln_1p()
            };
            let sig = 1.0 / (1.0 + (-uc).exp());
            obj += hard_neg_weight * loss;
            let err = hard_neg_weight * sig;
            gb += err;
            for d in 0..dims {
                gw[d] += err * (x[d] as f64);
            }
        }
        // Background negative bank: global ceiling barrier plus optional per-row drift barrier so
        // the solver cannot lift the bulk of background speech while dodging only the max row.
        if let Some(nb) = neg_bank {
            let row_w = neg_bank_weight * 0.5;
            for r in 0..nb.num_rows() {
                let row = &nb.data[r * dims..(r + 1) * dims];
                let sc = nb.scales[r] as f64;
                let mut dot = 0.0f64;
                for d in 0..dims {
                    dot += (row[d] as f64) * w_cur[d];
                }
                let z = dot * sc + b_cur;
                let mut err = 0.0f64;
                let excess = z - bank_cap;
                if excess > 0.0 {
                    obj += 0.5 * neg_bank_weight * excess * excess;
                    err += neg_bank_weight * excess;
                }
                if let Some(base_scores) = constraints.neg_bank_base_scores
                    && let Some(&base_z) = base_scores.get(r)
                {
                    let row_excess = z - (base_z + constraints.neg_bank_row_barrier_rise);
                    if row_excess > 0.0 {
                        obj += 0.5 * row_w * row_excess * row_excess;
                        err += row_w * row_excess;
                    }
                }
                if err > 0.0 {
                    gb += err;
                    let err_sc = err * sc;
                    for d in 0..dims {
                        gw[d] += err_sc * (row[d] as f64);
                    }
                }
            }
        }
        (obj, gb)
    };

    let (mut cur_obj, mut gb) = eval_obj_and_grad(&w, b, &mut grad_w);
    let mut step = 1.0 / (lam + 10.0);
    let mut cand_w = vec![0.0f64; dims];
    let mut cand_g = vec![0.0f64; dims];

    for iter in 0..max_iters.max(1) {
        let gnorm2: f64 = grad_w.iter().map(|&g| g * g).sum::<f64>() + gb * gb;
        if gnorm2.sqrt() < 1e-4 {
            break;
        }
        if iter > 0 {
            let mut sy = (b - prev_b) * (gb - prev_gb);
            let mut ss = (b - prev_b) * (b - prev_b);
            for d in 0..dims {
                let ds = w[d] - prev_w[d];
                let dy = grad_w[d] - prev_g[d];
                sy += ds * dy;
                ss += ds * ds;
            }
            if sy > 1e-12 && ss > 1e-16 {
                step = (ss / sy).clamp(1e-5, 10.0);
            }
        }

        // Backtracking line search ensuring strict monotone descent (Bertsekas Armijo along the
        // projection arc when norm/bias constraints are active).
        let mut alpha = step;
        let mut accepted = false;
        for _ in 0..8 {
            for d in 0..dims {
                cand_w[d] = w[d] - alpha * grad_w[d];
            }
            let mut cand_b = b - alpha * gb;
            if has_projection {
                project(&mut cand_w, &mut cand_b);
            }
            let mut g_dot_d = (b - cand_b) * gb;
            for d in 0..dims {
                g_dot_d += (w[d] - cand_w[d]) * grad_w[d];
            }
            let (cand_obj, cand_gb) = eval_obj_and_grad(&cand_w, cand_b, &mut cand_g);
            let sufficient = if has_projection {
                g_dot_d > 1e-12 && cand_obj <= cur_obj - 1e-4 * g_dot_d
            } else {
                cand_obj <= cur_obj - 1e-4 * alpha * gnorm2
            };
            if sufficient {
                prev_w.copy_from_slice(&w);
                prev_g.copy_from_slice(&grad_w);
                prev_b = b;
                prev_gb = gb;
                w.copy_from_slice(&cand_w);
                grad_w.copy_from_slice(&cand_g);
                b = cand_b;
                gb = cand_gb;
                cur_obj = cand_obj;
                accepted = true;
                break;
            }
            alpha *= 0.4;
        }
        if !accepted {
            break;
        }
    }

    Ok((w.into_iter().map(|x| x as f32).collect(), b as f32))
}

/// Outcome of a safety-gated online household adaptation step.
#[derive(Debug, Clone, PartialEq)]
pub enum AdaptationOutcome {
    Updated {
        drift_l2: f32,
        max_neg_score: f32,
        threshold: f32,
    },
    RejectedSafetyGate(String),
}

pub(super) fn check_adapted_probe_recall_guard(
    base_probe: &WhisperPhraseProbe,
    cand_w: &[f32],
    cand_b: f32,
) -> Result<(), String> {
    let base_norm = base_probe
        .weights
        .iter()
        .map(|&x| (x as f64).powi(2))
        .sum::<f64>()
        .sqrt();
    let cand_norm = cand_w
        .iter()
        .map(|&x| (x as f64).powi(2))
        .sum::<f64>()
        .sqrt();
    if !base_norm.is_finite() || !cand_norm.is_finite() || base_norm < 1e-6 || cand_norm < 1e-6 {
        return Err("degenerate probe weight norm".into());
    }
    let dot: f64 = cand_w
        .iter()
        .zip(base_probe.weights.iter())
        .map(|(&a, &b)| (a as f64) * (b as f64))
        .sum();
    let cosine = (dot / (base_norm * cand_norm)) as f32;
    if !cosine.is_finite() || cosine < ADAPT_MIN_BASE_COSINE {
        return Err(format!(
            "base cosine {cosine:.3} fell below recall guard {ADAPT_MIN_BASE_COSINE:.2}"
        ));
    }
    let bias_drop = base_probe.bias - cand_b;
    if !bias_drop.is_finite() || bias_drop > ADAPT_MAX_BIAS_DROP {
        return Err(format!(
            "probe bias dropped by {bias_drop:.3} > recall guard {ADAPT_MAX_BIAS_DROP:.2}"
        ));
    }
    let base_canon_score = base_norm + (base_probe.bias as f64);
    let cand_canon_score = (dot / base_norm) + (cand_b as f64);
    let canon_drop = (base_canon_score - cand_canon_score) as f32;
    if !canon_drop.is_finite() || canon_drop > ADAPT_MAX_BASE_SCORE_DROP {
        return Err(format!(
            "canonical base score dropped by {canon_drop:.3} > recall guard {ADAPT_MAX_BASE_SCORE_DROP:.2}"
        ));
    }
    Ok(())
}

/// Ensures online adaptation never lowers the calibrated global cosine threshold `(thr - b) / ||w||`
/// by raising `bias` or inflating `||w||` above the shipped base probe.
pub(super) fn check_adapted_probe_sensitivity_guard(
    base_probe: &WhisperPhraseProbe,
    cand_w: &[f32],
    cand_b: f32,
) -> Result<(), String> {
    let base_norm = base_probe
        .weights
        .iter()
        .map(|&x| (x as f64).powi(2))
        .sum::<f64>()
        .sqrt();
    let cand_norm = cand_w
        .iter()
        .map(|&x| (x as f64).powi(2))
        .sum::<f64>()
        .sqrt();
    if !base_norm.is_finite() || !cand_norm.is_finite() || base_norm < 1e-6 {
        return Err("degenerate probe weight norm".into());
    }
    let bias_rise = cand_b - base_probe.bias;
    if !bias_rise.is_finite() || bias_rise > ADAPT_MAX_BIAS_RISE {
        return Err(format!(
            "probe bias rose by {bias_rise:+.4} > sensitivity guard {ADAPT_MAX_BIAS_RISE:.3}"
        ));
    }
    let norm_ratio = (cand_norm / base_norm) as f32;
    if !norm_ratio.is_finite() || norm_ratio > ADAPT_MAX_NORM_RATIO {
        return Err(format!(
            "probe norm ratio {norm_ratio:.4} > sensitivity guard {ADAPT_MAX_NORM_RATIO:.3}"
        ));
    }
    Ok(())
}

fn neg_bank_p90_rise(
    nb: &NegativeEmbeddingBank,
    base_scores: &[f64],
    cand_w: &[f32],
    cand_b: f32,
) -> f32 {
    if nb.num_rows() == 0 || base_scores.len() != nb.num_rows() {
        return f32::NEG_INFINITY;
    }
    let mut shifts: Vec<f32> = (0..nb.num_rows())
        .map(|r| nb.score_row(r, cand_w, cand_b) - base_scores[r] as f32)
        .collect();
    shifts.sort_by(f32::total_cmp);
    shifts[(shifts.len() * 9) / 10]
}

/// Safety-gated MAP adaptation of `base_probe` using confirmed household positive turns and
/// explicit false-wake embeddings against `neg_bank`.
///
/// Enforces strict non-drifting false-alarm bounds (`cand.bias <= base.bias`,
/// `||cand.weights|| <= ||base.weights||`, `max_neg <= min(base.threshold - 0.55, base_max_neg + 0.08)`,
/// and `p90(neg_bank_shift) <= +0.02`) alongside positive-recall retention guards.
pub fn adapt_probe_online(
    base_probe: &WhisperPhraseProbe,
    pos_embs: &[Vec<f32>],
    fp_embs: &[Vec<f32>],
    neg_bank: Option<&NegativeEmbeddingBank>,
) -> Result<(WhisperPhraseProbe, AdaptationOutcome), String> {
    if pos_embs.is_empty() && fp_embs.is_empty() {
        return Ok((
            base_probe.clone(),
            AdaptationOutcome::RejectedSafetyGate("no adaptation samples".into()),
        ));
    }

    let base_norm = base_probe
        .weights
        .iter()
        .map(|&x| (x as f64).powi(2))
        .sum::<f64>()
        .sqrt();
    if !base_norm.is_finite() || base_norm < 1e-6 {
        return Ok((
            base_probe.clone(),
            AdaptationOutcome::RejectedSafetyGate("degenerate base probe weight norm".into()),
        ));
    }
    let base_bank_scores: Option<Vec<f64>> = neg_bank.map(|nb| {
        (0..nb.num_rows())
            .map(|r| nb.score_row(r, &base_probe.weights, base_probe.bias) as f64)
            .collect()
    });
    let base_max_neg = base_bank_scores
        .as_deref()
        .map_or(f32::NEG_INFINITY, |scores| {
            scores
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max) as f32
        });
    let neg_margin_ceiling = base_probe.threshold - ADAPT_NEG_BANK_MIN_MARGIN;
    let neg_drift_ceiling = if base_max_neg.is_finite() {
        base_max_neg + ADAPT_NEG_BANK_MAX_RISE
    } else {
        f32::INFINITY
    };
    let hard_neg_ceiling = neg_margin_ceiling.min(neg_drift_ceiling);
    let barrier_cap = if base_max_neg.is_finite() {
        (neg_margin_ceiling as f64).min((base_max_neg + ADAPT_NEG_BANK_BARRIER_RISE) as f64)
    } else {
        neg_margin_ceiling as f64
    };

    // Dampen positive pull as confirmed history accumulates, when false wakes are present, or
    // when the base probe's negative-bank headroom is already tight.
    let count_scale = 1.0 / (1.0 + 0.25 * (pos_embs.len().saturating_sub(3) as f64));
    let fp_damp = 1.0 / (1.0 + 0.20 * (fp_embs.len() as f64));
    let headroom = if base_max_neg.is_finite() {
        (neg_margin_ceiling - base_max_neg).max(0.0) as f64
    } else {
        1.0
    };
    let margin_damp = (headroom / 0.35).clamp(0.20, 1.0);
    let mut pos_weight = (4.0 * count_scale * fp_damp * margin_damp).clamp(0.25, 4.0);
    // Dampen per-sample false-wake weight as history grows (symmetric with `count_scale`) so
    // multiple button-reported false alarms rotate the hyperplane without overwhelming the prior
    // and hitting the canonical recall guard.
    let fp_count_scale = 1.0 / (1.0 + 0.40 * (fp_embs.len().saturating_sub(1) as f64));
    let hard_neg_weight = (8.0 * fp_count_scale).clamp(1.0, 8.0);
    let mut neg_bank_weight = 80.0;
    let constraints = OnlineAdaptConstraints {
        max_weight_norm: Some(base_norm),
        min_bias: Some((base_probe.bias - (ADAPT_MAX_BIAS_DROP - 0.04)) as f64),
        max_bias: Some(base_probe.bias as f64),
        pos_margin_beta: Some((ADAPT_POS_MARGIN, ADAPT_POS_BETA)),
        neg_bank_base_scores: base_bank_scores.as_deref(),
        neg_bank_row_barrier_rise: ADAPT_NEG_BANK_ROW_BARRIER_RISE as f64,
    };

    let mut new_w = Vec::new();
    let mut new_b = base_probe.bias;
    let mut max_neg = f32::NEG_INFINITY;
    let mut p90_rise = f32::NEG_INFINITY;
    for attempt in 0..3 {
        let (cand_w, cand_b) = solve_map_logreg_with_bank_cap(
            base_probe.dims,
            &base_probe.weights,
            base_probe.bias,
            base_probe.threshold,
            pos_embs,
            pos_weight,
            fp_embs,
            hard_neg_weight,
            neg_bank,
            neg_bank_weight,
            barrier_cap,
            12.0,
            40,
            &constraints,
        )?;
        let cand_max_neg = neg_bank.map_or(f32::NEG_INFINITY, |nb| nb.max_score(&cand_w, cand_b));
        let cand_p90_rise = match (neg_bank, base_bank_scores.as_deref()) {
            (Some(nb), Some(bs)) => neg_bank_p90_rise(nb, bs, &cand_w, cand_b),
            _ => f32::NEG_INFINITY,
        };
        new_w = cand_w;
        new_b = cand_b;
        max_neg = cand_max_neg;
        p90_rise = cand_p90_rise;
        if neg_bank.is_none()
            || (max_neg.is_finite()
                && max_neg <= hard_neg_ceiling
                && p90_rise <= ADAPT_NEG_BANK_MAX_P90_RISE)
        {
            break;
        }
        if attempt < 2 {
            pos_weight = (pos_weight * 0.30).max(0.05);
            neg_bank_weight *= 2.0;
        }
    }

    // Safety Gate 1: L2 drift cap prevents runaway updates from noisy sessions.
    let drift_l2 = new_w
        .iter()
        .zip(base_probe.weights.iter())
        .map(|(&a, &b)| ((a - b) as f64).powi(2))
        .sum::<f64>()
        .sqrt() as f32;
    if !drift_l2.is_finite() || drift_l2 > MAX_ADAPT_DRIFT {
        return Ok((
            base_probe.clone(),
            AdaptationOutcome::RejectedSafetyGate(format!(
                "drift {drift_l2:.3} exceeds cap {MAX_ADAPT_DRIFT:.1}"
            )),
        ));
    }

    // Safety Gate 2: Strict negative-bank margin, max-rise, and p90 bulk-drift invariance guard.
    if neg_bank.is_some()
        && (!max_neg.is_finite()
            || max_neg > neg_margin_ceiling
            || (base_max_neg.is_finite() && max_neg > neg_drift_ceiling)
            || (p90_rise.is_finite() && p90_rise > ADAPT_NEG_BANK_MAX_P90_RISE))
    {
        return Ok((
            base_probe.clone(),
            AdaptationOutcome::RejectedSafetyGate(format!(
                "neg_bank max {max_neg:.3} / p90_rise {p90_rise:+.3} exceeds guard (cap {hard_neg_ceiling:.3}, p90_cap {ADAPT_NEG_BANK_MAX_P90_RISE:.2}, base {base_max_neg:.3}, thr {:.3})",
                base_probe.threshold
            )),
        ));
    }

    // Safety Gate 3: Positive-recall retention floor ensures misattributed false-wake feedback
    // can never rotate or depress the hyperplane enough to deafen the unit to real wake speech.
    if let Err(reason) = check_adapted_probe_recall_guard(base_probe, &new_w, new_b) {
        return Ok((
            base_probe.clone(),
            AdaptationOutcome::RejectedSafetyGate(reason),
        ));
    }

    // Safety Gate 4: Sensitivity invariance guard ensures positive-only updates never cheat by
    // raising global bias or inflating weight norm above the calibrated base probe.
    if let Err(reason) = check_adapted_probe_sensitivity_guard(base_probe, &new_w, new_b) {
        return Ok((
            base_probe.clone(),
            AdaptationOutcome::RejectedSafetyGate(reason),
        ));
    }

    let mut adapted = base_probe.clone();
    adapted.weights = new_w;
    adapted.bias = new_b;
    Ok((
        adapted,
        AdaptationOutcome::Updated {
            drift_l2,
            max_neg_score: max_neg,
            threshold: base_probe.threshold,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{WakeEngineKind, WakeSensitivityLevel, WakeSlotSpec};
    use crate::whisper_wake::{
        PersistedAdaptHistory, base_probe_fingerprint, build_probe_slot_from_spec,
        save_adapted_probe_atomic,
    };
    use std::fs;

    #[test]
    fn positive_only_adaptation_never_raises_bias_inflates_norm_or_lifts_neg_bank() {
        let dims = 64;
        let mut w_base = vec![0.0f32; dims];
        w_base[0] = 6.0;
        w_base[1] = 5.5;
        let base = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.543,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -2.44,
            weights: w_base,
        };
        let norm = |mut v: Vec<f32>| -> Vec<f32> {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= n + 1e-8;
            }
            v
        };
        let vec_norm = |w: &[f32]| w.iter().map(|&x| (x as f64).powi(2)).sum::<f64>().sqrt();

        // Realistic background bank whose max sits well below threshold (margin ~ +1.2, like
        // hey_quack.qwake) so a single max-row barrier cannot stop bulk background drift.
        let neg_rows: Vec<Vec<f32>> = (0..64)
            .map(|k| {
                let mut v = vec![0.0f32; dims];
                v[10 + (k % 50)] = 0.90;
                v[0] = if k == 0 { 0.28 } else { 0.04 + 0.02 * ((k % 5) as f32) };
                v[1] = if k == 0 { 0.05 } else { -0.02 };
                v[4] = if k % 3 == 0 { 0.25 } else { 0.05 };
                norm(v)
            })
            .collect();
        let bank = NegativeEmbeddingBank::from_embeddings(&neg_rows).unwrap();
        let base_bank_scores: Vec<f32> = (0..bank.num_rows())
            .map(|r| bank.score_row(r, &base.weights, base.bias))
            .collect();
        let base_max_neg = base_bank_scores
            .iter()
            .copied()
            .fold(f32::NEG_INFINITY, f32::max);

        // 24 positive-only household calls (fp = [], exact live-display regime after button-only FP):
        // a mix of already-strong adult calls (+0.8..+1.1) and weaker accented calls (+0.1..+0.4).
        let pos_embs: Vec<Vec<f32>> = (0..24)
            .map(|i| {
                let mut v = vec![0.0f32; dims];
                let strong = i % 3 != 0;
                v[0] = if strong { 0.42 } else { 0.30 };
                v[1] = if strong { 0.36 } else { 0.25 };
                v[2] = if strong { 0.60 } else { 0.78 };
                v[4] = 0.25; // Shared room coloration with neg_bank axis 4!
                v[5 + (i % 4)] = 0.15;
                norm(v)
            })
            .collect();
        let weak_call = &pos_embs[0];
        let weak_before = base.score_embedding(weak_call);

        let (adapted, outcome) = adapt_probe_online(&base, &pos_embs, &[], Some(&bank)).unwrap();
        assert!(
            matches!(outcome, AdaptationOutcome::Updated { .. }),
            "positive-only adaptation must still succeed cleanly, got {outcome:?}"
        );

        let base_norm = vec_norm(&base.weights);
        let adapted_norm = vec_norm(&adapted.weights);
        assert!(
            adapted.bias <= base.bias + 1e-4,
            "positive-only adaptation must never raise global bias ({:.4} -> {:.4})",
            base.bias,
            adapted.bias
        );
        assert!(
            adapted_norm <= base_norm * 1.001,
            "positive-only adaptation must never inflate weight norm ({base_norm:.4} -> {adapted_norm:.4})"
        );
        let mut shifts: Vec<f32> = (0..bank.num_rows())
            .map(|r| bank.score_row(r, &adapted.weights, adapted.bias) - base_bank_scores[r])
            .collect();
        shifts.sort_by(f32::total_cmp);
        let p90_shift = shifts[(shifts.len() * 9) / 10];
        let adapted_max_neg = bank.max_score(&adapted.weights, adapted.bias);
        assert!(
            p90_shift <= ADAPT_NEG_BANK_MAX_P90_RISE,
            "neg_bank p90 shift {p90_shift:+.4} must stay <= +{ADAPT_NEG_BANK_MAX_P90_RISE:.2} (max_shift={:+.4})",
            shifts[shifts.len() - 1]
        );
        assert!(
            adapted_max_neg <= base_max_neg + ADAPT_NEG_BANK_MAX_RISE + 1e-4,
            "neg_bank max {adapted_max_neg:.4} exceeded base {base_max_neg:.4} + {ADAPT_NEG_BANK_MAX_RISE:.2}"
        );
        assert!(
            adapted.score_embedding(weak_call) > weak_before + 0.05,
            "weak household call must still improve via directional rotation ({weak_before:.3} -> {:.3})",
            adapted.score_embedding(weak_call)
        );
    }

    #[test]
    fn startup_load_relearns_legacy_oversensitive_adapted_probe_without_losing_calls() {
        let dims = 64;
        let mut w_base = vec![0.0f32; dims];
        w_base[0] = 6.0;
        w_base[1] = 5.5;
        let base = WhisperPhraseProbe {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            language_hint: None,
            dims,
            n_bins: 5,
            win_mel_frames: 100,
            threshold: 0.543,
            media_delta: 0.10,
            sens_delta: 0.25,
            bias: -2.44,
            weights: w_base,
        };
        let norm = |mut v: Vec<f32>| -> Vec<f32> {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for x in &mut v {
                *x /= n + 1e-8;
            }
            v
        };
        let dir = std::env::temp_dir().join(format!(
            "quack-ww-oversens-relearn-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let base_path = dir.join("presets/hey_quack.qwake");
        let persist_path = dir.join("whisper-adapted/hey_quack.qwake");
        fs::create_dir_all(base_path.parent().unwrap()).unwrap();
        fs::create_dir_all(persist_path.parent().unwrap()).unwrap();
        base.save_atomic(&base_path).unwrap();

        let neg_rows: Vec<Vec<f32>> = (10..50)
            .map(|k| {
                let mut v = vec![0.0f32; dims];
                v[k] = 1.0;
                v
            })
            .collect();
        fs::write(
            dir.join("neg_bank.qnb1"),
            NegativeEmbeddingBank::from_embeddings(&neg_rows)
                .unwrap()
                .to_bytes(),
        )
        .unwrap();

        let mut call_v = vec![0.0f32; dims];
        call_v[0] = 0.34;
        call_v[1] = 0.30;
        call_v[2] = 0.89;
        let call = norm(call_v);

        // Simulate legacy over-sensitive persisted probe on disk (+0.13 bias, +0.25 norm).
        let mut legacy = base.clone();
        legacy.bias += 0.13;
        for w in &mut legacy.weights {
            *w *= 1.03;
        }
        let history = PersistedAdaptHistory {
            pos_embs: vec![call.clone()],
            fp_embs: Vec::new(),
            last_max_neg_margin: Some(0.73),
            base_fingerprint: Some(base_probe_fingerprint(&base)),
        };
        save_adapted_probe_atomic(&persist_path, &legacy, &history).unwrap();

        let meta = crate::engine::WakeModelMeta {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: WakeEngineKind::WhisperWake,
            path: dir.join("tiny-encoder.int8.onnx"),
            cluster_paths: vec![base_path, persist_path.clone()],
            language_hint: None,
            user_recorded: false,
            voice_clusters: 0,
            read_only: true,
        };
        let spec = WakeSlotSpec {
            meta,
            detector_cfg: crate::DetectorConfig::default(),
            sensitivity: WakeSensitivityLevel::Normal,
        };
        let slot = build_probe_slot_from_spec(&spec, false).unwrap();
        let base_norm = base
            .weights
            .iter()
            .map(|&x| (x as f64).powi(2))
            .sum::<f64>()
            .sqrt();
        let active_norm = slot
            .active
            .weights
            .iter()
            .map(|&x| (x as f64).powi(2))
            .sum::<f64>()
            .sqrt();
        assert!(
            slot.active.bias <= base.bias + 1e-4,
            "startup must relearn legacy bias-inflated probe ({:.4} -> {:.4})",
            legacy.bias,
            slot.active.bias
        );
        assert!(
            active_norm <= base_norm * 1.001,
            "startup must relearn legacy norm-inflated probe ({base_norm:.4} -> {active_norm:.4})"
        );
        assert_eq!(
            slot.pos_embs,
            vec![call],
            "relearning legacy over-sensitive probe must preserve learned household calls"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
