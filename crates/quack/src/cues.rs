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
    /// The request is still being processed.
    pub thinking: Arc<Clip>,
    /// The window for a spoken follow-up has closed.
    pub conversation_end: Arc<Clip>,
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
                    "../assets/system-cues/",
                    $name,
                    ".wav"
                )))
                .expect(concat!("invalid built-in system cue: ", $name))
            };
        }
        Cues {
            wake: cue!("wake"),
            thinking: cue!("thinking"),
            conversation_end: cue!("conversation_end"),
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
            ("thinking", &mut c.thinking),
            ("conversation_end", &mut c.conversation_end),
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

#[cfg(test)]
mod tests {
    use super::*;
    use audio::{Level, OUTPUT_RATE};

    #[test]
    fn voice_feedback_is_brief_quiet_and_distinct() {
        let cues = Cues::new();
        let wake = Level::of(&cues.wake.samples);
        let ms = OUTPUT_RATE as usize / 1000;
        for cue in [&cues.thinking, &cues.conversation_end] {
            assert!((180..=250).contains(&cue.duration().as_millis()));
            let level = Level::of(&cue.samples);
            assert!((4.0..=10.0).contains(&(wake.rms_dbfs - level.rms_dbfs)));
            assert!(Level::of(&cue.samples[..2 * ms]).peak < 500.0 / 32768.0);
            assert_eq!(cue.samples.last(), Some(&0));
        }

        // Only the thinking cue rebounds after a short gap.
        let rms = |cue: &Clip, start: usize| {
            Level::of(&cue.samples[start * ms..(start + 20) * ms]).rms_dbfs
        };
        let gap = rms(&cues.thinking, 70);
        assert!(rms(&cues.thinking, 10) > gap + 12.0);
        assert!(rms(&cues.thinking, 100) > gap + 12.0);
        assert!(rms(&cues.conversation_end, 100) < rms(&cues.conversation_end, 70));
    }
}
