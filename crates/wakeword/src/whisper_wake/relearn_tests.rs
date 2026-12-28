// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! What a display has learned from its own household must survive a new wake model.

use super::*;

const DIMS: usize = 64;

fn unit(parts: &[(usize, f32)]) -> Vec<f32> {
    let mut v = vec![0.0f32; DIMS];
    parts.iter().for_each(|&(i, x)| v[i] = x);
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter().map(|x| x / n).collect()
}

fn model(weights: &[(usize, f32)]) -> WhisperPhraseProbe {
    let mut w = vec![0.0f32; DIMS];
    weights.iter().for_each(|&(i, x)| w[i] = x);
    WhisperPhraseProbe {
        id: "hey_quack".into(),
        phrase: "Hey Quack".into(),
        language_hint: None,
        dims: DIMS,
        n_bins: 5,
        win_mel_frames: 100,
        threshold: 0.60,
        media_delta: 0.10,
        sens_delta: 0.25,
        bias: -0.50,
        weights: w,
    }
}

fn old_model() -> WhisperPhraseProbe {
    model(&[(0, 2.0), (1, 2.0)])
}

/// A display that learned `calls` and one false wake on the old model, then got the new model.
fn updated_display(name: &str, calls: &[Vec<f32>], background: &[Vec<f32>]) -> (WakeSlotSpec, PathBuf, WhisperPhraseProbe) {
    let dir = std::env::temp_dir().join(format!("quack-ww-relearn-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let (base, learned) = (dir.join("presets/hey_quack.qwake"), dir.join("whisper-adapted/hey_quack.qwake"));
    fs::create_dir_all(base.parent().unwrap()).unwrap();
    fs::create_dir_all(learned.parent().unwrap()).unwrap();
    fs::write(dir.join("neg_bank.qnb1"), NegativeEmbeddingBank::from_embeddings(background).unwrap().to_bytes()).unwrap();
    let (old, new) = (old_model(), model(&[(0, 2.1), (1, 1.9), (3, 0.2)]));
    let history = PersistedAdaptHistory {
        pos_embs: calls.to_vec(),
        fp_embs: vec![unit(&[(0, 0.35), (1, 0.10), (3, 0.93)])],
        last_max_neg_margin: None,
        base_fingerprint: Some(base_probe_fingerprint(&old)),
    };
    save_adapted_probe_atomic(&learned, &old, &history).unwrap();
    new.save_atomic(&base).unwrap();
    let meta = crate::engine::WakeModelMeta {
        id: "hey_quack".into(),
        phrase: "Hey Quack".into(),
        engine: WakeEngineKind::WhisperWake,
        path: dir.join("tiny-encoder.int8.onnx"),
        cluster_paths: vec![base, learned.clone()],
        language_hint: None,
        user_recorded: false,
        voice_clusters: 0,
        read_only: true,
    };
    let spec = WakeSlotSpec { meta, detector_cfg: crate::DetectorConfig::default(), sensitivity: WakeSensitivityLevel::Normal };
    (spec, learned, new)
}

fn quiet_background() -> Vec<Vec<f32>> {
    (10..50).map(|k| unit(&[(k, 1.0)])).collect()
}

#[test]
fn a_new_model_keeps_the_calls_a_display_has_learned() {
    let calls: Vec<_> = [4, 5, 6].iter().map(|&k| unit(&[(0, 0.45), (1, 0.36), (2, 0.79), (k, 0.17)])).collect();
    let nonsense = unit(&[(0, -0.8), (1, -0.6)]);
    let (spec, learned, new) = updated_display("keeps", &[calls.clone(), vec![nonsense]].concat(), &quiet_background());

    let slot = build_probe_slot_from_spec(&spec, false).unwrap();
    assert_eq!(slot.base.weights, new.weights);
    assert_eq!(slot.pos_embs, calls, "the household's calls stay; one the new model finds absurd does not");
    assert!(slot.fp_embs.is_empty(), "old guesses about false wakes are not carried over");
    for call in &calls {
        assert!(
            slot.active.score_embedding(call) > new.score_embedding(call) + 0.05,
            "the new model must know this voice better after learning it again"
        );
    }

    // The next start finds it on disk, bound to the new model.
    let (_, history) = load_qwake_with_history(&learned).unwrap();
    assert_eq!(history.base_fingerprint, Some(base_probe_fingerprint(&new)));
    let again = build_probe_slot_from_spec(&spec, false).unwrap();
    assert!(again.has_persisted_adaptation && again.active == slot.active && again.pos_embs == calls);
}

#[test]
fn a_refused_relearning_runs_the_plain_new_model_and_loses_no_call() {
    // Ordinary sound that already sits at the safety margin: the gates refuse any pull towards it.
    let call = unit(&[(0, 0.45), (1, 0.36), (2, 0.79)]);
    let close = vec![unit(&[(0, 0.42), (1, 0.42), (2, 0.80)])];
    for (name, background, has_bank) in [("refused", close, true), ("no-bank", quiet_background(), false)] {
        let (spec, learned, new) = updated_display(name, std::slice::from_ref(&call), &background);
        if !has_bank {
            fs::remove_file(spec.meta.path.with_file_name("neg_bank.qnb1")).unwrap();
        }
        let slot = build_probe_slot_from_spec(&spec, false).unwrap();
        assert_eq!(slot.active, new, "{name}");
        assert!(!slot.has_persisted_adaptation, "{name}");
        assert_eq!(slot.pos_embs, [call.clone()], "{name}: the next confirmed call learns together with this one");
        assert_eq!(load_qwake_with_history(&learned).unwrap().1.pos_embs, [call.clone()], "{name}: a restart still finds it");
    }
}

#[test]
fn a_model_replaced_while_running_keeps_the_calls_but_a_word_recorded_anew_starts_over() {
    let call = unit(&[(0, 0.45), (1, 0.36), (2, 0.79)]);
    for recorded_at_home in [false, true] {
        let name = if recorded_at_home { "recorded" } else { "shipped" };
        let (mut spec, learned, new) = updated_display(name, std::slice::from_ref(&call), &quiet_background());
        spec.meta.user_recorded = recorded_at_home;
        old_model().save_atomic(&spec.meta.cluster_paths[0]).unwrap();
        let running = SharedWhisperWakeState::new(vec![build_probe_slot_from_spec(&spec, false).unwrap()], None);
        assert_eq!(running.adaptation_stats().adapt_pos, 1);

        new.save_atomic(&spec.meta.cluster_paths[0]).unwrap();
        assert!(reload_slots_into_shared(&running, std::slice::from_ref(&spec)));
        let slots = running.slots.read().unwrap();
        assert_eq!(slots[0].base.weights, new.weights);
        assert_eq!((slots[0].pos_embs.len(), learned.exists()), if recorded_at_home { (0, false) } else { (1, true) }, "{name}");
        assert_eq!(slots[0].active == slots[0].base, recorded_at_home, "{name}");
    }
}

#[test]
fn a_word_switched_off_keeps_its_calls_until_it_is_deleted() {
    let call = unit(&[(0, 0.45), (1, 0.36), (2, 0.79)]);
    let (spec, learned, new) = updated_display("off", std::slice::from_ref(&call), &quiet_background());
    let model_file = &spec.meta.cluster_paths[0];
    old_model().save_atomic(model_file).unwrap();
    let start = || SharedWhisperWakeState::new(vec![build_probe_slot_from_spec(&spec, false).unwrap()], None);

    let running = start();
    new.save_atomic(model_file).unwrap();
    assert!(reload_slots_into_shared(&running, &[]));
    assert!(learned.exists(), "a better model arrived while the word was switched off");

    let running = start();
    fs::remove_file(model_file).unwrap();
    assert!(reload_slots_into_shared(&running, &[]));
    assert!(!learned.exists());
}
