// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! The synthesized cues (no files to ship): rising for the wake word, falling when done,
//! a bright triple ring for the timer bell. A character may replace them with its own WAVs
//! later ([`crate::Clip::from_wav`]).

use crate::{Clip, OUTPUT_RATE};
use std::sync::Arc;

/// Level of the cues: 0.3 of full scale (-10.5 dBFS peak before the volume).
pub const CUE_AMP: f32 = 0.3;

/// Wake word heard: 660 Hz then 880 Hz.
pub fn wake() -> Arc<Clip> {
    Clip::tones(&[(660.0, 90), (880.0, 110)], 20, CUE_AMP)
}

/// Conversation over (or Home Assistant unreachable): 880 Hz then 660 Hz.
pub fn done() -> Arc<Clip> {
    Clip::tones(&[(880.0, 90), (660.0, 110)], 20, CUE_AMP)
}

/// One ring of the timer bell: 1319 Hz (E6) three times; repeat it with `play_repeated`.
pub fn bell() -> Arc<Clip> {
    Clip::tones(&[(1319.0, 120), (1319.0, 120), (1319.0, 120)], 80, CUE_AMP)
}

/// A soft, 22 ms feedback tick for a volume key. Play with [`crate::Player::play_if_idle`].
pub fn volume_tick() -> Arc<Clip> {
    let frames = OUTPUT_RATE as usize * 22 / 1000;
    let samples = (0..frames)
        .map(|i| {
            let t = i as f32 / OUTPUT_RATE as f32;
            let attack = (t / 0.003).min(1.0);
            let release = (frames - 1 - i) as f32 / (frames - 1) as f32;
            let edge = std::f32::consts::FRAC_PI_2;
            let envelope = (edge * attack).sin().powi(2) * (edge * release).sin().powi(2);
            let tone = (std::f32::consts::TAU * 420.0 * t).sin();
            (tone * envelope * (-t / 0.006).exp() * 2300.0).round() as i16
        })
        .collect();
    Arc::new(Clip { samples })
}

/// The test beep of spike-audio: 880 Hz, 200 ms, 10 ms fades (what `tests/mix.rs` and the
/// bench place at 1.0 s and 2.5 s).
pub fn beep() -> Arc<Clip> {
    Clip::tones(&[(880.0, 200)], 0, CUE_AMP)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_tick_is_short_quiet_and_smooth() {
        let tick = volume_tick();
        let samples = &tick.samples;
        assert_eq!(samples.len(), 1_056);
        assert_eq!(samples.first(), Some(&0));
        assert_eq!(samples.last(), Some(&0));
        let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!((500..1_650).contains(&peak), "peak {peak}");
        assert!(samples.windows(2).all(|w| w[0].abs_diff(w[1]) < 100));
    }
}
