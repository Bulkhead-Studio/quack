// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! The speaker volume in percent, as the volume keys, the screen and (later) Home Assistant
//! see it, put on the card's amplifier control (`[audio] volume_control`, on the ThinkSmart View
//! the TAS5782M's 'Speaker Amp Master': 0-85, 1 dB per step, 85 = 0 dB).
//!
//! The percentage moves in `volume_step` steps between `volume_step` % and 100 %. The curve is
//! linear in the control's steps, so linear in dB on a dB control: the lowest step is
//! `volume_min_amp`, 100 % is `volume_max_amp` (the ceiling: the body never writes more). With
//! the defaults (5 %, 47, 85) every step is exactly 2 dB, 5 % = -38 dB and 100 % = 0 dB (the
//! level Lenovo's own firmware always played at; the ceiling was chosen by ear, 2026-11-04).
//!
//! Without the control (the simulator, another card, `volume_control = ""`) the same curve
//! goes on the software gain of the mix: 100 % = `[audio] volume`, every step below it the same
//! dB lower. The audio crate never touches mixer controls (its own rule): this module does.

use std::time::{Duration, Instant};

use audio::{AudioRail, Player};

/// Safety floor for independent alarm/timer volume so alarms can never be silenced to 0 %.
pub const ALARM_VOLUME_MIN_PERCENT: u8 = 30;
/// Default alarm/timer volume percentage before user customization.
pub const ALARM_VOLUME_DEFAULT_PERCENT: u8 = 65;

/// What asks for a change: a volume key (one step) or a value (Home Assistant over MQTT, M2b;
/// nothing sends it yet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeRequest {
    /// +1 up, -1 down; `repeat` = generated while the key is held.
    Step { dir: i32, repeat: bool },
    /// A percentage (snapped to the steps).
    Set(u8),
    /// A percentage as it is, off the steps (the AirPlay sender's slider: its 16 steps of
    /// 6.25 % would land 5 and 10 % apart on ours). Within the lowest step..100.
    Exact(u8),
}

/// Percent ↔ control value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Curve {
    /// The control's value at the lowest step.
    pub min_amp: i64,
    /// The control's value at 100 % (the ceiling).
    pub max_amp: i64,
    /// Step in percent (also the lowest percentage).
    pub step: u8,
}

impl Curve {
    fn lowest(&self) -> u8 {
        self.step.clamp(1, 100)
    }

    /// `p` snapped to the steps, within 0..=100 (0 = muted).
    pub fn snap(&self, p: u8) -> u8 {
        let s = self.lowest() as u32;
        let p = p.min(100) as u32;
        (((p + s / 2) / s) * s).clamp(0, 100) as u8
    }

    /// The control's value for `p` percent (0 = muted / zero amp).
    pub fn amp(&self, p: u8) -> i64 {
        if p == 0 {
            return 0;
        }
        let lo = self.lowest() as f64;
        let p = (p.min(100) as f64).max(lo);
        if lo >= 100.0 {
            return self.max_amp;
        }
        let k = (p - lo) / (100.0 - lo);
        let v = self.min_amp as f64 + (self.max_amp - self.min_amp) as f64 * k;
        (v.round() as i64).min(self.max_amp)
    }

    /// The percentage (on the steps) closest to the control's value `amp`.
    pub fn percent(&self, amp: i64) -> u8 {
        if amp <= 0 {
            return 0;
        }
        let lo = self.lowest() as f64;
        if self.max_amp <= self.min_amp {
            return 100;
        }
        let k = (amp - self.min_amp) as f64 / (self.max_amp - self.min_amp) as f64;
        let p = lo + k * (100.0 - lo);
        self.snap(p.clamp(0.0, 100.0).round() as u8)
    }

    /// One step up (`dir` > 0) or down from `p` (a value off the steps goes to the next one),
    /// stepping down to 0 (muted) from the lowest audible step and back up to `step` from 0.
    pub fn step_from(&self, p: u8, dir: i32) -> u8 {
        let s = self.lowest() as i32;
        let p = p.min(100) as i32;
        let n = if dir > 0 {
            (p / s + 1) * s
        } else if dir < 0 {
            ((p + s - 1) / s - 1) * s
        } else {
            p
        };
        n.clamp(0, 100) as u8
    }
}

/// Where the level goes.
pub enum Output {
    /// The card's control (ALSA simple mixer element).
    #[cfg(target_os = "linux")]
    Amp(Amp),
    /// The software gain of the mix: 100 % = `base`.
    Gain { player: Player, base: f32 },
    /// Nowhere (tests): the value is only remembered.
    Memory(i64),
}

/// The amplifier control through the ALSA mixer API.
#[cfg(target_os = "linux")]
pub struct Amp {
    mixer: alsa::mixer::Mixer,
    id: alsa::mixer::SelemId,
    name: String,
    card: String,
    range: (i64, i64),
}

#[cfg(target_os = "linux")]
impl Amp {
    pub fn open(card: &str, control: &str) -> Result<Amp, String> {
        use alsa::mixer::{Mixer, SelemId};
        let mixer = Mixer::new(card, false).map_err(|e| format!("mixer {card}: {e}"))?;
        let id = SelemId::new(control, 0);
        let range = {
            let s = mixer
                .find_selem(&id)
                .ok_or_else(|| format!("mixer {card}: no control '{control}'"))?;
            if !s.has_playback_volume() {
                return Err(format!("mixer {card}: '{control}' has no playback volume"));
            }
            s.get_playback_volume_range()
        };
        Ok(Amp {
            mixer,
            id,
            name: control.into(),
            card: card.into(),
            range,
        })
    }

    pub fn range(&self) -> (i64, i64) {
        self.range
    }

    /// The control's value now (re-read: someone may have used amixer).
    pub fn get(&self) -> Result<i64, String> {
        let _ = self.mixer.handle_events();
        let s = self
            .mixer
            .find_selem(&self.id)
            .ok_or_else(|| format!("'{}' is gone", self.name))?;
        s.get_playback_volume(alsa::mixer::SelemChannelId::mono())
            .map_err(|e| format!("'{}': {e}", self.name))
    }

    /// The control's value in dB, if it has a dB scale.
    pub fn db(&self, v: i64) -> Option<f32> {
        let s = self.mixer.find_selem(&self.id)?;
        s.ask_playback_vol_db(v).ok().map(|m| m.to_db())
    }

    pub fn set(&self, v: i64) -> Result<(), String> {
        let s = self
            .mixer
            .find_selem(&self.id)
            .ok_or_else(|| format!("'{}' is gone", self.name))?;
        s.set_playback_volume_all(v)
            .map_err(|e| format!("'{}' = {v}: {e}", self.name))
    }
}

/// Restores `TX1 HPF Cutoff` and `TX2 HPF Cutoff` to `75Hz` on Qualcomm WCD9306/MSM8916
/// digital codecs (e.g. Lenovo ThinkSmart View) after the capture stream has opened.
///
/// Mainline Linux `msm8916_wcd_digital_enable_dec()` shifts the cutoff field before comparing
/// against an unshifted constant, unconditionally overwriting both DMIC HPFs to `150 Hz` on
/// every capture open (attenuating adult male F0 fundamentals at 85–150 Hz). Setting `75Hz`
/// post-open preserves full vocal fundamentals while still blocking 50/60 Hz hum and DC.
/// Best-effort and non-fatal when running on other hardware or the desktop simulator.
pub fn tune_capture_hpf(card: &str) {
    #[cfg(target_os = "linux")]
    {
        use alsa::mixer::{Mixer, SelemChannelId, SelemId};
        if card.is_empty() {
            return;
        }
        let Ok(mixer) = Mixer::new(card, false) else {
            return;
        };
        for name in ["TX1 HPF Cutoff", "TX2 HPF Cutoff"] {
            let id = SelemId::new(name, 0);
            let Some(selem) = mixer.find_selem(&id) else {
                continue;
            };
            if !selem.is_enumerated() {
                continue;
            }
            if let Ok(items) = selem.iter_enum() {
                for (idx, item) in items.enumerate() {
                    if item.as_deref() == Ok("75Hz") {
                        match selem.set_enum_item(SelemChannelId::FrontLeft, idx as u32) {
                            Ok(()) => log::info!("audio: set {card} '{name}' = 75Hz"),
                            Err(e) => log::debug!("audio: could not set '{name}' = 75Hz: {e}"),
                        }
                        break;
                    }
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = card;
}

/// The volume settings (`[audio]`).
#[derive(Debug, Clone)]
pub struct VolumeConfig {
    /// "" = the software gain.
    pub control: String,
    pub card: String,
    pub curve: Curve,
    /// `[audio] volume`: the software gain at 100 % when there is no control.
    pub base_gain: f32,
}

/// The current volume and where it goes (owned by the core thread).
pub struct Volume {
    curve: Curve,
    percent: u8,
    alarm_percent: u8,
    out: Output,
    /// Changed and not saved yet (saved a second after the last change).
    dirty_since: Option<Instant>,
    /// Alarm volume changed and pending persistence.
    alarm_dirty_since: Option<Instant>,
    /// Hardware/software output temporarily raised to `max(percent, alarm_percent)` while ringing.
    alarm_override_active: bool,
    /// True while user speaker mute is engaged (silences hardware ALSA amp while preserving `percent`).
    muted: bool,
    /// Pre-lease percentage saved while hardware shadow-mute is active (QA 0 dB guard).
    shadow_mute_saved: Option<u8>,
}

impl Volume {
    /// Opens the output and applies the saved level; without one, the level found on the
    /// control (above the ceiling it is lowered to the ceiling).
    pub fn open(cfg: &VolumeConfig, player: &Player, saved: Option<u8>) -> Volume {
        let gain = || Output::Gain {
            player: player.clone(),
            base: cfg.base_gain,
        };
        #[cfg(target_os = "linux")]
        let out = if cfg.control.is_empty() {
            gain()
        } else {
            match Amp::open(&cfg.card, &cfg.control) {
                Ok(a) => Output::Amp(a),
                Err(e) => {
                    log::warn!("volume: {e}; the software gain is used");
                    gain()
                }
            }
        };
        #[cfg(not(target_os = "linux"))]
        let out = gain();
        Volume::with_output(cfg.curve, out, saved)
    }

    pub fn with_output(curve: Curve, out: Output, saved: Option<u8>) -> Volume {
        let mut curve = curve;
        #[cfg(target_os = "linux")]
        if let Output::Amp(a) = &out {
            let (lo, hi) = a.range();
            curve.max_amp = curve.max_amp.clamp(lo, hi);
            curve.min_amp = curve.min_amp.clamp(lo, curve.max_amp);
        }
        let mut v = Volume {
            curve,
            percent: 100,
            alarm_percent: ALARM_VOLUME_DEFAULT_PERCENT,
            out,
            dirty_since: None,
            alarm_dirty_since: None,
            alarm_override_active: false,
            muted: false,
            shadow_mute_saved: None,
        };
        let found = v.read();
        match (saved, found) {
            (Some(p), _) => {
                // Never boot at silent 0% (alarms and bells must remain audible after reboot).
                v.percent = p.clamp(v.curve.step.max(5), 100);
                v.write();
                v.log("restored");
            }
            (None, Some(a)) => {
                v.percent = curve.percent(a);
                if a > curve.max_amp {
                    v.write();
                    v.log("lowered to the ceiling");
                } else {
                    v.log("found");
                }
            }
            (None, None) => {
                v.write();
                v.log("set");
            }
        }
        v
    }

    fn read(&self) -> Option<i64> {
        match &self.out {
            #[cfg(target_os = "linux")]
            Output::Amp(a) => a.get().map_err(|e| log::warn!("volume: {e}")).ok(),
            Output::Gain { .. } => None,
            Output::Memory(v) => Some(*v),
        }
    }

    fn effective_output_percent(&self) -> u8 {
        if self.alarm_override_active {
            if self.muted {
                self.alarm_percent
            } else {
                self.percent.max(self.alarm_percent)
            }
        } else {
            self.percent
        }
    }

    fn write(&mut self) {
        if self.muted && !self.alarm_override_active {
            if let Err(e) = self.write_muted() {
                log::warn!("volume: {e}");
            }
            return;
        }
        let eff = self.effective_output_percent();
        if let Err(e) = self.write_percent(eff) {
            log::warn!("volume: {e}");
        }
    }

    fn write_muted(&mut self) -> Result<(), String> {
        if self.shadow_mute_saved.is_some() {
            return Ok(());
        }
        match &mut self.out {
            #[cfg(target_os = "linux")]
            Output::Amp(a) => a.set(a.range().0)?,
            // Software gain relies on MixBus::set_speaker_muted so Alarms bypass mute
            // and 0 dB QA silent_tap can still observe internal AudioTap frames.
            Output::Gain { .. } => {}
            Output::Memory(v) => *v = 0,
        }
        Ok(())
    }

    pub fn is_muted(&self) -> bool {
        self.muted
    }

    pub fn set_muted(&mut self, muted: bool) {
        if self.muted == muted {
            return;
        }
        self.muted = muted;
        self.write();
        log::info!(
            event = "volume_mute",
            muted = muted,
            percent = self.percent as u64;
            "volume {}",
            if muted { "muted" } else { "unmuted" }
        );
    }

    fn write_percent(&mut self, percent: u8) -> Result<(), String> {
        if self.shadow_mute_saved.is_some() {
            // Hardware amplifier stays pinned to minimum (0) while shadow-muted;
            // only in-memory test state tracks the simulated step. When MixBus silent tap
            // is active (`0 dB` physical guarantee), update `Output::Gain` so AudioTap can
            // still verify alarm/media rails digitally.
            match &mut self.out {
                Output::Memory(v) => *v = 0,
                Output::Gain { player, base } if player.is_silent_tap() => {
                    if percent == 0 {
                        player.set_volume(0.0);
                    } else {
                        let amp = self.curve.amp(percent);
                        let db = (amp - self.curve.max_amp) as f32;
                        player.set_volume(*base * 10f32.powf(db / 20.0));
                    }
                }
                _ => {}
            }
            return Ok(());
        }
        if percent == 0 {
            match &mut self.out {
                #[cfg(target_os = "linux")]
                Output::Amp(a) => a.set(a.range().0)?,
                Output::Gain { player, .. } => {
                    player.set_volume(0.0);
                }
                Output::Memory(v) => *v = 0,
            }
            return Ok(());
        }
        let amp = self.curve.amp(percent);
        match &mut self.out {
            #[cfg(target_os = "linux")]
            Output::Amp(a) => a.set(amp)?,
            Output::Gain { player, base } => {
                let db = (amp - self.curve.max_amp) as f32;
                player.set_volume(*base * 10f32.powf(db / 20.0));
            }
            Output::Memory(v) => *v = amp,
        }
        Ok(())
    }

    /// Pin hardware amplifier / gain to minimum (`0`) during silent QA runs while letting UI
    /// volume sliders and `percent()` behave normally in shadow state, then restore cleanly.
    pub fn set_shadow_mute(&mut self, mute: bool) {
        if mute {
            if self.shadow_mute_saved.is_none() {
                self.shadow_mute_saved = Some(self.percent);
                match &mut self.out {
                    #[cfg(target_os = "linux")]
                    Output::Amp(a) => {
                        let (lo, _) = a.range();
                        if let Err(e) = a.set(lo) {
                            log::warn!("volume shadow mute: {e}");
                        }
                    }
                    Output::Gain { player, .. } => {
                        // When MixBus silent tap is active, hardware output is already forced to
                        // digital zero after the tap; zeroing MixBus software gain would silence
                        // AudioTap itself.
                        if !player.is_silent_tap() {
                            player.set_volume(0.0);
                        }
                    }
                    Output::Memory(v) => *v = 0,
                }
                log::info!(
                    event = "volume_shadow_mute",
                    muted = true,
                    saved_percent = self.percent as u64;
                    "volume shadow-muted for silent QA (saved {}%)",
                    self.percent
                );
            }
        } else if let Some(saved) = self.shadow_mute_saved.take() {
            self.percent = saved;
            self.dirty_since = None;
            self.write();
            self.log("restored after silent QA");
        }
    }

    pub fn is_shadow_muted(&self) -> bool {
        self.shadow_mute_saved.is_some()
    }

    fn log(&self, what: &str) {
        let amp = self.curve.amp(self.percent);
        let (to, db) = match &self.out {
            #[cfg(target_os = "linux")]
            Output::Amp(a) => (format!("{} '{}'", a.card, a.name), a.db(amp)),
            Output::Gain { .. } => ("software gain".to_string(), None),
            Output::Memory(_) => ("memory".to_string(), None),
        };
        let db = db.map_or(String::new(), |d| format!(", {d:.0} dB"));
        log::info!(
            event = "volume",
            percent = self.percent as u64,
            amp = amp;
            "volume {}% ({what}): {to} = {amp}{db}",
            self.percent
        );
    }

    pub fn percent(&self) -> u8 {
        self.percent
    }

    pub fn curve(&self) -> Curve {
        self.curve
    }

    /// The control's value written for the current percentage.
    pub fn amp(&self) -> i64 {
        self.curve.amp(self.percent)
    }

    /// Applies a request; returns whether the level changed.
    pub fn apply(&mut self, req: VolumeRequest, now: Instant) -> bool {
        self.try_apply(req, now).unwrap_or_else(|e| {
            log::warn!("volume: {e}");
            false
        })
    }

    pub fn try_apply(&mut self, req: VolumeRequest, now: Instant) -> Result<bool, String> {
        let new = match req {
            VolumeRequest::Step { dir, .. } => self.curve.step_from(self.percent, dir),
            VolumeRequest::Set(p) => self.curve.snap(p),
            VolumeRequest::Exact(p) => p.min(100),
        };
        if new == self.percent {
            return Ok(false);
        }
        self.percent = new;
        if self.muted && !self.alarm_override_active {
            self.write_muted()?;
        } else {
            let eff = self.effective_output_percent();
            self.write_percent(eff)?;
        }
        self.dirty_since = Some(now);
        log::debug!("volume {}% = {}", new, self.amp());
        Ok(true)
    }

    /// Independent floor-protected Alarm & Timer rail percentage (`30..=100`).
    pub fn alarm_percent(&self) -> u8 {
        self.alarm_percent
    }

    pub fn set_initial_alarm_percent(&mut self, percent: u8) {
        self.alarm_percent = percent.clamp(ALARM_VOLUME_MIN_PERCENT, 100);
        if self.alarm_override_active {
            self.write();
        }
    }

    pub fn alarm_override_active(&self) -> bool {
        self.alarm_override_active
    }

    /// Adjusts `alarm_volume_pct` (floored at [`ALARM_VOLUME_MIN_PERCENT`]).
    pub fn try_apply_alarm(&mut self, req: VolumeRequest, now: Instant) -> Result<bool, String> {
        let new = match req {
            VolumeRequest::Step { dir, .. } => {
                if self.alarm_percent <= ALARM_VOLUME_MIN_PERCENT && dir < 0 {
                    ALARM_VOLUME_MIN_PERCENT
                } else {
                    self.curve
                        .step_from(self.alarm_percent, dir)
                        .clamp(ALARM_VOLUME_MIN_PERCENT, 100)
                }
            }
            VolumeRequest::Set(p) => self.curve.snap(p).clamp(ALARM_VOLUME_MIN_PERCENT, 100),
            VolumeRequest::Exact(p) => p.clamp(ALARM_VOLUME_MIN_PERCENT, 100),
        };
        if new == self.alarm_percent {
            return Ok(false);
        }
        self.alarm_percent = new;
        self.alarm_dirty_since = Some(now);
        if self.alarm_override_active {
            let eff = self.effective_output_percent();
            self.write_percent(eff)?;
        }
        log::debug!("alarm volume {}%", new);
        Ok(true)
    }

    pub fn apply_alarm(&mut self, req: VolumeRequest, now: Instant) -> bool {
        self.try_apply_alarm(req, now).unwrap_or_else(|e| {
            log::warn!("alarm volume: {e}");
            false
        })
    }

    /// Temporarily raises output ceiling to `max(percent, alarm_percent)` while an alarm or
    /// timer rings. Strictly obeys [`Self::is_shadow_muted`], never unmuting physical amps during
    /// `0 dB` QA.
    pub fn begin_alarm_override(&mut self) {
        self.alarm_override_active = true;
        self.write();
    }

    /// Restores physical/master output back to [`Self::percent`] when ringing ends.
    pub fn end_alarm_override(&mut self) {
        if self.alarm_override_active {
            self.alarm_override_active = false;
            self.write();
        }
    }

    /// Relative linear software gains `[Alarm, Voice, Media, Earcon]` keeping Alarm decoupled
    /// from muted Media and capping `Voice` during Night Mode without attenuating `Media`.
    pub fn rail_gains(
        &self,
        night_active: bool,
        night_voice_cap_pct: u8,
    ) -> [(AudioRail, f32); AudioRail::COUNT] {
        let hw_pct = self.effective_output_percent();
        let rel = |target_pct: u8| -> f32 {
            if target_pct == 0 || hw_pct == 0 {
                return 0.0;
            }
            if target_pct >= hw_pct {
                return 1.0;
            }
            let diff_db = (self.curve.amp(target_pct) - self.curve.amp(hw_pct)) as f32;
            10f32.powf(diff_db / 20.0).clamp(0.0, 1.0)
        };
        let voice_target = if night_active {
            self.percent.min(night_voice_cap_pct.clamp(5, 100))
        } else {
            self.percent
        };
        let media_target = self.percent;
        let alarm_target = self.alarm_percent;
        [
            (AudioRail::Alarm, rel(alarm_target)),
            (AudioRail::Voice, rel(voice_target)),
            (AudioRail::Media, rel(media_target)),
            (AudioRail::Earcon, rel(self.percent)),
        ]
    }

    pub fn apply_rail_gains(
        &self,
        player: &Player,
        night_active: bool,
        night_voice_cap_pct: u8,
    ) {
        for (rail, gain) in self.rail_gains(night_active, night_voice_cap_pct) {
            player.set_rail_gain(rail, gain);
        }
    }

    /// The percentage to save, once `quiet` passed since the last change (or at once with
    /// `quiet` = 0, at shutdown).
    pub fn take_unsaved(&mut self, now: Instant, quiet: Duration) -> Option<u8> {
        if self.shadow_mute_saved.is_some() {
            return None;
        }
        let t = self.dirty_since?;
        if now.duration_since(t) < quiet {
            return None;
        }
        self.dirty_since = None;
        self.log("saved");
        Some(self.percent)
    }

    /// Alarm volume percentage to persist once `quiet` passed since the last change.
    pub fn take_unsaved_alarm(&mut self, now: Instant, quiet: Duration) -> Option<u8> {
        if self.shadow_mute_saved.is_some() {
            return None;
        }
        let t = self.alarm_dirty_since?;
        if now.duration_since(t) < quiet {
            return None;
        }
        self.alarm_dirty_since = None;
        Some(self.alarm_percent)
    }

    #[cfg(test)]
    fn memory(&self) -> Option<i64> {
        match self.out {
            Output::Memory(v) => Some(v),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const C: Curve = Curve {
        min_amp: 47,
        max_amp: 85,
        step: 5,
    };

    #[test]
    fn two_db_per_step_up_to_the_ceiling() {
        assert_eq!(C.amp(5), 47);
        assert_eq!(C.amp(40), 61);
        assert_eq!(C.amp(100), 85);
        for p in (5..100).step_by(5) {
            assert_eq!(C.amp(p + 5) - C.amp(p), 2, "{p}");
        }
        // Never above the ceiling; 0 maps to muted (0 amp).
        assert_eq!(C.amp(0), 0);
        assert_eq!(C.amp(255), 85);
    }

    #[test]
    fn percent_is_the_inverse_on_the_steps() {
        for p in (5..=100).step_by(5) {
            assert_eq!(C.percent(C.amp(p)), p);
        }
        assert_eq!(C.percent(0), 0);
        assert_eq!(C.percent(61), 40);
        assert_eq!(C.percent(85), 100);
        assert_eq!(C.percent(120), 100);
    }

    #[test]
    fn steps_snap_and_clamp() {
        assert_eq!(C.step_from(40, 1), 45);
        assert_eq!(C.step_from(40, -1), 35);
        assert_eq!(C.step_from(42, 1), 45);
        assert_eq!(C.step_from(42, -1), 40);
        assert_eq!(C.step_from(100, 1), 100);
        assert_eq!(C.step_from(10, -1), 5);
        assert_eq!(C.step_from(5, -1), 0);
        assert_eq!(C.step_from(0, -1), 0);
        assert_eq!(C.step_from(0, 1), 5);
        assert_eq!(C.snap(0), 0);
        assert_eq!(C.snap(2), 0);
        assert_eq!(C.snap(3), 5);
        assert_eq!(C.snap(42), 40);
        assert_eq!(C.snap(43), 45);
        assert_eq!(C.snap(200), 100);
    }

    #[test]
    fn a_coarser_curve_stays_monotonic() {
        let c = Curve {
            min_amp: 47,
            max_amp: 61,
            step: 5,
        };
        let mut last = 0;
        for p in (5..=100).step_by(5) {
            assert!(c.amp(p) >= last);
            last = c.amp(p);
        }
        assert_eq!(last, 61);
    }

    #[test]
    fn found_level_and_ceiling() {
        // No saved level: the control's value is kept (as a percentage).
        let v = Volume::with_output(C, Output::Memory(61), None);
        assert_eq!(v.percent(), 40);
        assert_eq!(v.memory(), Some(61));
        // Above the ceiling (a control with a wider range): lowered to 100 % = 85.
        let v = Volume::with_output(C, Output::Memory(100), None);
        assert_eq!(v.percent(), 100);
        assert_eq!(v.memory(), Some(85));
    }

    #[test]
    fn save_and_restore() {
        let t0 = Instant::now();
        let mut v = Volume::with_output(C, Output::Memory(85), Some(30));
        assert_eq!((v.percent(), v.memory()), (30, Some(57)));
        assert!(v.apply(
            VolumeRequest::Step {
                dir: 1,
                repeat: false
            },
            t0
        ));
        assert!(v.apply(
            VolumeRequest::Step {
                dir: 1,
                repeat: true
            },
            t0
        ));
        assert_eq!((v.percent(), v.memory()), (40, Some(61)));
        let quiet = Duration::from_secs(1);
        assert_eq!(v.take_unsaved(t0 + Duration::from_millis(500), quiet), None);
        assert_eq!(v.take_unsaved(t0 + quiet, quiet), Some(40));
        assert_eq!(v.take_unsaved(t0 + quiet * 2, quiet), None);
        // At the top nothing changes and nothing is to be saved.
        let mut v = Volume::with_output(C, Output::Memory(85), Some(100));
        assert!(!v.apply(
            VolumeRequest::Step {
                dir: 1,
                repeat: false
            },
            t0
        ));
        assert_eq!(v.take_unsaved(t0, Duration::ZERO), None);
        assert!(v.apply(VolumeRequest::Set(42), t0));
        assert_eq!((v.percent(), v.memory()), (40, Some(61)));
    }

    #[test]
    fn exact_is_not_snapped() {
        let mut v = Volume::with_output(C, Output::Memory(0), Some(40));
        assert!(v.apply(VolumeRequest::Exact(58), Instant::now()));
        assert_eq!(v.percent(), 58);
        assert!(v.apply(VolumeRequest::Exact(0), Instant::now()));
        assert_eq!((v.percent(), v.memory()), (0, Some(0)));
        v.apply(VolumeRequest::Exact(58), Instant::now());
        v.apply(
            VolumeRequest::Step {
                dir: 1,
                repeat: false,
            },
            Instant::now(),
        );
        assert_eq!(v.percent(), 60);
    }

    #[test]
    fn step_down_and_slider_zero_reach_mute_and_recover() {
        let t0 = Instant::now();
        let mut v = Volume::with_output(C, Output::Memory(85), Some(10));
        assert_eq!((v.percent(), v.memory()), (10, Some(49)));

        // 10% -> 5% -> 0% (muted).
        assert!(v.apply(VolumeRequest::Step { dir: -1, repeat: false }, t0));
        assert_eq!((v.percent(), v.memory()), (5, Some(47)));
        assert!(v.apply(VolumeRequest::Step { dir: -1, repeat: false }, t0));
        assert_eq!((v.percent(), v.memory()), (0, Some(0)));
        assert!(!v.apply(VolumeRequest::Step { dir: -1, repeat: false }, t0));

        // 0% -> 5% on Volume Up.
        assert!(v.apply(VolumeRequest::Step { dir: 1, repeat: false }, t0));
        assert_eq!((v.percent(), v.memory()), (5, Some(47)));

        // Dragging slider to 0 -> 0%, dragging back to 30 -> 30%.
        assert!(v.apply(VolumeRequest::Set(0), t0));
        assert_eq!((v.percent(), v.memory()), (0, Some(0)));
        assert!(v.apply(VolumeRequest::Set(30), t0));
        assert_eq!((v.percent(), v.memory()), (30, Some(57)));
    }

    #[test]
    fn shadow_mute_pins_hardware_to_zero_and_restores_after_slider_drags() {
        let t0 = Instant::now();
        let mut v = Volume::with_output(C, Output::Memory(85), Some(40));
        assert_eq!((v.percent(), v.memory()), (40, Some(61)));

        v.set_shadow_mute(true);
        assert!(v.is_shadow_muted());
        assert_eq!(v.memory(), Some(0), "hardware amp pinned to 0 during QA");
        assert_eq!(v.percent(), 40);

        // Simulate dragging the Control Tray volume slider to 95% during QA.
        assert!(v.apply(VolumeRequest::Set(95), t0));
        assert_eq!(v.percent(), 95, "UI shadow percentage updates normally");
        assert_eq!(v.memory(), Some(0), "hardware amp stays pinned at 0");
        assert_eq!(
            v.take_unsaved(t0 + Duration::from_secs(10), Duration::ZERO),
            None,
            "shadow QA volume must never overwrite saved settings.toml"
        );

        // Release shadow mute: restores pre-QA 40% (amp 61) cleanly.
        v.set_shadow_mute(false);
        assert!(!v.is_shadow_muted());
        assert_eq!((v.percent(), v.memory()), (40, Some(61)));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn shadow_mute_preserves_software_gain_when_silent_tap_active() {
        let player = Player::headless(48_000);
        player.set_silent_tap(true, 48_000);
        let mut v = Volume::with_output(
            C,
            Output::Gain {
                player: player.clone(),
                base: 1.0,
            },
            Some(65),
        );
        let pre_gain = player.volume();
        assert!(pre_gain > 0.0);
        v.set_shadow_mute(true);
        assert_eq!(
            player.volume(),
            pre_gain,
            "silent tap already zeros hardware output; MixBus gain must stay non-zero for AudioTap"
        );
        v.set_shadow_mute(false);
        assert_eq!(player.volume(), pre_gain);
    }

    #[test]
    fn alarm_rail_floor_step_override_and_night_voice_cap() {
        let t0 = Instant::now();
        let mut v = Volume::with_output(C, Output::Memory(85), Some(30));
        assert!(v.apply(VolumeRequest::Set(0), t0));
        assert_eq!((v.percent(), v.memory()), (0, Some(0)));
        assert_eq!(v.alarm_percent(), ALARM_VOLUME_DEFAULT_PERCENT);

        // Ringing while Media is muted (0%) raises hardware amp to alarm_percent (65%) and keeps
        // Media/Earcon/Voice rail gains at 0.0 so muted media never leaks out.
        v.begin_alarm_override();
        assert!(v.alarm_override_active());
        assert_eq!(v.memory(), Some(C.amp(ALARM_VOLUME_DEFAULT_PERCENT)));
        let rails = v.rail_gains(false, 35);
        assert_eq!(rails[AudioRail::Alarm.index()].1, 1.0);
        assert_eq!(rails[AudioRail::Media.index()].1, 0.0);
        assert_eq!(rails[AudioRail::Voice.index()].1, 0.0);
        assert_eq!(rails[AudioRail::Earcon.index()].1, 0.0);

        // Hardware volume keys while ringing adjust alarm_percent and stay floored at 30%.
        assert!(v.apply_alarm(VolumeRequest::Step { dir: -1, repeat: false }, t0));
        assert_eq!(v.alarm_percent(), 60);
        assert_eq!(v.memory(), Some(C.amp(60)));
        assert!(v.apply_alarm(VolumeRequest::Set(5), t0));
        assert_eq!(v.alarm_percent(), ALARM_VOLUME_MIN_PERCENT);
        assert!(!v.apply_alarm(VolumeRequest::Step { dir: -1, repeat: false }, t0));
        assert_eq!(v.take_unsaved_alarm(t0 + Duration::from_secs(2), Duration::from_secs(1)), Some(30));

        // Ending override restores muted media amp (0).
        v.end_alarm_override();
        assert!(!v.alarm_override_active());
        assert_eq!(v.memory(), Some(0));

        // Night mode voice cap attenuates Voice rail while keeping Media rail at 1.0.
        assert!(v.apply(VolumeRequest::Set(70), t0));
        let night = v.rail_gains(true, 35);
        assert!((night[AudioRail::Media.index()].1 - 1.0).abs() < 1e-6);
        assert!(night[AudioRail::Voice.index()].1 < 0.25);
        let day = v.rail_gains(false, 35);
        assert!((day[AudioRail::Voice.index()].1 - 1.0).abs() < 1e-6);
    }

    #[test]
    fn shadow_mute_stays_supreme_over_alarm_override_negative_control() {
        let t0 = Instant::now();
        let mut v = Volume::with_output(C, Output::Memory(85), Some(40));
        v.set_shadow_mute(true);
        assert_eq!(v.memory(), Some(0));

        // Negative control: alarm override + live alarm step during QA shadow-mute MUST keep amp
        // pinned to 0 and MUST NOT persist unsaved alarm percentages.
        v.begin_alarm_override();
        assert!(v.apply_alarm(VolumeRequest::Set(95), t0));
        assert_eq!(v.memory(), Some(0), "hardware amp must never unmute under QA shadow mute");
        assert_eq!(v.take_unsaved_alarm(t0 + Duration::from_secs(5), Duration::ZERO), None);
        v.end_alarm_override();
        assert_eq!(v.memory(), Some(0));

        // Without silent_tap, Output::Gain must ALSO stay 0.0 during shadow-mute alarm override.
        let player = Player::headless(48_000);
        let mut vg = Volume::with_output(
            C,
            Output::Gain {
                player: player.clone(),
                base: 1.0,
            },
            Some(40),
        );
        vg.set_shadow_mute(true);
        assert_eq!(player.volume(), 0.0);
        vg.begin_alarm_override();
        assert_eq!(player.volume(), 0.0);
    }

    #[test]
    fn user_mute_silences_hardware_output_while_preserving_percent_and_allowing_alarm_override() {
        let mut v = Volume::with_output(C, Output::Memory(85), Some(60));
        assert_eq!(v.memory(), Some(C.amp(60)));
        assert!(!v.is_muted());

        // Muting pins hardware output to 0 while preserving 60%.
        v.set_muted(true);
        assert!(v.is_muted());
        assert_eq!(v.percent(), 60);
        assert_eq!(v.memory(), Some(0));

        // Alarm override still lifts hardware amp to alarm_percent, then returns to 0 on end.
        v.begin_alarm_override();
        assert_eq!(v.memory(), Some(C.amp(ALARM_VOLUME_DEFAULT_PERCENT)));
        v.end_alarm_override();
        assert_eq!(v.memory(), Some(0));

        // Unmuting restores the preserved 60% hardware amp level.
        v.set_muted(false);
        assert!(!v.is_muted());
        assert_eq!(v.memory(), Some(C.amp(60)));
    }
}
