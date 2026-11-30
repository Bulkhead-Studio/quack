// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! System cues live in the binary and are available without a creative pack.

use std::path::Path;
use std::sync::Arc;

use audio::Clip;

/// Every sound the body makes, by what it means.
pub struct Cues {
    /// Wake word heard (or Talk): "I'm listening".
    pub wake: Arc<Clip>,
    /// A local operation or live voice turn failed.
    pub error: Arc<Clip>,
    /// One ring of the timer bell (repeated with a gap).
    pub bell: Arc<Clip>,
    /// Something done that the user waited for (linked to Home Assistant).
    pub success: Arc<Clip>,
    /// A reminder or a message card.
    pub reminder: Arc<Clip>,
    /// A control of the screen pressed: a very soft tick.
    pub tap: Arc<Clip>,
    /// Back home from Home Assistant's view.
    pub home: Arc<Clip>,
    /// Each of a timer's last ten seconds: a very soft clock tick.
    pub tick: Arc<Clip>,
}

impl Cues {
    /// The bundled system cues.
    pub fn new() -> Cues {
        macro_rules! cue {
            ($name:literal) => {
                Clip::from_wav_bytes(include_bytes!(concat!(
                    "../assets/system-cues/", $name, ".wav"
                )))
                .expect(concat!("invalid built-in system cue: ", $name))
            };
        }
        Cues {
            wake: cue!("wake"),
            error: cue!("error"),
            bell: cue!("bell"),
            success: cue!("success"),
            reminder: cue!("reminder"),
            tap: cue!("tap"),
            home: cue!("home"),
            tick: cue!("tick"),
        }
    }

    /// Optional WAV overrides, with bundled cues for missing or unreadable files.
    pub fn load(dir: &Path) -> Cues {
        let mut c = Cues::new();
        let mut found = 0;
        for (name, slot) in [
            ("wake", &mut c.wake),
            ("error", &mut c.error),
            ("bell", &mut c.bell),
            ("success", &mut c.success),
            ("reminder", &mut c.reminder),
            ("tap", &mut c.tap),
            ("home", &mut c.home),
            ("tick", &mut c.tick),
        ] {
            let path = dir.join(format!("{name}.wav"));
            if !path.exists() {
                continue;
            }
            match Clip::from_wav(&path) {
                Ok(clip) => {
                    *slot = clip;
                    found += 1;
                }
                Err(e) => log::warn!("sound {}: {e}: using the bundled cue", path.display()),
            }
        }
        if found > 0 {
            log::info!("sounds: {found} from {}", dir.display());
        }
        c
    }
}

impl Default for Cues {
    fn default() -> Self {
        Cues::new()
    }
}
