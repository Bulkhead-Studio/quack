// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::env;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use flate2::read::GzDecoder;

const DEFAULT_BOOT_DIR: &str = "/usr/share/quack/boot";
const DEFAULT_IIO_DIR: &str = "/sys/bus/iio/devices";
const DEFAULT_FB_DEV: &str = "/dev/fb0";
const DEFAULT_FB_SYSFS_DIR: &str = "/sys/class/graphics/fb0";
const DEFAULT_ORIENT_STATE: &str = "/var/lib/quack/settled-orientation";
const DEFAULT_FBCON_BLINK: &str = "/sys/class/graphics/fbcon/cursor_blink";

const DEFAULT_FB_POLL_MS: u64 = 5_000;
const DEFAULT_IIO_POLL_MS: u64 = 500;
const POLL_INTERVAL_MS: u64 = 10;
const ACCEL_DOMINANT_THRESHOLD: u64 = 150;
const ACCEL_DOMINANT_MS2: f64 = 2.9;
const FLAT_Z_REJECT_MS2: f64 = 7.5;
const COPY_BUF_SIZE: usize = 64 * 1024;
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Orientation {
    Landscape,
    Portrait,
}

impl Orientation {
    fn as_str(self) -> &'static str {
        match self {
            Orientation::Landscape => "landscape",
            Orientation::Portrait => "portrait",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IioSample {
    Orientation(Orientation),
    Flat,
    Pending,
}

#[derive(Debug, Clone)]
struct Config {
    boot_dir: PathBuf,
    iio_dir: PathBuf,
    fb_dev: PathBuf,
    fb_sysfs_dir: PathBuf,
    orient_state: PathBuf,
    fbcon_blink: PathBuf,
    fb_poll_ms: u64,
    iio_poll_ms: u64,
}

impl Config {
    fn from_env() -> Self {
        // SAFETY: geteuid() has no preconditions and always succeeds.
        let is_root = unsafe { libc::geteuid() } == 0;
        Self::resolve_paths(!is_root, |key| env::var_os(key))
    }

    fn resolve_paths<F>(allow_env_overrides: bool, get_env: F) -> Self
    where
        F: Fn(&str) -> Option<OsString>,
    {
        let pick_path = |key: &str, default: &str| -> PathBuf {
            if allow_env_overrides {
                if let Some(val) = get_env(key) {
                    if !val.is_empty() {
                        return PathBuf::from(val);
                    }
                }
            }
            PathBuf::from(default)
        };

        let pick_u64 = |key: &str, default: u64| -> u64 {
            if allow_env_overrides {
                get_env(key)
                    .and_then(|v| v.to_str().and_then(|s| s.trim().parse::<u64>().ok()))
                    .unwrap_or(default)
            } else {
                default
            }
        };

        Self {
            boot_dir: pick_path("QUACK_BOOT_DIR", DEFAULT_BOOT_DIR),
            iio_dir: pick_path("QUACK_IIO_DIR", DEFAULT_IIO_DIR),
            fb_dev: pick_path("QUACK_FB_DEV", DEFAULT_FB_DEV),
            fb_sysfs_dir: pick_path("QUACK_FB_SYSFS_DIR", DEFAULT_FB_SYSFS_DIR),
            orient_state: pick_path("QUACK_ORIENT_STATE", DEFAULT_ORIENT_STATE),
            fbcon_blink: pick_path("QUACK_FBCON_BLINK", DEFAULT_FBCON_BLINK),
            fb_poll_ms: pick_u64("QUACK_FB_POLL_MS", DEFAULT_FB_POLL_MS),
            iio_poll_ms: pick_u64("QUACK_IIO_POLL_MS", DEFAULT_IIO_POLL_MS),
        }
    }
}

fn is_fb_writable(fb_dev: &Path) -> bool {
    // Open without create/truncate so missing nodes are never created and existing data is untouched.
    OpenOptions::new().write(true).open(fb_dev).is_ok()
}

/// If sysfs reports `bits_per_pixel` for `/dev/fb0`, require 32 bpp (msm DRM BGRX32).
/// Never overwrite a 24-bpp `simple-framebuffer` inherited from `aboot`'s cont-splash.
fn is_fb_bpp_compatible(fb_sysfs_dir: &Path) -> bool {
    let bpp_path = fb_sysfs_dir.join("bits_per_pixel");
    match fs::read_to_string(&bpp_path) {
        Ok(raw) => raw.trim() == "32",
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            true
        }
        Err(_) => false,
    }
}

fn is_fb_ready(fb_dev: &Path, fb_sysfs_dir: &Path) -> bool {
    is_fb_writable(fb_dev) && is_fb_bpp_compatible(fb_sysfs_dir)
}

fn wait_for_writable_fb(fb_dev: &Path, fb_sysfs_dir: &Path, poll_ms: u64) -> bool {
    if is_fb_ready(fb_dev, fb_sysfs_dir) {
        return true;
    }
    let max_sleeps = poll_ms / POLL_INTERVAL_MS;
    for _ in 0..max_sleeps {
        thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
        if is_fb_ready(fb_dev, fb_sysfs_dir) {
            return true;
        }
    }
    false
}

fn silence_fbcon_cursor(fbcon_blink: &Path) {
    if let Ok(mut f) = OpenOptions::new().write(true).truncate(true).open(fbcon_blink) {
        let _ = f.write_all(b"0");
    }
}

fn read_accel_axis(path: &Path) -> io::Result<Option<i64>> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::Interrupted
            ) =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let trimmed = raw.trim();
    let val = trimmed.parse::<i64>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("malformed accelerometer value in {}: {:?}", path.display(), trimmed),
        )
    })?;
    Ok(Some(val))
}

fn read_accel_scale(path: &Path) -> io::Result<Option<f64>> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::Interrupted
            ) =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let trimmed = raw.trim();
    let val = trimmed.parse::<f64>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("malformed accelerometer scale in {}: {:?}", path.display(), trimmed),
        )
    })?;
    if !val.is_finite() || val <= 0.0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid accelerometer scale in {}: {:?}", path.display(), trimmed),
        ));
    }
    Ok(Some(val))
}

fn sample_iio_orientation(iio_dir: &Path) -> io::Result<IioSample> {
    if !iio_dir.is_dir() {
        return Ok(IioSample::Pending);
    }
    let mut devs: Vec<(OsString, PathBuf)> = Vec::new();
    for entry in fs::read_dir(iio_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("iio:device") {
            devs.push((name, entry.path()));
        }
    }
    devs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut saw_flat = false;
    for (_name, dev_path) in devs {
        let x_path = dev_path.join("in_accel_x_raw");
        let y_path = dev_path.join("in_accel_y_raw");
        let Some(ax) = read_accel_axis(&x_path)? else {
            continue;
        };
        let Some(ay) = read_accel_axis(&y_path)? else {
            continue;
        };
        let az = read_accel_axis(&dev_path.join("in_accel_z_raw"))?;
        let scale = read_accel_scale(&dev_path.join("in_accel_scale"))?;

        if let Some(scale) = scale {
            let gx = (ax as f64 * scale).abs();
            let gy = (ay as f64 * scale).abs();
            let gz = az.map(|z| (z as f64 * scale).abs()).unwrap_or(0.0);
            // Match OrientationClassifier::flat_z_reject_ms2 when flat on a table.
            if gz > FLAT_Z_REJECT_MS2 {
                saw_flat = true;
                continue;
            }
            if gy > gx && gy > ACCEL_DOMINANT_MS2 {
                return Ok(IioSample::Orientation(Orientation::Portrait));
            } else if gx >= gy && gx > ACCEL_DOMINANT_MS2 {
                return Ok(IioSample::Orientation(Orientation::Landscape));
            }
            // Wait if all three axes are still zero right after early I2C driver probe.
            if ax == 0 && ay == 0 && az.unwrap_or(0) == 0 {
                continue;
            }
            saw_flat = true;
        } else {
            let abs_x = ax.unsigned_abs();
            let abs_y = ay.unsigned_abs();
            // Match packaging/quack-boot-splash: dominant gravity axis > 150 raw counts.
            if abs_y > abs_x && abs_y > ACCEL_DOMINANT_THRESHOLD {
                return Ok(IioSample::Orientation(Orientation::Portrait));
            } else if abs_x >= abs_y && abs_x > ACCEL_DOMINANT_THRESHOLD {
                return Ok(IioSample::Orientation(Orientation::Landscape));
            }
            if ax != 0 || ay != 0 {
                saw_flat = true;
            }
        }
    }

    if saw_flat {
        Ok(IioSample::Flat)
    } else {
        Ok(IioSample::Pending)
    }
}

fn read_saved_orientation(orient_state: &Path) -> Option<Orientation> {
    let saved = fs::read_to_string(orient_state).ok()?;
    match saved.trim() {
        "portrait" => Some(Orientation::Portrait),
        "landscape" => Some(Orientation::Landscape),
        _ => None,
    }
}

fn detect_orientation_with_wait(
    iio_dir: &Path,
    orient_state: &Path,
    iio_poll_ms: u64,
) -> io::Result<Orientation> {
    let max_sleeps = iio_poll_ms / POLL_INTERVAL_MS;
    for attempt in 0..=max_sleeps {
        match sample_iio_orientation(iio_dir)? {
            IioSample::Orientation(o) => return Ok(o),
            IioSample::Flat => break,
            IioSample::Pending if attempt < max_sleeps => {
                thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
            }
            IioSample::Pending => break,
        }
    }

    if let Some(saved) = read_saved_orientation(orient_state) {
        return Ok(saved);
    }

    Ok(Orientation::Landscape)
}

#[cfg(test)]
fn detect_orientation(iio_dir: &Path, orient_state: &Path) -> io::Result<Orientation> {
    detect_orientation_with_wait(iio_dir, orient_state, 0)
}

fn stream_splash_to_fb(img_path: &Path, fb_dev: &Path) -> io::Result<()> {
    let img_file = match File::open(img_path) {
        Ok(f) => f,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(());
        }
        Err(err) => return Err(err),
    };

    let mut decoder = GzDecoder::new(BufReader::new(img_file));
    let mut buf = vec![0u8; COPY_BUF_SIZE];
    let mut fb_file: Option<File> = None;
    let mut total_written: usize = 0;

    loop {
        let n = decoder.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if total_written.saturating_add(n) > MAX_FRAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "decompressed splash frame exceeds {} byte cap",
                    MAX_FRAME_BYTES
                ),
            ));
        }

        let file = match fb_file.as_mut() {
            Some(f) => f,
            None => {
                let opened = OpenOptions::new().write(true).open(fb_dev)?;
                fb_file = Some(opened);
                fb_file.as_mut().expect("just initialized")
            }
        };
        file.write_all(&buf[..n])?;
        total_written += n;
    }

    if let Some(mut file) = fb_file {
        file.flush()?;
        if file.metadata().map(|m| m.is_file()).unwrap_or(false) {
            file.set_len(total_written as u64)?;
        }
    }

    Ok(())
}

fn run(cfg: &Config) -> io::Result<()> {
    if !wait_for_writable_fb(&cfg.fb_dev, &cfg.fb_sysfs_dir, cfg.fb_poll_ms) {
        return Ok(());
    }

    silence_fbcon_cursor(&cfg.fbcon_blink);

    let orient = detect_orientation_with_wait(&cfg.iio_dir, &cfg.orient_state, cfg.iio_poll_ms)?;
    let img_path = cfg
        .boot_dir
        .join(format!("fb0-{}.bgrx.gz", orient.as_str()));
    stream_splash_to_fb(&img_path, &cfg.fb_dev)
}

fn main() -> ExitCode {
    for arg in env::args().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("Usage: quack-boot-splash");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("quack-boot-splash: unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
    }

    let cfg = Config::from_env();
    if let Err(err) = run(&cfg) {
        eprintln!("quack-boot-splash: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    use flate2::Compression;
    use flate2::write::GzEncoder;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = env::temp_dir().join(format!(
                "quack-boot-splash-test-{}-{}-{}",
                label,
                std::process::id(),
                unique
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_gzip(path: &Path, payload: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let file = File::create(path).unwrap();
        let mut enc = GzEncoder::new(file, Compression::fast());
        enc.write_all(payload).unwrap();
        enc.finish().unwrap();
    }

    fn write_iio(iio_dir: &Path, dev_name: &str, x: &str, y: &str) {
        let dev = iio_dir.join(dev_name);
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join("in_accel_x_raw"), x).unwrap();
        fs::write(dev.join("in_accel_y_raw"), y).unwrap();
    }

    fn write_iio_scaled(iio_dir: &Path, dev_name: &str, x: &str, y: &str, z: &str, scale: &str) {
        write_iio(iio_dir, dev_name, x, y);
        let dev = iio_dir.join(dev_name);
        fs::write(dev.join("in_accel_z_raw"), z).unwrap();
        fs::write(dev.join("in_accel_scale"), scale).unwrap();
    }

    #[test]
    fn iio_detects_portrait_landscape_and_flat_fallback() {
        let tmp = TempDir::new("iio");
        let root = tmp.path();
        let iio = root.join("iio");
        let state = root.join("last-orientation");

        // Non-accel device first must be skipped cleanly.
        fs::create_dir_all(iio.join("iio:device0")).unwrap();

        // 1. Portrait live override even when saved state is landscape.
        fs::write(&state, "landscape\n").unwrap();
        write_iio(&iio, "iio:device1", "0\n", "-480\n");
        assert_eq!(
            detect_orientation(&iio, &state).unwrap(),
            Orientation::Portrait
        );

        // 2. Landscape live even when saved state is portrait.
        fs::write(&state, "portrait\n").unwrap();
        write_iio(&iio, "iio:device1", "478\n", "-7\n");
        assert_eq!(
            detect_orientation(&iio, &state).unwrap(),
            Orientation::Landscape
        );

        // 3. Flat-table fallback uses saved state when present, else landscape.
        write_iio(&iio, "iio:device1", "10\n", "-12\n");
        assert_eq!(
            detect_orientation(&iio, &state).unwrap(),
            Orientation::Portrait
        );

        fs::remove_file(&state).unwrap();
        assert_eq!(
            detect_orientation(&iio, &state).unwrap(),
            Orientation::Landscape
        );
    }

    #[test]
    fn iio_waits_for_late_probing_accelerometer_instead_of_stale_portrait_state() {
        let tmp = TempDir::new("iio-late-probe");
        let root = tmp.path();
        let boot_dir = root.join("boot");
        let iio_dir = root.join("iio");
        let fb_dev = root.join("fb0");
        let fb_sysfs = root.join("fb0-sysfs");
        let state = root.join("settled-orientation");
        let blink = root.join("cursor_blink");

        fs::create_dir_all(&iio_dir).unwrap();
        fs::create_dir_all(&fb_sysfs).unwrap();
        fs::write(fb_sysfs.join("bits_per_pixel"), "32\n").unwrap();
        write_gzip(&boot_dir.join("fb0-portrait.bgrx.gz"), b"PORTRAIT_FRAME");
        write_gzip(&boot_dir.join("fb0-landscape.bgrx.gz"), b"LANDSCAPE_FRAME");
        // Simulate stale portrait state on disk while device sits in landscape and bma253 probes 40ms late.
        fs::write(&state, "portrait\n").unwrap();
        fs::write(&fb_dev, b"").unwrap();

        let iio_for_thread = iio_dir.clone();
        let probe_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            let staging = iio_for_thread.join(".staging-device1");
            fs::create_dir_all(&staging).unwrap();
            fs::write(staging.join("in_accel_x_raw"), "478\n").unwrap();
            fs::write(staging.join("in_accel_y_raw"), "-7\n").unwrap();
            fs::write(staging.join("in_accel_z_raw"), "166\n").unwrap();
            fs::write(staging.join("in_accel_scale"), "0.01916\n").unwrap();
            fs::rename(&staging, iio_for_thread.join("iio:device1")).unwrap();
        });

        let cfg = Config {
            boot_dir,
            iio_dir,
            fb_dev: fb_dev.clone(),
            fb_sysfs_dir: fb_sysfs,
            orient_state: state,
            fbcon_blink: blink,
            fb_poll_ms: 0,
            iio_poll_ms: 300,
        };
        run(&cfg).unwrap();
        probe_thread.join().unwrap();

        assert_eq!(fs::read(&fb_dev).unwrap(), b"LANDSCAPE_FRAME");
    }

    #[test]
    fn scaled_iio_flat_table_falls_back_to_saved_state_and_tilted_landscape_wins() {
        let tmp = TempDir::new("iio-scaled");
        let root = tmp.path();
        let iio = root.join("iio");
        let state = root.join("settled-orientation");

        fs::write(&state, "portrait\n").unwrap();

        // Unit 01 landscape baseline: (+9.16, -0.13, +3.18) m/s² -> Landscape despite stale portrait state.
        write_iio_scaled(&iio, "iio:device1", "478\n", "-7\n", "166\n", "0.01916\n");
        assert_eq!(
            detect_orientation(&iio, &state).unwrap(),
            Orientation::Landscape
        );

        // Lying flat on table: |gz| = 505 * 0.01916 = 9.68 m/s² > 7.5 -> flat fallback uses saved state.
        write_iio_scaled(&iio, "iio:device1", "180\n", "-10\n", "505\n", "0.01916\n");
        assert_eq!(
            detect_orientation(&iio, &state).unwrap(),
            Orientation::Portrait
        );

        // Portrait upright on speaker pedestal: (0, -9.16, +3.18) -> Portrait even when saved state is landscape.
        fs::write(&state, "landscape\n").unwrap();
        write_iio_scaled(&iio, "iio:device1", "-5\n", "-478\n", "166\n", "0.01916\n");
        assert_eq!(
            detect_orientation(&iio, &state).unwrap(),
            Orientation::Portrait
        );
    }

    #[test]
    fn skips_24bpp_simplefb_without_corrupting_inherited_splash() {
        let tmp = TempDir::new("simplefb-24bpp");
        let root = tmp.path();
        let boot_dir = root.join("boot");
        let iio_dir = root.join("iio");
        let fb_dev = root.join("fb0");
        let fb_sysfs = root.join("fb0-sysfs");
        let state = root.join("settled-orientation");
        let blink = root.join("cursor_blink");

        fs::create_dir_all(&iio_dir).unwrap();
        fs::create_dir_all(&fb_sysfs).unwrap();
        fs::write(fb_sysfs.join("bits_per_pixel"), "24\n").unwrap();
        write_gzip(&boot_dir.join("fb0-landscape.bgrx.gz"), b"NEW_32BPP_FRAME");
        fs::write(&fb_dev, b"INHERITED_ABOOT_24BPP_SPLASH").unwrap();

        let cfg = Config {
            boot_dir,
            iio_dir,
            fb_dev: fb_dev.clone(),
            fb_sysfs_dir: fb_sysfs,
            orient_state: state,
            fbcon_blink: blink,
            fb_poll_ms: 0,
            iio_poll_ms: 0,
        };
        run(&cfg).unwrap();
        assert_eq!(fs::read(&fb_dev).unwrap(), b"INHERITED_ABOOT_24BPP_SPLASH");
    }

    #[test]
    fn malformed_iio_fails_closed_leaving_fb_untouched() {
        let tmp = TempDir::new("malformed");
        let root = tmp.path();
        let boot_dir = root.join("boot");
        let iio_dir = root.join("iio");
        let fb_dev = root.join("fb0");
        let fb_sysfs = root.join("fb0-sysfs");
        let state = root.join("last-orientation");
        let blink = root.join("cursor_blink");

        write_gzip(&boot_dir.join("fb0-landscape.bgrx.gz"), b"NEW_FRAME");
        write_iio(&iio_dir, "iio:device0", "notanumber\n", "0\n");
        fs::write(&fb_dev, b"EXISTING_FB_SENTINEL").unwrap();

        let cfg = Config {
            boot_dir,
            iio_dir,
            fb_dev: fb_dev.clone(),
            fb_sysfs_dir: fb_sysfs,
            orient_state: state,
            fbcon_blink: blink,
            fb_poll_ms: 0,
            iio_poll_ms: 0,
        };

        let err = run(&cfg).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&fb_dev).unwrap(), b"EXISTING_FB_SENTINEL");
    }

    #[test]
    fn missing_or_readonly_fb_exits_cleanly() {
        let tmp = TempDir::new("fb-missing-ro");
        let root = tmp.path();
        let boot_dir = root.join("boot");
        let iio_dir = root.join("iio");
        let missing_fb = root.join("missing-fb0");
        let ro_fb = root.join("ro-fb0");
        let fb_sysfs = root.join("fb0-sysfs");
        let state = root.join("last-orientation");
        let blink = root.join("cursor_blink");

        fs::create_dir_all(&iio_dir).unwrap();
        write_gzip(&boot_dir.join("fb0-landscape.bgrx.gz"), b"FRAME");

        // 1. Missing fb0 exits Ok(()) and never creates a file.
        let cfg_missing = Config {
            boot_dir: boot_dir.clone(),
            iio_dir: iio_dir.clone(),
            fb_dev: missing_fb.clone(),
            fb_sysfs_dir: fb_sysfs.clone(),
            orient_state: state.clone(),
            fbcon_blink: blink.clone(),
            fb_poll_ms: 0,
            iio_poll_ms: 0,
        };
        run(&cfg_missing).unwrap();
        assert!(!missing_fb.exists());

        // 2. Read-only fb0 exits Ok(()) without modifying content (skipped if running as root).
        if unsafe { libc::geteuid() } != 0 {
            fs::write(&ro_fb, b"RO_SENTINEL").unwrap();
            fs::set_permissions(&ro_fb, fs::Permissions::from_mode(0o444)).unwrap();
            let cfg_ro = Config {
                boot_dir,
                iio_dir,
                fb_dev: ro_fb.clone(),
                fb_sysfs_dir: fb_sysfs,
                orient_state: state,
                fbcon_blink: blink,
                fb_poll_ms: 0,
                iio_poll_ms: 0,
            };
            let res = run(&cfg_ro);
            fs::set_permissions(&ro_fb, fs::Permissions::from_mode(0o644)).unwrap();
            res.unwrap();
            assert_eq!(fs::read(&ro_fb).unwrap(), b"RO_SENTINEL");
        }
    }

    #[test]
    fn streams_real_gzipped_bgrx_frame_exact_bytes() {
        let tmp = TempDir::new("stream");
        let root = tmp.path();
        let boot_dir = root.join("boot");
        let iio_dir = root.join("iio");
        let fb_dev = root.join("fb0");
        let fb_sysfs = root.join("fb0-sysfs");
        let state = root.join("last-orientation");
        let blink = root.join("cursor_blink");

        // 800x1280 BGRX = 4,096,000 bytes (spans multiple 64 KiB read/write chunks).
        let frame_len = 800 * 1280 * 4;
        let mut portrait_frame = vec![0u8; frame_len];
        for (idx, chunk) in portrait_frame.chunks_exact_mut(4).enumerate() {
            chunk[0] = (idx & 0xFF) as u8;
            chunk[1] = ((idx >> 4) & 0xFF) as u8;
            chunk[2] = ((idx >> 8) & 0xFF) as u8;
            chunk[3] = 0;
        }
        let landscape_frame = vec![0x5Au8; 64];

        write_gzip(&boot_dir.join("fb0-portrait.bgrx.gz"), &portrait_frame);
        write_gzip(&boot_dir.join("fb0-landscape.bgrx.gz"), &landscape_frame);
        write_iio(&iio_dir, "iio:device1", "0\n", "-480\n");
        fs::write(&fb_dev, b"").unwrap();
        fs::write(&blink, b"1\n").unwrap();

        let cfg = Config {
            boot_dir,
            iio_dir,
            fb_dev: fb_dev.clone(),
            fb_sysfs_dir: fb_sysfs,
            orient_state: state,
            fbcon_blink: blink.clone(),
            fb_poll_ms: 0,
            iio_poll_ms: 0,
        };
        run(&cfg).unwrap();

        assert_eq!(fs::read(&fb_dev).unwrap(), portrait_frame);
        assert_eq!(fs::read_to_string(&blink).unwrap(), "0");
    }

    #[test]
    fn root_euid_ignores_env_overrides() {
        let overrides: HashMap<&str, OsString> = [
            ("QUACK_BOOT_DIR", OsString::from("/tmp/fake-boot")),
            ("QUACK_IIO_DIR", OsString::from("/tmp/fake-iio")),
            ("QUACK_FB_DEV", OsString::from("/tmp/fake-fb0")),
            ("QUACK_FB_SYSFS_DIR", OsString::from("/tmp/fake-fb0-sysfs")),
            ("QUACK_ORIENT_STATE", OsString::from("/tmp/fake-orient")),
            ("QUACK_FBCON_BLINK", OsString::from("/tmp/fake-blink")),
            ("QUACK_FB_POLL_MS", OsString::from("10")),
            ("QUACK_IIO_POLL_MS", OsString::from("25")),
        ]
        .into_iter()
        .collect();
        let lookup = |k: &str| overrides.get(k).cloned();

        let root_cfg = Config::resolve_paths(false, lookup);
        assert_eq!(root_cfg.boot_dir, Path::new(DEFAULT_BOOT_DIR));
        assert_eq!(root_cfg.iio_dir, Path::new(DEFAULT_IIO_DIR));
        assert_eq!(root_cfg.fb_dev, Path::new(DEFAULT_FB_DEV));
        assert_eq!(root_cfg.fb_sysfs_dir, Path::new(DEFAULT_FB_SYSFS_DIR));
        assert_eq!(root_cfg.orient_state, Path::new(DEFAULT_ORIENT_STATE));
        assert_eq!(root_cfg.fbcon_blink, Path::new(DEFAULT_FBCON_BLINK));
        assert_eq!(root_cfg.fb_poll_ms, DEFAULT_FB_POLL_MS);
        assert_eq!(root_cfg.iio_poll_ms, DEFAULT_IIO_POLL_MS);

        let user_cfg = Config::resolve_paths(true, lookup);
        assert_eq!(user_cfg.boot_dir, Path::new("/tmp/fake-boot"));
        assert_eq!(user_cfg.iio_dir, Path::new("/tmp/fake-iio"));
        assert_eq!(user_cfg.fb_dev, Path::new("/tmp/fake-fb0"));
        assert_eq!(user_cfg.fb_sysfs_dir, Path::new("/tmp/fake-fb0-sysfs"));
        assert_eq!(user_cfg.orient_state, Path::new("/tmp/fake-orient"));
        assert_eq!(user_cfg.fbcon_blink, Path::new("/tmp/fake-blink"));
        assert_eq!(user_cfg.fb_poll_ms, 10);
        assert_eq!(user_cfg.iio_poll_ms, 25);
    }
}
