// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Startup recovery for the appliance's ALSA DSP. Exit 6 requests the guarded systemd hook.

use std::path::PathBuf;
use std::time::Duration;

use crate::{exit, signals};

const AUDIO_REBOOT: u8 = 6;
const ATTEMPTS: usize = 4;
const RETRY_AFTER: Duration = Duration::from_secs(3);
const HEALTHY_FOR: Duration = Duration::from_secs(600);

/// Opens audio or returns the service exit status, including zero for a requested stop.
pub fn start(
    config: &audio::AudioConfig,
    ultrasonic: Option<audio::UltrasonicConfig>,
    on_event: impl Fn(audio::AudioEvent) + Clone + Send + Sync + 'static,
) -> Result<audio::Audio, u8> {
    let audio = start_with_retries(
        || {
            audio::Audio::start_with_ultrasonic(
                config,
                ultrasonic.clone(),
                Box::new(on_event.clone()),
            )
        },
        signals::stop_requested,
        std::thread::sleep,
    )?;
    if matches!(config.backend, audio::Backend::Alsa)
        && let Some(dir) = std::env::var_os("STATE_DIRECTORY")
    {
        let marker = PathBuf::from(dir).join("audio-reboot");
        if marker.symlink_metadata().is_ok_and(|m| m.is_file())
            && let Err(e) = schedule_rearm(marker, HEALTHY_FOR)
        {
            log::warn!("could not schedule audio recovery marker removal: {e}");
        }
    }
    Ok(audio)
}

fn schedule_rearm(
    marker: PathBuf,
    delay: Duration,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    // Runtime audio failures terminate the process, cancelling this timer as well.
    std::thread::Builder::new()
        .name("audio-rearm".into())
        .spawn(move || {
            std::thread::sleep(delay);
            if let Err(e) = std::fs::remove_file(&marker) {
                log::warn!(
                    "could not clear audio recovery marker {}: {e}",
                    marker.display()
                );
            }
        })
}

fn start_with_retries<T>(
    mut start: impl FnMut() -> Result<T, audio::Error>,
    stopped: impl Fn() -> bool,
    mut sleep: impl FnMut(Duration),
) -> Result<T, u8> {
    let mut attempt = 1;
    while !stopped() {
        let result = start();
        if stopped() {
            break;
        }
        let error = match result {
            Ok(audio) => return Ok(audio),
            Err(error) => error,
        };
        let code = match &error {
            error if error.is_device_unavailable() => AUDIO_REBOOT,
            audio::Error::Unsupported(_) => exit::DATA,
            _ => exit::SUBSYSTEM,
        };
        if code != AUDIO_REBOOT || attempt == ATTEMPTS {
            log::error!(event = "audio_error", error = error.to_string().as_str(); "audio: {error}");
            return Err(if stopped() { exit::OK } else { code });
        }
        log::warn!("audio: {error} (attempt {attempt}/{ATTEMPTS}), retrying in {RETRY_AFTER:?}");
        sleep(RETRY_AFTER);
        attempt += 1;
    }
    Err(exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::cell::Cell;

    #[test]
    fn working_audio_rearms_the_reboot_guard() {
        let state = tempfile::tempdir().unwrap();
        let marker = state.path().join("audio-reboot");
        std::fs::write(&marker, []).unwrap();
        let delay = Duration::from_millis(25);
        let started = std::time::Instant::now();
        schedule_rearm(marker.clone(), delay)
            .unwrap()
            .join()
            .unwrap();
        assert!(started.elapsed() >= delay);
        assert!(!marker.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn missing_playback_or_capture_pcm_preserves_alsa_errno() {
        for (playback, capture) in [("quack_missing_pcm", "null"), ("null", "quack_missing_pcm")] {
            let cfg = audio::AudioConfig {
                playback_device: playback.into(),
                capture_device: capture.into(),
                ..Default::default()
            };
            for ultrasonic in [None, Some(audio::UltrasonicConfig::default())] {
                let err = audio::Audio::start_with_ultrasonic(&cfg, ultrasonic, Box::new(|_| {}))
                    .err()
                    .expect("missing PCM must fail to open");
                let audio::Error::Io(source) = err else {
                    panic!("lost PCM error: {err}")
                };
                let alsa = source
                    .get_ref()
                    .unwrap()
                    .downcast_ref::<alsa::Error>()
                    .unwrap();
                assert_eq!(alsa.errno(), libc::ENOENT);
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn pcm_error(errno: i32) -> audio::Error {
        audio::Error::Io(std::io::Error::other(alsa::Error::new(
            "snd_pcm_hw_params",
            errno,
        )))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_persistent_dsp_errors_request_reboot() {
        for errno in [libc::ETIMEDOUT, libc::EIO, libc::ENODEV, libc::ENXIO] {
            let mut waits = Vec::new();
            let mut attempts = 0;
            let result = start_with_retries(
                || {
                    attempts += 1;
                    Err::<(), _>(pcm_error(errno))
                },
                || false,
                |duration| waits.push(duration),
            );
            assert_eq!(result, Err(6), "errno {errno}");
            assert_eq!(attempts, 4);
            assert_eq!(waits, [Duration::from_secs(3); 3]);
        }
        for errno in [libc::ENOENT, libc::EBUSY, libc::EINVAL, libc::EACCES] {
            assert_eq!(
                start_with_retries(|| Err::<(), _>(pcm_error(errno)), || false, |_| {}),
                Err(exit::SUBSYSTEM)
            );
        }
    }

    #[test]
    fn configuration_and_non_alsa_io_never_request_reboot() {
        for (error, code) in [
            (audio::Error::Unsupported("channels".into()), exit::DATA),
            (audio::Error::Feature("alsa"), exit::SUBSYSTEM),
            (audio::Error::Device("timed out".into()), exit::SUBSYSTEM),
            (
                audio::Error::Io(std::io::Error::from_raw_os_error(libc::EIO)),
                exit::SUBSYSTEM,
            ),
        ] {
            let mut error = Some(error);
            assert_eq!(
                start_with_retries(
                    || Err::<(), _>(error.take().unwrap()),
                    || false,
                    |_| panic!("unexpected retry")
                ),
                Err(code)
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stop_during_retry_wait_exits_cleanly_without_reopening() {
        let stop = Cell::new(false);
        let mut attempts = 0;
        let result = start_with_retries(
            || {
                attempts += 1;
                Err::<(), _>(pcm_error(libc::ETIMEDOUT))
            },
            || stop.get(),
            |_| stop.set(true),
        );
        assert_eq!(result, Err(exit::OK));
        assert_eq!(attempts, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stop_during_final_open_overrides_its_error() {
        let attempts = Cell::new(0);
        let result = start_with_retries(
            || {
                attempts.set(attempts.get() + 1);
                Err::<(), _>(pcm_error(libc::EIO))
            },
            || attempts.get() == ATTEMPTS,
            |_| {},
        );
        assert_eq!(result, Err(exit::OK));
        assert_eq!(attempts.get(), 4);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stop_during_a_successful_retry_still_exits_cleanly() {
        let attempts = Cell::new(0);
        let result = start_with_retries(
            || {
                attempts.set(attempts.get() + 1);
                if attempts.get() == 1 {
                    Err(pcm_error(libc::EIO))
                } else {
                    Ok(())
                }
            },
            || attempts.get() == 2,
            |_| {},
        );
        assert_eq!(result, Err(exit::OK));
        assert_eq!(attempts.get(), 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn transient_dsp_error_can_recover_without_reboot() {
        let mut attempts = 0;
        let result = start_with_retries(
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(pcm_error(libc::ENODEV))
                } else {
                    Ok(42)
                }
            },
            || false,
            |_| {},
        );
        assert_eq!(result, Ok(42));
        assert_eq!(attempts, 3);
    }
}
