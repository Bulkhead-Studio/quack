// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Pluggable, multi-engine, multi-language wake-word detection for Project Quack.
//!
//! Combines multilingual `WhisperWake` (`tiny-encoder.int8.onnx` + `.qwake` probes with online
//! household MAP adaptation and on-device guided enrollment) for primary wake words and streaming
//! `microWakeWord v2` (TensorFlow Lite Micro with a shared `MwwFrontend`) strictly for offline
//! stopwords and quick-phrases (`stop`, `basta`, `snooze`), behind pluggable traits
//! (`WakeEngine`, `WakeDetectorGroup`, `WakeManager`).

mod cpu;
mod detector;
pub mod engine;
pub mod enroll;
pub mod fbank;
mod ffi;
mod manifest;
pub mod ort_ffi;
pub mod wav;
pub mod whisper_bank;
mod whisper_dispatch;
pub mod whisper_mel;
pub mod whisper_probes;
pub mod whisper_wake;
mod window;

pub use detector::{Detection, Detector, DetectorConfig, Stats};
pub use engine::{
    MAX_ACTIVE_WAKE_WORDS, MicroWakeWordEngine, MicroWakeWordGroup, WakeAdaptationStats,
    WakeDetection, WakeDetectorGroup, WakeEngine, WakeEngineKind, WakeFeedback, WakeManager,
    WakeModelMeta, WakeSensitivityLevel, WakeSlotSpec, inspect_mww_manifest,
};
pub use enroll::{
    ENROLL_TAKES_REQUIRED, EnrollRejectReason, MAX_VOICE_CLUSTERS, ValidatedTake,
    WakeEnrollPreset, compile_enrolled_qwake, compile_probe_from_embeddings, delete_user_wakeword,
    estimate_ambient_floor_dbfs, inspect_qwake_entry, localized_quack_presets, preset_for_language,
    sanitize_wake_id, save_enrolled_qwake, synthetic_kitchen_negative_pcm, trim_and_validate_take,
    write_qwake,
};
pub use manifest::{Manifest, Micro, Model};
pub use ort_ffi::{OrtSession, SileroVad};
pub use whisper_probes::{
    QCMD_MAGIC, QCMD_VERSION, QTURN_DEFAULT_MAX_HOLD_MS, QTURN_MAGIC, QTURN_MAX_HOLD_MS,
    QTURN_MIN_HOLD_MS, QTURN_NUM_CLASSES, QTURN_VERSION, ReflexCommandDetection,
    ReflexCommandEntry, ReflexCommandKind, ReflexCommandMask, TurnProbeLabel, TurnProbeVerdict,
    WHISPER_QCMD_MAX_MEDIA_DELTA, WHISPER_QCMD_MAX_SENS_DELTA, WHISPER_QCMD_REFRACTORY_SAMPLES,
    WhisperCommandBank, WhisperTurnProbe, redacted_qcmd_id,
};
pub use whisper_wake::{
    ADAPT_NEG_BANK_MAX_RISE, ADAPT_NEG_BANK_MIN_MARGIN, AdaptationOutcome, NegativeEmbeddingBank,
    WhisperMelExtractor, WhisperPhraseProbe, WhisperWakeEngine, WhisperWakeGroup, WhisperWakePack,
    WhisperWakeSyncEvaluator, adapt_probe_online, custom_phrase_id, extract_pyramid_windows,
    find_whisper_wake_pack, solve_map_logreg,
};

/// The only sample rate the front end takes.
pub const SAMPLE_RATE: u32 = 16_000;
/// Filterbank channels per feature slice.
pub const FEATURES: usize = 40;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}: {1}")]
    Manifest(std::path::PathBuf, String),
    #[error("{0}: {1}")]
    Model(std::path::PathBuf, String),
    #[error("tensor arena too small even at {0} bytes")]
    Arena(usize),
    #[error("inference failed")]
    Invoke,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// Allowlist helper mapping built-in wake/stop/reflex IDs to themselves while redacting custom
/// user-enrolled phrase IDs to `"custom_phrase"` for zero-PII logs.
pub fn redacted_wake_id(id: &str) -> &'static str {
    match id.trim().to_ascii_lowercase().as_str() {
        "hey_quack" => "hey_quack",
        "okay_alfred" => "okay_alfred",
        "snooze" => "snooze",
        "stop" => "stop",
        "basta" => "basta",
        "alfred" => "alfred",
        "quack" => "quack",
        other => {
            let qcmd = redacted_qcmd_id(other);
            if qcmd != "custom_qcmd" {
                qcmd
            } else {
                "custom_phrase"
            }
        }
    }
}

/// Zero-PII error category label for `wakeword::Error`, stripping embedded filesystem paths
/// and raw wake phrases carried in `Error::Manifest`/`Error::Model`/`Error::Io` display text.
pub fn redacted_error_kind(err: &Error) -> &'static str {
    match err {
        Error::Manifest(..) => "manifest_error",
        Error::Model(..) => "model_error",
        Error::Arena(_) => "arena_too_small",
        Error::Invoke => "invoke_error",
        Error::Io(_) => "io_error",
    }
}

/// ESPHome's quantization of one front-end value to the model's int8 input:
/// `round(value * 256 / 666) - 128`, clamped (666 ~ 25.6 * 26.0, the scale used in training).
pub fn scale_feature(value: u16) -> i8 {
    ffi::scale_feature(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esphome_feature_scaling() {
        assert_eq!(scale_feature(0), -128);
        assert_eq!(scale_feature(332), 0); // 127.6 -> 128 - 128
        assert_eq!(scale_feature(670), 127); // 257.5 -> 258 - 128 = 130, clamped
        assert_eq!(scale_feature(u16::MAX), 127);
    }

    #[test]
    fn matches_the_float_formula_in_range() {
        for f in (0u16..=665).step_by(7) {
            let float = (f as f64 * 256.0) / (25.6 * 26.0) - 128.0;
            let got = scale_feature(f) as f64;
            assert!(
                (got - float.clamp(-128.0, 127.0)).abs() <= 1.0,
                "f={f} got={got} float={float}"
            );
        }
    }

    #[test]
    fn detector_and_manager_are_send() {
        fn send<T: Send>() {}
        send::<Detector>();
        send::<WakeManager>();
        send::<MicroWakeWordGroup>();
        send::<WhisperWakeGroup>();
    }

    #[test]
    fn redacted_wake_id_redacts_custom_phrases() {
        for builtin in [
            "hey_quack",
            "okay_alfred",
            "snooze",
            "stop",
            "basta",
            "alfred",
            "quack",
        ] {
            assert_eq!(redacted_wake_id(builtin), builtin);
        }
        assert_eq!(redacted_wake_id("hey_dana"), "custom_phrase");
        assert_eq!(redacted_wake_id("coffee_please"), "custom_phrase");
    }
}
