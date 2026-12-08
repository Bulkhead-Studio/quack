// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

#![cfg(feature = "qa")]

use std::path::{Path, PathBuf};

use audio::{Clip, Player};

fn attack_peak(path: &Path) -> u16 {
    let clip = Clip::from_wav(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    let player = Player::headless(48_000);
    player.play(&clip);
    let pcm = player.render_frames(480, 2);
    assert!(
        pcm.iter().any(|n| *n != 0),
        "{} played silence",
        path.display()
    );
    pcm[..96 * 2]
        .iter()
        .map(|n| n.unsigned_abs())
        .max()
        .unwrap()
}

#[test]
fn test_step_at_sample_zero_has_click_free_attack() {
    let path = std::env::temp_dir().join(format!("quack-step-{}.wav", std::process::id()));
    let mut wav = hound::WavWriter::create(
        &path,
        hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )
    .unwrap();
    for _ in 0..4800 {
        wav.write_sample(20_084i16).unwrap();
    }
    wav.finalize().unwrap();
    let peak = attack_peak(&path);
    std::fs::remove_file(path).unwrap();
    assert!(
        peak < 500,
        "sample-zero step peaks at {peak} counts in first 2 ms (limit 499)"
    );
}

#[test]
fn test_real_fixture_wavs_have_click_free_attack() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../crates/quack/assets/system-cues");
    let mut fixtures = vec![
        dir.join("wake.wav"),
        dir.join("home.wav"),
        dir.join("bell.wav"),
        dir.join("tap.wav"),
    ];
    // Optional installed Sounds Pack fixture, supplied explicitly on machines with the pack.
    if let Some(path) = std::env::var_os("QUACK_QA_DUCK_WAV") {
        fixtures.push(PathBuf::from(path));
    }
    let peaks: Vec<_> = fixtures
        .iter()
        .map(|path| (path.file_name().unwrap(), attack_peak(path)))
        .collect();
    assert!(
        peaks.iter().all(|(_, peak)| *peak < 500),
        "first 2 ms peaks (limit 499): {peaks:?}"
    );
    eprintln!("first 2 ms peaks: {peaks:?}");
}
