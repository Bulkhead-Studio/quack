// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Camera privacy state for the clock and Settings. The capture service enforces the hardware
//! shutter independently. The installer's systemd units consume the software disable marker.

use std::fs;
use std::io;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const SHUTTER_PATH: &str = "/run/quack-camera/shutter";
const DISABLED_PATH: &str = "/var/lib/quack/camera-disabled";
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const TOAST_DURATION: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraUiState {
    pub hardware_present: bool,
    pub shutter_closed: bool,
    pub streaming_active: bool,
    pub allow_camera: bool,
    pub status_label: String,
    pub toast_message: Option<String>,
}

impl CameraUiState {
    /// Gate UI-owned capture paths on both the household setting and the sampled shutter.
    pub fn capture_allowed(&self) -> bool {
        self.hardware_present && !self.shutter_closed && self.allow_camera
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shutter {
    Open,
    Closed,
}

#[derive(Default)]
struct Observation {
    shutter: Option<Shutter>,
    streaming: bool,
    allow_camera: bool,
    toast: Option<(&'static str, Instant)>,
}

impl Observation {
    fn update(
        &mut self,
        shutter: Option<Shutter>,
        streaming: bool,
        allow_camera: bool,
        now: Instant,
    ) {
        if self.shutter != shutter {
            self.toast = match (self.shutter, shutter) {
                (Some(Shutter::Open), Some(Shutter::Closed)) => {
                    Some(("Camera Covered", now + TOAST_DURATION))
                }
                (Some(Shutter::Closed), Some(Shutter::Open)) => {
                    Some(("Camera Ready", now + TOAST_DURATION))
                }
                _ => None,
            };
        }
        self.shutter = shutter;
        self.streaming = streaming;
        self.allow_camera = allow_camera;
    }

    fn snapshot(&self, now: Instant) -> CameraUiState {
        let streaming_active = self.shutter == Some(Shutter::Open) && self.streaming;
        let status_label = match self.shutter {
            Some(Shutter::Closed) => "Shutter closed",
            Some(Shutter::Open) if streaming_active => "In use",
            Some(Shutter::Open) if self.allow_camera => "Ready",
            _ => "Off",
        };
        CameraUiState {
            hardware_present: self.shutter.is_some(),
            shutter_closed: self.shutter == Some(Shutter::Closed),
            streaming_active,
            allow_camera: self.allow_camera,
            status_label: status_label.into(),
            toast_message: self
                .toast
                .filter(|(_, expires_at)| now < *expires_at)
                .map(|(message, _)| message.into()),
        }
    }
}

/// Owns the background poller. Dropping the monitor disconnects the worker.
pub struct CameraPrivacyMonitor {
    observation: Arc<Mutex<Observation>>,
    settings_tx: Sender<bool>,
}

impl CameraPrivacyMonitor {
    pub fn start() -> io::Result<Self> {
        let observation = Arc::new(Mutex::new(Observation::default()));
        let worker_observation = Arc::clone(&observation);
        let (settings_tx, settings_rx) = mpsc::channel();
        thread::Builder::new()
            .name("camera-privacy".into())
            .spawn(move || {
                loop {
                    let next_poll = Instant::now() + POLL_INTERVAL;
                    let mut shutter = read_shutter();
                    let streaming = shutter == Some(Shutter::Open) && publisher_active();
                    if streaming {
                        shutter = read_shutter();
                    }
                    let allow = matches!(fs::exists(DISABLED_PATH), Ok(false));
                    worker_observation.lock().unwrap().update(
                        shutter,
                        streaming,
                        allow,
                        Instant::now(),
                    );

                    match settings_rx
                        .recv_timeout(next_poll.saturating_duration_since(Instant::now()))
                    {
                        Ok(allow) => {
                            if let Err(error) = write_setting(allow) {
                                eprintln!("camera privacy: could not save Allow Camera: {error}");
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            })?;
        Ok(Self {
            observation,
            settings_tx,
        })
    }

    /// Safe to call from Slint. Reads the last observation and expires toasts on a monotonic clock.
    pub fn snapshot(&self) -> CameraUiState {
        self.observation.lock().unwrap().snapshot(Instant::now())
    }

    /// Queue a setting change without doing disk I/O on the caller's thread.
    /// The next snapshot reports the saved setting. Returns false if the worker has stopped.
    pub fn set_allow_camera(&self, allow: bool) -> bool {
        self.settings_tx.send(allow).is_ok()
    }
}

fn read_shutter() -> Option<Shutter> {
    match fs::read_to_string(SHUTTER_PATH).ok()?.trim() {
        "open" => Some(Shutter::Open),
        "closed" => Some(Shutter::Closed),
        _ => None,
    }
}

fn publisher_active() -> bool {
    let mut cmd = Command::new("timeout");
    crate::airplay::apply_safe_subprocess_env(&mut cmd, &[]);
    cmd.args([
            "0.5",
            "systemctl",
            "is-active",
            "--quiet",
            "quack-camera-publisher.service",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn write_setting(allow: bool) -> io::Result<()> {
    if allow {
        match fs::remove_file(DISABLED_PATH) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    } else {
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(DISABLED_PATH)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutter_transitions_replace_the_toast_and_mask_streaming() {
        let now = Instant::now();
        let mut observed = Observation::default();
        observed.update(Some(Shutter::Open), true, true, now);
        let state = observed.snapshot(now);
        assert!(state.hardware_present && state.streaming_active && state.capture_allowed());
        assert_eq!(state.status_label, "In use");
        assert_eq!(state.toast_message, None);

        let closed_at = now + Duration::from_secs(1);
        observed.update(Some(Shutter::Closed), true, true, closed_at);
        let state = observed.snapshot(closed_at);
        assert!(state.shutter_closed && state.allow_camera);
        assert!(!state.streaming_active && !state.capture_allowed());
        assert_eq!(state.status_label, "Shutter closed");
        assert_eq!(state.toast_message.as_deref(), Some("Camera Covered"));

        let opened_at = closed_at + Duration::from_secs(1);
        observed.update(Some(Shutter::Open), false, true, opened_at);
        let state = observed.snapshot(opened_at);
        assert!(!state.shutter_closed && !state.streaming_active && state.capture_allowed());
        assert_eq!(state.status_label, "Ready");
        assert_eq!(state.toast_message.as_deref(), Some("Camera Ready"));
    }

    #[test]
    fn unchanged_polls_do_not_extend_the_two_second_toast() {
        let now = Instant::now();
        let mut observed = Observation::default();
        observed.update(Some(Shutter::Open), false, true, now);
        observed.update(Some(Shutter::Closed), false, true, now);
        observed.update(Some(Shutter::Closed), false, false, now + POLL_INTERVAL);
        assert_eq!(
            observed
                .snapshot(now + Duration::from_millis(1999))
                .toast_message
                .as_deref(),
            Some("Camera Covered")
        );
        assert_eq!(observed.snapshot(now + TOAST_DURATION).toast_message, None);
    }

    #[test]
    fn missing_hardware_and_software_disable_deny_capture() {
        let now = Instant::now();
        let mut observed = Observation::default();
        observed.update(None, true, true, now);
        let state = observed.snapshot(now);
        assert!(!state.hardware_present && !state.streaming_active && !state.capture_allowed());
        assert_eq!(state.status_label, "Off");

        observed.update(Some(Shutter::Open), false, false, now);
        let state = observed.snapshot(now);
        assert!(state.hardware_present && !state.capture_allowed());
        assert_eq!(state.status_label, "Off");
        assert_eq!(state.toast_message, None);

        // Show real capture while an active publisher is stopping after the toggle is disabled.
        observed.update(Some(Shutter::Open), true, false, now);
        assert!(observed.snapshot(now).streaming_active);
    }
}
