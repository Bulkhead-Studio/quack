// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Declarative board-profile orientation configuration, pure-Rust accelerometer orientation
//! classifier (hysteresis + dwell + flat/shake rejection), lock-free shared orientation state
//! for touch/renderer threads, and non-blocking front-camera orientation handoff.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use quack_agent::state::OrientationMode;
use serde::{Deserialize, Serialize};

/// Default runtime state file read by `packaging/quack-camera-publisher`.
pub const CAMERA_ORIENTATION_FILE: &str = "/run/quack-camera/handoff/orientation";

/// Last settled stance, read by the next boot splash and used when the sensor is inconclusive.
pub const SETTLED_ORIENTATION_FILE: &str = "/var/lib/quack/settled-orientation";

/// Declarative per-board display and accelerometer orientation profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BoardOrientationProfile {
    /// Physical panel native width in pixels (e.g. `800` on ThinkSmart View).
    pub native_width: u32,
    /// Physical panel native height in pixels (e.g. `1280` on ThinkSmart View).
    pub native_height: u32,
    /// Default rotation in degrees clockwise (`270` for landscape on a portrait panel, `0` otherwise).
    pub default_rotation: u16,
    /// Physically stable rotations allowed for automatic orientation switching.
    /// Reference Board #1 (ThinkSmart View) allows `[270, 0]` (landscape foot + speaker portrait base).
    /// Handheld/swivel boards may allow `[0, 90, 180, 270]`.
    pub allowed_rotations: Vec<u16>,
    /// Capacitive bezel edge hot-zone in logical pixels.
    pub bezel_edge_hotzone_px: f32,
    /// 3×3 row-major matrix mapping raw IIO `(x, y, z)` readings into panel-aligned coordinates.
    pub accel_mount_matrix: [[f32; 3]; 3],
    /// Idle accelerometer poll period in milliseconds (`500 ms` matches wake-on-motion).
    pub idle_poll_ms: u64,
    /// Fast burst poll period in milliseconds when motion or a tilt candidate is active.
    pub burst_poll_ms: u64,
    /// How long burst polling stays active after motion settles.
    pub burst_duration_ms: u64,
    /// Dominant axis threshold (m/s²) required to enter a stance (~42° past diagonal).
    pub enter_threshold_ms2: f32,
    /// Orthogonal axis upper bound (m/s²) preventing chatter near 45°.
    pub exit_threshold_ms2: f32,
    /// Sustained hold duration (ms) before committing a rotation change.
    pub dwell_ms: u64,
    /// Reject orientation flips when laid flat or face-down (`|gz| > flat_z_reject_ms2`).
    pub flat_z_reject_ms2: f32,
    /// Reject free-fall or sharp impacts when `||g||` falls outside `[min, max]`.
    pub min_gravity_ms2: f32,
    pub max_gravity_ms2: f32,
    /// Front camera portrait stream policy: `"auto"` (default, upright transpose) or `"lock_landscape"`.
    pub camera_portrait_policy: String,
}

impl Default for BoardOrientationProfile {
    fn default() -> Self {
        Self::thinksmart_view()
    }
}

impl BoardOrientationProfile {
    /// Reference Board #1: Lenovo ThinkSmart View (`CD-18781Y`, `800×1280` native portrait panel,
    /// Bosch `bma253` at `iio:device1` reading `g ≈ (+9.16, -0.13, +3.18)` in landscape `270°`).
    pub fn thinksmart_view() -> Self {
        Self {
            native_width: 800,
            native_height: 1280,
            default_rotation: 270,
            allowed_rotations: vec![270, 0],
            bezel_edge_hotzone_px: 64.0,
            accel_mount_matrix: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            idle_poll_ms: 250,
            burst_poll_ms: 50,
            burst_duration_ms: 1_500,
            enter_threshold_ms2: 6.5,
            exit_threshold_ms2: 3.5,
            dwell_ms: 260,
            flat_z_reject_ms2: 7.5,
            min_gravity_ms2: 7.5,
            max_gravity_ms2: 12.0,
            camera_portrait_policy: "auto".to_string(),
        }
    }

    /// Build a profile aligned to the detected physical panel size and initial rotation.
    pub fn for_panel(panel_w: u32, panel_h: u32, default_rotation: u16) -> Self {
        let mut p = Self::thinksmart_view();
        p.native_width = panel_w.max(1);
        p.native_height = panel_h.max(1);
        p.default_rotation = normalize_rotation(default_rotation);
        if panel_w >= panel_h {
            // Native landscape panel (e.g. desktop simulator or landscape DSI display).
            p.allowed_rotations = vec![0, 90];
        } else if !p.allowed_rotations.contains(&p.default_rotation) {
            p.allowed_rotations.insert(0, p.default_rotation);
        }
        p
    }

    /// Whether the physical panel is natively portrait (`native_height > native_width`).
    pub fn is_native_portrait_panel(&self) -> bool {
        self.native_height > self.native_width
    }

    /// The canonical landscape rotation for this board (e.g. `270°` on ThinkSmart View, `0°` on a
    /// native landscape display).
    pub fn landscape_rotation(&self) -> u16 {
        self.allowed_rotations
            .iter()
            .copied()
            .find(|&deg| self.is_landscape_rotation(deg))
            .unwrap_or(if self.is_native_portrait_panel() { 270 } else { 0 })
    }

    /// The canonical portrait rotation for this board (e.g. `0°` on ThinkSmart View, `90°` on a
    /// native landscape display).
    pub fn portrait_rotation(&self) -> u16 {
        self.allowed_rotations
            .iter()
            .copied()
            .find(|&deg| !self.is_landscape_rotation(deg))
            .unwrap_or(if self.is_native_portrait_panel() { 0 } else { 90 })
    }

    /// Whether rendering at `rotation_deg` yields a landscape logical viewport (`width >= height`).
    pub fn is_landscape_rotation(&self, rotation_deg: u16) -> bool {
        let (w, h) = logical_size_for(self.native_width, self.native_height, rotation_deg);
        w >= h
    }

    /// Resolve an explicit `OrientationMode` (`Auto` uses `sensor_rotation`).
    pub fn resolve_rotation(&self, mode: OrientationMode, sensor_rotation: u16) -> u16 {
        match mode {
            OrientationMode::Landscape => self.landscape_rotation(),
            OrientationMode::Portrait => self.portrait_rotation(),
            OrientationMode::Auto => {
                let norm = normalize_rotation(sensor_rotation);
                if self.allowed_rotations.contains(&norm) {
                    norm
                } else {
                    self.default_rotation
                }
            }
        }
    }

    /// Transform a raw sensor acceleration vector using `accel_mount_matrix`.
    pub fn apply_mount_matrix(&self, raw: [f32; 3]) -> [f32; 3] {
        let m = &self.accel_mount_matrix;
        [
            m[0][0] * raw[0] + m[0][1] * raw[1] + m[0][2] * raw[2],
            m[1][0] * raw[0] + m[1][1] * raw[1] + m[1][2] * raw[2],
            m[2][0] * raw[0] + m[2][1] * raw[1] + m[2][2] * raw[2],
        ]
    }
}

/// Normalize any degree value to `{0, 90, 180, 270}`.
pub fn normalize_rotation(deg: u16) -> u16 {
    match (deg / 90) % 4 {
        1 => 90,
        2 => 180,
        3 => 270,
        _ => 0,
    }
}

/// Shortest signed clockwise render rotation delta in `[-180, +180)` degrees.
/// Returns `+90` for `270° -> 0°` (ThinkSmart View landscape -> portrait), `-90` for `0° -> 270°`,
/// `0` when unchanged, and `-180` for ambiguous half-turns.
pub fn signed_rotation_delta_deg(from_deg: u16, to_deg: u16) -> i32 {
    (i32::from(to_deg) - i32::from(from_deg) + 540).rem_euclid(360) - 180
}

/// Logical `(width, height)` for a physical panel rotated clockwise by `rotation_deg`.
pub fn logical_size_for(panel_w: u32, panel_h: u32, rotation_deg: u16) -> (u32, u32) {
    if normalize_rotation(rotation_deg) % 180 == 90 {
        (panel_h, panel_w)
    } else {
        (panel_w, panel_h)
    }
}

/// Lock-free orientation shared across the touch thread, software/GPU renderer, and UI loop.
#[derive(Debug, Clone)]
pub struct SharedOrientation {
    rotation_deg: Arc<AtomicU16>,
    panel_w: u32,
    panel_h: u32,
}

impl SharedOrientation {
    pub fn new(panel_w: u32, panel_h: u32, initial_rotation: u16) -> Self {
        Self {
            rotation_deg: Arc::new(AtomicU16::new(normalize_rotation(initial_rotation))),
            panel_w: panel_w.max(1),
            panel_h: panel_h.max(1),
        }
    }

    pub fn rotation_deg(&self) -> u16 {
        self.rotation_deg.load(Ordering::Acquire)
    }

    pub fn set_rotation_deg(&self, deg: u16) -> bool {
        let norm = normalize_rotation(deg);
        self.rotation_deg.swap(norm, Ordering::AcqRel) != norm
    }

    pub fn panel_size(&self) -> (u32, u32) {
        (self.panel_w, self.panel_h)
    }

    pub fn logical_size(&self) -> (u32, u32) {
        logical_size_for(self.panel_w, self.panel_h, self.rotation_deg())
    }

    pub fn is_portrait(&self) -> bool {
        let (w, h) = self.logical_size();
        w < h
    }

    pub fn stance_name(&self) -> &'static str {
        if self.is_portrait() {
            "portrait"
        } else {
            "landscape"
        }
    }
}

/// Pure-Rust accelerometer orientation state machine with hysteresis, flat/shake rejection,
/// and dwell debouncing.
#[derive(Debug, Clone)]
pub struct OrientationClassifier {
    profile: BoardOrientationProfile,
    current: u16,
    pending: Option<(u16, Instant)>,
}

impl OrientationClassifier {
    pub fn new(profile: BoardOrientationProfile, initial_rotation: u16) -> Self {
        Self {
            current: normalize_rotation(initial_rotation),
            profile,
            pending: None,
        }
    }

    pub fn current(&self) -> u16 {
        self.current
    }

    pub fn has_pending_candidate(&self) -> bool {
        self.pending.is_some()
    }

    pub fn profile(&self) -> &BoardOrientationProfile {
        &self.profile
    }

    /// Classify a single sample for the initial display before the first frame.
    pub fn initial_candidate(&self, raw_g: [f32; 3]) -> Option<u16> {
        let g = self.profile.apply_mount_matrix(raw_g);
        let mag = (g[0] * g[0] + g[1] * g[1] + g[2] * g[2]).sqrt();
        if !mag.is_finite()
            || mag < self.profile.min_gravity_ms2
            || mag > self.profile.max_gravity_ms2
            || g[2].abs() > self.profile.flat_z_reject_ms2
        {
            return None;
        }
        self.classify_axis(g)
    }

    /// Feed one raw IIO acceleration reading `(gx, gy, gz)` in m/s² at timestamp `now`.
    /// Returns `Some(new_rotation_deg)` only after the stance has sustained the configured dwell.
    pub fn feed(&mut self, raw_g: [f32; 3], now: Instant) -> Option<u16> {
        let candidate = self.initial_candidate(raw_g);
        let Some(target) = candidate else {
            self.pending = None;
            return None;
        };

        if target == self.current {
            self.pending = None;
            return None;
        }

        let dwell = Duration::from_millis(self.profile.dwell_ms);
        match self.pending {
            Some((cand, since)) if cand == target => {
                if now.saturating_duration_since(since) >= dwell {
                    self.current = target;
                    self.pending = None;
                    Some(target)
                } else {
                    None
                }
            }
            _ => {
                self.pending = Some((target, now));
                None
            }
        }
    }

    fn classify_axis(&self, g: [f32; 3]) -> Option<u16> {
        let enter = self.profile.enter_threshold_ms2;
        let exit = self.profile.exit_threshold_ms2;
        let allow = |deg: u16| self.profile.allowed_rotations.contains(&deg);

        // Portrait panel geometry (e.g. ThinkSmart View 800x1280):
        // - Landscape 270°: live Unit 01 baseline has +X along gravity (+9.16, -0.13, +3.18).
        // - Landscape  90°: -X along gravity (only enabled on 4-way tablets).
        // - Portrait 0°/180°: Y along gravity. When only one portrait angle is allowed (e.g.
        //   ThinkSmart View `[270, 0]`, which can only stand upright on its speaker pedestal),
        //   accept either Y sign so PCB sensor Y polarity never breaks first-flip detection.
        let both_portrait = allow(0) && allow(180);
        let only_portrait = if both_portrait {
            None
        } else if allow(0) {
            Some(0)
        } else if allow(180) {
            Some(180)
        } else {
            None
        };

        if g[0] > enter && g[1].abs() < exit && allow(270) {
            return Some(270);
        }
        if g[0] < -enter && g[1].abs() < exit && allow(90) {
            return Some(90);
        }
        if let Some(portrait_deg) = only_portrait {
            if g[1].abs() > enter && g[0].abs() < exit {
                return Some(portrait_deg);
            }
        } else {
            if g[1] > enter && g[0].abs() < exit && allow(0) {
                return Some(0);
            }
            if g[1] < -enter && g[0].abs() < exit && allow(180) {
                return Some(180);
            }
        }
        None
    }
}

/// Best-effort atomic write of `/run/quack-camera/handoff/orientation` so `quack-camera-publisher`
/// knows whether the chassis is currently standing in `"portrait"` or `"landscape"`.
/// Always call from a background worker thread, never the Slint UI thread.
pub fn write_camera_orientation_file(path: &Path, stance: &str) {
    let value = if stance == "portrait" {
        "portrait\n"
    } else {
        "landscape\n"
    };
    let Some(parent) = path.parent() else {
        return;
    };
    if !parent.exists() {
        return;
    }
    let tmp: PathBuf = parent.join(".orientation.tmp");
    if std::fs::write(&tmp, value).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Persist the settled orientation stance (`"portrait"` or `"landscape"`) atomically so
/// `quack-splash-sync.path` can update `aboot`'s splash partition without giving `home-companion`
/// root privileges. Returns `true` only when the on-disk value changed (idempotent
/// no-op when unchanged to avoid unnecessary eMMC writes).
/// Always call from a background worker thread, never the Slint UI thread.
pub fn write_settled_orientation_file(path: &Path, stance: &str) -> bool {
    use std::io::Write;

    let value = if stance.trim().eq_ignore_ascii_case("portrait") {
        "portrait\n"
    } else {
        "landscape\n"
    };
    if let Ok(existing) = std::fs::read_to_string(path)
        && existing == value
    {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    if !parent.as_os_str().is_empty() && !parent.exists() && std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let tmp: PathBuf = parent.join(".settled-orientation.tmp");
    let Ok(mut file) = std::fs::File::create(&tmp) else {
        return false;
    };
    if file.write_all(value.as_bytes()).is_err() || file.sync_all().is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    drop(file);
    std::fs::rename(&tmp, path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(base: Instant, offset: u64) -> Instant {
        base + Duration::from_millis(offset)
    }

    #[test]
    fn live_unit01_landscape_holds_270_and_flips_to_portrait_after_dwell() {
        let profile = BoardOrientationProfile::thinksmart_view();
        let mut clf = OrientationClassifier::new(profile, 270);
        let t0 = Instant::now();

        // Live measured Unit 01 landscape reading (+9.16, -0.13, +3.18).
        assert_eq!(clf.feed([9.16, -0.13, 3.18], t0), None);
        assert_eq!(clf.current(), 270);

        // Tip onto speaker pedestal (gravity along +Y, still tilted 19° back).
        assert_eq!(clf.feed([0.1, 9.16, 3.18], ms(t0, 100)), None);
        assert!(clf.has_pending_candidate());
        // Not yet past 260 ms dwell.
        assert_eq!(clf.feed([0.1, 9.16, 3.18], ms(t0, 300)), None);
        // Sustained >= 260 ms commits portrait 0°.
        assert_eq!(clf.feed([0.1, 9.16, 3.18], ms(t0, 370)), Some(0));
        assert_eq!(clf.current(), 0);

        // Return to landscape (+X) after 260 ms dwell.
        assert_eq!(clf.feed([9.16, 0.0, 3.18], ms(t0, 1000)), None);
        assert_eq!(clf.feed([9.16, 0.0, 3.18], ms(t0, 1270)), Some(270));
        assert_eq!(clf.current(), 270);
    }

    #[test]
    fn thinksmart_accepts_negative_y_portrait_and_rejects_upside_down_landscape() {
        let profile = BoardOrientationProfile::thinksmart_view();
        let mut clf = OrientationClassifier::new(profile, 270);
        let t0 = Instant::now();

        // Negative-Y PCB polarity still cleanly enters Portrait 0° on ThinkSmart View.
        assert_eq!(clf.feed([-0.1, -9.16, 3.18], t0), None);
        assert_eq!(clf.feed([-0.1, -9.16, 3.18], ms(t0, 500)), Some(0));

        // Upside-down landscape (90°, -X) is NOT in allowed_rotations=[270, 0].
        assert_eq!(clf.feed([-9.2, 0.0, 3.1], ms(t0, 600)), None);
        assert_eq!(clf.feed([-9.2, 0.0, 3.1], ms(t0, 1200)), None);
        assert_eq!(clf.current(), 0);
    }

    #[test]
    fn rejects_flat_table_shakes_and_hysteresis_deadband() {
        let profile = BoardOrientationProfile::thinksmart_view();
        let mut clf = OrientationClassifier::new(profile, 270);
        let t0 = Instant::now();

        // Flat on table (|gz| > 7.5) never flips.
        assert_eq!(clf.feed([0.0, 4.0, 9.0], t0), None);
        assert_eq!(clf.feed([0.0, 4.0, 9.0], ms(t0, 1000)), None);

        // High-G shake (||g|| > 12.0) cancels pending dwell.
        assert_eq!(clf.feed([0.0, 9.2, 3.1], ms(t0, 1100)), None);
        assert!(clf.has_pending_candidate());
        assert_eq!(clf.feed([0.0, 16.0, 3.1], ms(t0, 1300)), None);
        assert!(!clf.has_pending_candidate());

        // 45° diagonal deadband (both axes ~6.8 > exit_threshold 3.5) never chatters.
        assert_eq!(clf.feed([6.8, 6.8, 1.0], ms(t0, 1400)), None);
        assert_eq!(clf.feed([6.8, 6.8, 1.0], ms(t0, 2200)), None);
        assert_eq!(clf.current(), 270);
    }

    #[test]
    fn four_way_tablet_resolves_all_four_signed_orientations() {
        let mut profile = BoardOrientationProfile::thinksmart_view();
        profile.allowed_rotations = vec![0, 90, 180, 270];
        let mut clf = OrientationClassifier::new(profile, 270);
        let t0 = Instant::now();

        assert_eq!(clf.feed([0.0, 9.5, 1.5], t0), None);
        assert_eq!(clf.feed([0.0, 9.5, 1.5], ms(t0, 500)), Some(0));

        assert_eq!(clf.feed([0.0, -9.5, 1.5], ms(t0, 600)), None);
        assert_eq!(clf.feed([0.0, -9.5, 1.5], ms(t0, 1100)), Some(180));

        assert_eq!(clf.feed([-9.5, 0.0, 1.5], ms(t0, 1200)), None);
        assert_eq!(clf.feed([-9.5, 0.0, 1.5], ms(t0, 1700)), Some(90));
    }

    #[test]
    fn shared_orientation_swaps_logical_dimensions_atomically() {
        let shared = SharedOrientation::new(800, 1280, 270);
        assert_eq!(shared.logical_size(), (1280, 800));
        assert!(!shared.is_portrait());
        assert_eq!(shared.stance_name(), "landscape");

        assert!(shared.set_rotation_deg(0));
        assert!(!shared.set_rotation_deg(0));
        assert_eq!(shared.logical_size(), (800, 1280));
        assert!(shared.is_portrait());
        assert_eq!(shared.stance_name(), "portrait");
    }

    #[test]
    fn write_camera_orientation_file_is_atomic() {
        assert_eq!(
            CAMERA_ORIENTATION_FILE,
            "/run/quack-camera/handoff/orientation"
        );
        let dir = std::env::temp_dir().join(format!("quack-orient-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let missing = dir.join("missing").join("orientation");
        write_camera_orientation_file(&missing, "portrait");
        assert!(!missing.exists());

        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("orientation");
        write_camera_orientation_file(&p, "portrait");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "portrait\n");
        write_camera_orientation_file(&p, "landscape");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "landscape\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_settled_orientation_file_is_idempotent_and_atomic() {
        let dir = std::env::temp_dir().join(format!("quack-settled-orient-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("settled-orientation");

        assert!(write_settled_orientation_file(&p, "landscape"));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "landscape\n");
        assert!(!dir.join(".settled-orientation.tmp").exists());

        #[cfg(unix)]
        let ino_before = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&p).unwrap().ino()
        };

        // Writing the same stance is a strict no-op (returns false, zero eMMC wear).
        assert!(!write_settled_orientation_file(&p, "landscape"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&p).unwrap().ino(), ino_before);
        }

        // Flipping to portrait atomically replaces the file and returns true.
        assert!(write_settled_orientation_file(&p, "portrait"));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "portrait\n");
        assert!(!write_settled_orientation_file(&p, "portrait"));

        // Flipping back to landscape updates again.
        assert!(write_settled_orientation_file(&p, "landscape"));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "landscape\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn signed_rotation_delta_matches_gravity_direction() {
        assert_eq!(signed_rotation_delta_deg(270, 0), 90);
        assert_eq!(signed_rotation_delta_deg(0, 270), -90);
        assert_eq!(signed_rotation_delta_deg(0, 90), 90);
        assert_eq!(signed_rotation_delta_deg(90, 0), -90);
        assert_eq!(signed_rotation_delta_deg(90, 180), 90);
        assert_eq!(signed_rotation_delta_deg(180, 90), -90);
        assert_eq!(signed_rotation_delta_deg(0, 180), -180);
        assert_eq!(signed_rotation_delta_deg(180, 0), -180);
        assert_eq!(signed_rotation_delta_deg(270, 90), -180);
        assert_eq!(signed_rotation_delta_deg(270, 270), 0);
    }
}
