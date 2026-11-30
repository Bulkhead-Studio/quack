// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

use std::env;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_INIT_PATH: &str = "/sbin/init";
const DEFAULT_ROOTFS_OPTS: &str = "noatime,commit=60";
const DEFAULT_ROOT_WAIT_MS: u64 = 5000;
const MIN_ROOT_WAIT_MS: u64 = 100;
const MAX_ROOT_WAIT_MS: u64 = 30_000;
const POLL_INTERVAL_MS: u64 = 10;

const EXT4_SUPERBLOCK_OFFSET: u64 = 1024;
const EXT4_SUPERBLOCK_READ_LEN: usize = 128;
const EXT4_MAGIC_OFFSET: usize = 0x38;
const EXT4_UUID_OFFSET: usize = 0x68;
const EXT4_MAGIC: u16 = 0xEF53;

// build-boot-splash.py emits a tightly packed BGRX frame for the ThinkSmart View.
const SPLASH_WIDTH: u64 = 800;
const SPLASH_HEIGHT: u64 = 1280;
const SPLASH_ROW_BYTES: u64 = SPLASH_WIDTH * 4;
const BLOCK_DEV_PREFIXES: &[&str] = &["mmcblk", "dm-", "nvme", "vd", "sd"];

#[derive(Debug, Clone, PartialEq, Eq)]
enum RootTarget {
    DevicePath(PathBuf),
    Uuid(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DmLinearConfig {
    device: PathBuf,
    offset_sectors: u64,
    sectors: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CmdlineConfig {
    root: Option<RootTarget>,
    rootfs_opts: String,
    init_path: PathBuf,
    root_wait_ms: u64,
    read_only: bool,
    dm_linear: Option<DmLinearConfig>,
}

impl Default for CmdlineConfig {
    fn default() -> Self {
        Self {
            root: None,
            rootfs_opts: DEFAULT_ROOTFS_OPTS.to_string(),
            init_path: PathBuf::from(DEFAULT_INIT_PATH),
            root_wait_ms: DEFAULT_ROOT_WAIT_MS,
            read_only: false,
            dm_linear: None,
        }
    }
}

fn validate_uuid(raw: &str) -> io::Result<String> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() != 36 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid UUID length: {trimmed:?}"),
        ));
    }
    for (idx, &b) in bytes.iter().enumerate() {
        let is_hyphen_pos = matches!(idx, 8 | 13 | 18 | 23);
        if is_hyphen_pos {
            if b != b'-' {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid UUID separator: {trimmed:?}"),
                ));
            }
        } else if !b.is_ascii_hexdigit() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid UUID character: {trimmed:?}"),
            ));
        }
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn validate_abs_path(path: &str, require_dev_prefix: bool) -> io::Result<PathBuf> {
    if path.is_empty()
        || !path.starts_with('/')
        || path.contains('\0')
        || path.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsafe or non-absolute path rejected: {path:?}"),
        ));
    }

    if path == "/" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bare '/' path rejected",
        ));
    }

    for segment in path[1..].split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("path traversal or empty segment rejected: {path:?}"),
            ));
        }
    }

    if require_dev_prefix && !path.starts_with("/dev/") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("device path must start with /dev/: {path:?}"),
        ));
    }

    Ok(PathBuf::from(path))
}

fn validate_init_path(path: &str) -> io::Result<PathBuf> {
    validate_abs_path(path, false)
}

fn parse_root_spec(spec: &str) -> io::Result<RootTarget> {
    if spec.is_empty()
        || spec.contains('\0')
        || spec.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsafe root specifier rejected: {spec:?}"),
        ));
    }
    if let Some(uuid) = spec
        .strip_prefix("UUID=")
        .or_else(|| spec.strip_prefix("uuid="))
    {
        return Ok(RootTarget::Uuid(validate_uuid(uuid)?));
    }
    if spec.starts_with('/') {
        return Ok(RootTarget::DevicePath(validate_abs_path(spec, false)?));
    }
    if let Ok(uuid) = validate_uuid(spec) {
        return Ok(RootTarget::Uuid(uuid));
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("unsupported root specifier: {spec:?}"),
    ))
}

fn normalize_rootfs_opts(raw: &str) -> io::Result<String> {
    if raw.contains('\0') || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsafe rootfsopts rejected: {raw:?}"),
        ));
    }

    let mut saw_defaults = false;
    let mut parts: Vec<String> = Vec::new();
    for opt in raw.split(',').filter(|s| !s.is_empty()) {
        if opt == "defaults" {
            saw_defaults = true;
            continue;
        }
        parts.push(opt.to_string());
    }

    if saw_defaults || parts.is_empty() {
        if !parts.iter().any(|o| {
            matches!(
                o.as_str(),
                "noatime" | "relatime" | "atime" | "strictatime"
            )
        }) {
            parts.push("noatime".to_string());
        }
        if !parts.iter().any(|o| o.starts_with("commit=")) {
            parts.push("commit=60".to_string());
        }
    }

    Ok(parts.join(","))
}

fn parse_cmdline(cmdline: &str) -> io::Result<CmdlineConfig> {
    let mut cfg = CmdlineConfig::default();

    let mut quack_root: Option<RootTarget> = None;
    let mut std_root: Option<RootTarget> = None;
    let mut pmos_root_uuid: Option<RootTarget> = None;

    let mut quack_rootfsopts: Option<String> = None;
    let mut pmos_rootfsopts: Option<String> = None;

    let mut quack_init: Option<PathBuf> = None;
    let mut std_init: Option<PathBuf> = None;

    let mut dm_dev: Option<PathBuf> = None;
    let mut dm_offset: Option<u64> = None;
    let mut dm_sectors: Option<u64> = None;

    for token in cmdline.split_whitespace() {
        if token == "ro" {
            cfg.read_only = true;
        } else if token == "rw" {
            cfg.read_only = false;
        } else if let Some(val) = token.strip_prefix("quack_root=") {
            quack_root = Some(parse_root_spec(val)?);
        } else if let Some(val) = token.strip_prefix("root=") {
            // Only parse path or UUID= forms; ignore unrelated root= formats safely.
            if val.starts_with('/')
                || val.starts_with("UUID=")
                || val.starts_with("uuid=")
            {
                std_root = Some(parse_root_spec(val)?);
            }
        } else if let Some(val) = token.strip_prefix("pmos_root_uuid=") {
            pmos_root_uuid = Some(RootTarget::Uuid(validate_uuid(val)?));
        } else if let Some(val) = token.strip_prefix("quack_rootfsopts=") {
            quack_rootfsopts = Some(normalize_rootfs_opts(val)?);
        } else if let Some(val) = token.strip_prefix("pmos_rootfsopts=") {
            pmos_rootfsopts = Some(normalize_rootfs_opts(val)?);
        } else if let Some(val) = token.strip_prefix("quack_init=") {
            quack_init = Some(validate_init_path(val)?);
        } else if let Some(val) = token.strip_prefix("init=") {
            std_init = Some(validate_init_path(val)?);
        } else if let Some(val) = token.strip_prefix("quack_root_wait_ms=") {
            if let Ok(ms) = val.parse::<u64>() {
                cfg.root_wait_ms = ms.clamp(MIN_ROOT_WAIT_MS, MAX_ROOT_WAIT_MS);
            }
        } else if let Some(val) = token.strip_prefix("quack_dm_dev=") {
            dm_dev = Some(validate_abs_path(val, true)?);
        } else if let Some(val) = token.strip_prefix("quack_dm_offset=") {
            dm_offset = Some(val.parse::<u64>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid quack_dm_offset: {val:?}"),
                )
            })?);
        } else if let Some(val) = token.strip_prefix("quack_dm_sectors=") {
            let sectors = val.parse::<u64>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid quack_dm_sectors: {val:?}"),
                )
            })?;
            if sectors == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "quack_dm_sectors must be greater than 0",
                ));
            }
            dm_sectors = Some(sectors);
        }
    }

    cfg.root = quack_root.or(std_root).or(pmos_root_uuid);
    if let Some(opts) = quack_rootfsopts.or(pmos_rootfsopts) {
        cfg.rootfs_opts = opts;
    }
    if let Some(init) = quack_init.or(std_init) {
        cfg.init_path = init;
    }

    match (dm_dev, dm_offset, dm_sectors) {
        (Some(device), Some(offset_sectors), Some(sectors)) => {
            cfg.dm_linear = Some(DmLinearConfig {
                device,
                offset_sectors,
                sectors,
            });
        }
        (None, None, None) => {}
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "incomplete quack_dm_* arguments (need dev, offset, sectors)",
            ));
        }
    }

    Ok(cfg)
}

fn parse_ext4_superblock_uuid(sb: &[u8]) -> Option<String> {
    if sb.len() < EXT4_UUID_OFFSET + 16 {
        return None;
    }
    let magic = u16::from_le_bytes([sb[EXT4_MAGIC_OFFSET], sb[EXT4_MAGIC_OFFSET + 1]]);
    if magic != EXT4_MAGIC {
        return None;
    }
    let u = &sb[EXT4_UUID_OFFSET..EXT4_UUID_OFFSET + 16];
    Some(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        u[0], u[1], u[2], u[3],
        u[4], u[5],
        u[6], u[7],
        u[8], u[9],
        u[10], u[11], u[12], u[13], u[14], u[15]
    ))
}

fn read_ext4_uuid(path: &Path) -> io::Result<Option<String>> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(EXT4_SUPERBLOCK_OFFSET))?;
    let mut buf = [0u8; EXT4_SUPERBLOCK_READ_LEN];
    match file.read_exact(&mut buf) {
        Ok(()) => Ok(parse_ext4_superblock_uuid(&buf)),
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(err) => Err(err),
    }
}

fn is_candidate_block_name(name: &str) -> bool {
    BLOCK_DEV_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn scan_block_dir(dev_dir: &Path, target_uuid: &str) -> io::Result<Option<PathBuf>> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(dev_dir)? {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if !ft.is_block_device() && !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if is_candidate_block_name(name_str) {
            candidates.push(entry.path());
        }
    }

    candidates.sort();
    for path in candidates {
        if let Ok(Some(uuid)) = read_ext4_uuid(&path) {
            if uuid.eq_ignore_ascii_case(target_uuid) {
                return Ok(Some(path));
            }
        }
    }
    Ok(None)
}

fn try_early_fb_splash(splash_path: &Path, fb_path: &Path, layout: &Path) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(splash_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if !meta.file_type().is_file() || meta.len() != SPLASH_ROW_BYTES * SPLASH_HEIGHT {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "wrong splash frame size"));
    }

    // The bootloader may expose packed RGB888; writing four bytes per pixel would corrupt
    // the inherited frame before the write reaches the end of framebuffer memory.
    let read = |attr| fs::read_to_string(layout.join(attr));
    let bpp = read("bits_per_pixel")?;
    let stride = read("stride")?;
    let size = read("virtual_size")?;
    if bpp.trim() != "32"
        || stride.trim().parse() != Ok(SPLASH_ROW_BYTES)
        || size.trim().split_once(',').is_none_or(|(w, h)| {
            w.trim().parse() != Ok(SPLASH_WIDTH) || h.trim().parse() != Ok(SPLASH_HEIGHT)
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "incompatible framebuffer: {} bpp, stride {}, size {}",
                bpp.trim(),
                stride.trim(),
                size.trim()
            ),
        ));
    }

    let mut src = File::open(splash_path)?;
    let mut dst = match OpenOptions::new().write(true).open(fb_path) {
        Ok(f) => f,
        Err(_) => return Ok(false),
    };

    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        dst.write_all(&buf[..n])?;
    }
    let _ = dst.flush();
    Ok(true)
}

fn guard_pid1(pid: libc::pid_t) -> io::Result<()> {
    if pid != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to execute PID-1 mounts/switch_root when PID != 1 (pid={pid})"),
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux_pid1 {
    use super::*;

    fn log_kmsg(msg: &str) {
        log_kmsg_at(6, msg);
    }

    fn log_kmsg_at(priority: u8, msg: &str) {
        if let Ok(mut f) = OpenOptions::new().write(true).open("/dev/kmsg") {
            // Each write is one record. Keep its priority, tag and message together.
            let line = format!("<{priority}>quack-init: {msg}\n");
            let _ = f.write_all(line.as_bytes());
        } else if priority < 7 {
            eprintln!("quack-init: {msg}");
        }
    }

    fn to_cstring(path: &Path) -> io::Result<CString> {
        CString::new(path.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "path contains interior NUL byte",
            )
        })
    }

    fn mount_fs(
        source: &str,
        target: &Path,
        fstype: &str,
        flags: libc::c_ulong,
        data: Option<&str>,
    ) -> io::Result<()> {
        let src_c = CString::new(source).expect("static/valid source");
        let dst_c = to_cstring(target)?;
        let fstype_c = CString::new(fstype).expect("static/valid fstype");
        let data_c = match data {
            Some(d) => Some(CString::new(d).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "mount data contains interior NUL byte",
                )
            })?),
            None => None,
        };
        let data_ptr = data_c
            .as_ref()
            .map_or(std::ptr::null(), |c| c.as_ptr().cast());

        // SAFETY: All pointers remain valid NUL-terminated strings across the syscall.
        let rc = unsafe {
            libc::mount(
                src_c.as_ptr(),
                dst_c.as_ptr(),
                fstype_c.as_ptr(),
                flags,
                data_ptr,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn mount_pseudo_fs(source: &str, target: &Path, fstype: &str, flags: libc::c_ulong, data: Option<&str>) -> io::Result<()> {
        fs::create_dir_all(target)?;
        match mount_fs(source, target, fstype, flags, data) {
            Ok(()) => Ok(()),
            Err(err) if err.raw_os_error() == Some(libc::EBUSY) => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn split_mount_options(opts: &str, read_only: bool) -> (libc::c_ulong, Option<String>) {
        let mut flags: libc::c_ulong = if read_only { libc::MS_RDONLY } else { 0 };
        let mut fs_opts: Vec<&str> = Vec::new();

        for opt in opts.split(',').filter(|s| !s.is_empty()) {
            match opt {
                "defaults" | "auto" | "noauto" | "user" | "nouser" | "async" | "suid" | "dev"
                | "exec" | "atime" => {}
                "ro" => flags |= libc::MS_RDONLY,
                "rw" => flags &= !libc::MS_RDONLY,
                "noatime" => flags |= libc::MS_NOATIME,
                "nodiratime" => flags |= libc::MS_NODIRATIME,
                "relatime" => flags |= libc::MS_RELATIME,
                "strictatime" => flags |= libc::MS_STRICTATIME,
                "nosuid" => flags |= libc::MS_NOSUID,
                "nodev" => flags |= libc::MS_NODEV,
                "noexec" => flags |= libc::MS_NOEXEC,
                "sync" => flags |= libc::MS_SYNCHRONOUS,
                "dirsync" => flags |= libc::MS_DIRSYNC,
                other => fs_opts.push(other),
            }
        }

        let data = if fs_opts.is_empty() {
            None
        } else {
            Some(fs_opts.join(","))
        };
        (flags, data)
    }

    fn wait_for_path(path: &Path, timeout_ms: u64) -> io::Result<PathBuf> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if path.exists() {
                return Ok(path.to_path_buf());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("timed out waiting for {}", path.display()),
                ));
            }
            thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
        }
    }

    fn wait_for_uuid(uuid: &str, timeout_ms: u64) -> io::Result<PathBuf> {
        let dev_dir = Path::new("/dev");
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if let Ok(Some(found)) = scan_block_dir(dev_dir, uuid) {
                return Ok(found);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("timed out waiting for ext4 UUID {uuid}"),
                ));
            }
            thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
        }
    }

    fn setup_dm_linear(dm: &DmLinearConfig, timeout_ms: u64) -> io::Result<PathBuf> {
        wait_for_path(&dm.device, timeout_ms)?;
        let dmsetup = [Path::new("/sbin/dmsetup"), Path::new("/usr/sbin/dmsetup")]
            .into_iter()
            .find(|p| p.exists())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "quack_dm_* configured but /sbin/dmsetup not present in initramfs",
                )
            })?;

        let table = format!(
            "0 {} linear {} {}",
            dm.sectors,
            dm.device.display(),
            dm.offset_sectors
        );
        let status = Command::new(dmsetup)
            .env("DM_DISABLE_UDEV", "1")
            .args(["create", "quack_root", "--table", &table])
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "dmsetup create quack_root failed with {status}"
            )));
        }

        wait_for_path(Path::new("/dev/mapper/quack_root"), timeout_ms)
    }

    fn move_mount(source: &Path, target: &Path) -> io::Result<()> {
        let src_c = to_cstring(source)?;
        let dst_c = to_cstring(target)?;
        // SAFETY: Valid NUL-terminated source and target paths with MS_MOVE.
        let rc = unsafe {
            libc::mount(
                src_c.as_ptr(),
                dst_c.as_ptr(),
                std::ptr::null(),
                libc::MS_MOVE,
                std::ptr::null(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn reclaim_initramfs_dir(dir: &Path, root_dev: u64, skip: &[&Path]) {
        use std::os::unix::fs::MetadataExt;
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if skip.iter().any(|s| *s == path) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.dev() != root_dev {
                continue;
            }
            if meta.is_dir() {
                reclaim_initramfs_dir(&path, root_dev, skip);
                let _ = fs::remove_dir(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }

    fn switch_root(newroot: &Path, init_path: &Path) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let old_root_dev = fs::symlink_metadata("/").map(|m| m.dev()).ok();

        for sub in ["dev", "proc", "sys"] {
            let src = Path::new("/").join(sub);
            let dst = newroot.join(sub);
            let _ = fs::create_dir_all(&dst);
            if let Err(err) = move_mount(&src, &dst) {
                log_kmsg(&format!(
                    "warning: failed moving {} -> {}: {err}",
                    src.display(),
                    dst.display()
                ));
            }
        }

        // Reclaim initramfs tmpfs RAM (e.g. /init and optional /splash.bgrx) strictly on the
        // initial rootfs device, never crossing mount boundaries into /newroot.
        if let Some(root_dev) = old_root_dev {
            reclaim_initramfs_dir(Path::new("/"), root_dev, &[newroot]);
        }

        env::set_current_dir(newroot)?;
        move_mount(Path::new("."), Path::new("/"))?;

        let dot = CString::new(".").expect("static string");
        // SAFETY: "." is a valid NUL-terminated path; we are PID 1 switching rootfs.
        if unsafe { libc::chroot(dot.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        env::set_current_dir("/")?;

        let init_c = to_cstring(init_path)?;
        let arg0 = init_c.clone();
        let argv = [arg0.as_ptr(), std::ptr::null()];
        let env_path = CString::new("PATH=/sbin:/usr/sbin:/bin:/usr/bin").expect("static");
        let env_term = CString::new("TERM=linux").expect("static");
        let envp = [env_path.as_ptr(), env_term.as_ptr(), std::ptr::null()];

        // SAFETY: argv and envp are valid NUL-terminated arrays ending in NULL.
        unsafe {
            libc::execve(init_c.as_ptr(), argv.as_ptr(), envp.as_ptr());
        }
        Err(io::Error::last_os_error())
    }

    pub fn run_init() -> io::Result<()> {
        // SAFETY: getpid() has no preconditions and always succeeds.
        guard_pid1(unsafe { libc::getpid() })?;

        mount_pseudo_fs("devtmpfs", Path::new("/dev"), "devtmpfs", libc::MS_NOSUID, Some("mode=0755"))?;
        mount_pseudo_fs(
            "proc",
            Path::new("/proc"),
            "proc",
            libc::MS_NODEV | libc::MS_NOEXEC | libc::MS_NOSUID,
            None,
        )?;
        mount_pseudo_fs(
            "sysfs",
            Path::new("/sys"),
            "sysfs",
            libc::MS_NODEV | libc::MS_NOEXEC | libc::MS_NOSUID,
            None,
        )?;

        if let Err(err) = try_early_fb_splash(
            Path::new("/splash.bgrx"),
            Path::new("/dev/fb0"),
            Path::new("/sys/class/graphics/fb0"),
        ) {
            // The optional framebuffer may still be owned by simplefb. Keep this diagnostic
            // in the journal without drawing it over the inherited bootloader splash.
            log_kmsg_at(7, &format!("splash skipped: {err}"));
        }

        let cmdline_str = fs::read_to_string("/proc/cmdline")?;
        let cfg = parse_cmdline(&cmdline_str)?;

        let root_dev = if let Some(ref dm) = cfg.dm_linear {
            setup_dm_linear(dm, cfg.root_wait_ms)?
        } else {
            match cfg.root {
                Some(RootTarget::DevicePath(ref p)) => wait_for_path(p, cfg.root_wait_ms)?,
                Some(RootTarget::Uuid(ref uuid)) => wait_for_uuid(uuid, cfg.root_wait_ms)?,
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "no root=, quack_root=, pmos_root_uuid=, or quack_dm_* specified in /proc/cmdline",
                    ));
                }
            }
        };

        let newroot = Path::new("/newroot");
        fs::create_dir_all(newroot)?;
        let (flags, data) = split_mount_options(&cfg.rootfs_opts, cfg.read_only);
        let root_src = root_dev.to_string_lossy();
        mount_fs(&root_src, newroot, "ext4", flags, data.as_deref())?;

        log_kmsg(&format!(
            "mounted {} -> /newroot ({}), exec {}",
            root_dev.display(),
            cfg.rootfs_opts,
            cfg.init_path.display()
        ));

        switch_root(newroot, &cfg.init_path)
    }
}

#[cfg(not(target_os = "linux"))]
mod linux_pid1 {
    use super::*;

    pub fn run_init() -> io::Result<()> {
        guard_pid1(unsafe { libc::getpid() })?;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "quack-init PID-1 boot is only supported on Linux",
        ))
    }
}

fn main() -> ExitCode {
    if env::args().skip(1).any(|arg| arg == "--check") {
        println!("quack-init: check ok");
        return ExitCode::SUCCESS;
    }

    match linux_pid1::run_init() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("quack-init: ERROR: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!(
                "quack-init-test-{prefix}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self { path: dir }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn make_ext4_image(uuid: [u8; 16], magic: u16) -> Vec<u8> {
        let mut img = vec![0u8; EXT4_SUPERBLOCK_OFFSET as usize + EXT4_SUPERBLOCK_READ_LEN];
        let sb = &mut img[EXT4_SUPERBLOCK_OFFSET as usize..];
        sb[EXT4_MAGIC_OFFSET..EXT4_MAGIC_OFFSET + 2].copy_from_slice(&magic.to_le_bytes());
        sb[EXT4_UUID_OFFSET..EXT4_UUID_OFFSET + 16].copy_from_slice(&uuid);
        img
    }

    #[test]
    fn early_splash_preserves_packed_rgb_and_writes_complete_bgrx() {
        let tmp = TempDir::new("splash");
        let splash = tmp.path().join("splash.bgrx");
        let fb = tmp.path().join("fb0");
        let frame = vec![0x5a; (SPLASH_ROW_BYTES * SPLASH_HEIGHT) as usize];
        fs::write(&splash, &frame).unwrap();
        fs::write(&fb, b"existing bootloader frame").unwrap();
        fs::write(tmp.path().join("bits_per_pixel"), "24\n").unwrap();
        fs::write(tmp.path().join("stride"), "2400\n").unwrap();
        fs::write(tmp.path().join("virtual_size"), "800,1280\n").unwrap();
        let err = try_early_fb_splash(&splash, &fb, tmp.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert_eq!(fs::read(&fb).unwrap(), b"existing bootloader frame");

        fs::write(tmp.path().join("bits_per_pixel"), "32\n").unwrap();
        fs::write(tmp.path().join("stride"), "3200\n").unwrap();
        assert!(try_early_fb_splash(&splash, &fb, tmp.path()).unwrap());
        assert_eq!(fs::read(&fb).unwrap(), frame);
    }

    #[test]
    fn cmdline_parses_pmos_and_upgrades_defaults_to_noatime_commit60() {
        let cmdline = "console=tty0 pmos_boot_uuid=11111111-2222-3333-4444-555555555555 \
                       pmos_root_uuid=AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE \
                       pmos_rootfsopts=defaults quack_root_wait_ms=2500 rw";
        let cfg = parse_cmdline(cmdline).unwrap();
        assert_eq!(
            cfg.root,
            Some(RootTarget::Uuid(
                "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string()
            ))
        );
        assert_eq!(cfg.rootfs_opts, "noatime,commit=60");
        assert_eq!(cfg.init_path, PathBuf::from("/sbin/init"));
        assert_eq!(cfg.root_wait_ms, 2500);
        assert!(!cfg.read_only);
        assert!(cfg.dm_linear.is_none());

        // Also check clamping and quack_root overriding pmos_root_uuid.
        let cfg2 = parse_cmdline(
            "pmos_root_uuid=11111111-2222-3333-4444-555555555555 \
             quack_root=/dev/mmcblk0p15 quack_rootfsopts=defaults,errors=remount-ro \
             quack_init=/lib/systemd/systemd quack_root_wait_ms=99999 ro",
        )
        .unwrap();
        assert_eq!(
            cfg2.root,
            Some(RootTarget::DevicePath(PathBuf::from("/dev/mmcblk0p15")))
        );
        assert_eq!(cfg2.rootfs_opts, "errors=remount-ro,noatime,commit=60");
        assert_eq!(cfg2.init_path, PathBuf::from("/lib/systemd/systemd"));
        assert_eq!(cfg2.root_wait_ms, MAX_ROOT_WAIT_MS);
        assert!(cfg2.read_only);
    }

    #[test]
    fn cmdline_rejects_traversal_and_relative_init_paths() {
        for bad in [
            "init=sbin/init",
            "quack_init=sbin/init",
            "init=/sbin/../bin/sh",
            "quack_init=/../etc/passwd",
            "init=/sbin/./init",
            "quack_init=/",
            "quack_init=/sbin//init",
            "init=",
        ] {
            let err = parse_cmdline(bad).unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "expected rejection for {bad:?}"
            );
        }

        // Control chars in init= must also be rejected.
        let err = parse_cmdline("quack_init=/sbin/init\x07").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn ext4_superblock_uuid_parser_matches_valid_and_rejects_bad_magic() {
        let uuid_bytes = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ];
        let valid_img = make_ext4_image(uuid_bytes, EXT4_MAGIC);
        let parsed = parse_ext4_superblock_uuid(&valid_img[EXT4_SUPERBLOCK_OFFSET as usize..]);
        assert_eq!(
            parsed.as_deref(),
            Some("01234567-89ab-cdef-fedc-ba9876543210")
        );

        let bad_magic_img = make_ext4_image(uuid_bytes, 0x1234);
        assert_eq!(
            parse_ext4_superblock_uuid(&bad_magic_img[EXT4_SUPERBLOCK_OFFSET as usize..]),
            None
        );

        // Too-short slice must safely return None without panicking.
        assert_eq!(parse_ext4_superblock_uuid(&[0u8; 64]), None);
    }

    #[test]
    fn scan_block_dir_finds_matching_ext4_uuid_file() {
        let tmp = TempDir::new("scan");
        let dev_dir = tmp.path();

        let other_uuid = [0x11; 16];
        let target_uuid = [
            0xde, 0xad, 0xbe, 0xef, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0x00, 0x11, 0x22, 0x33,
            0x44, 0x55,
        ];
        let expected_str = "deadbeef-1234-5678-9abc-001122334455";

        fs::write(
            dev_dir.join("mmcblk0p1"),
            make_ext4_image(other_uuid, EXT4_MAGIC),
        )
        .unwrap();
        fs::write(
            dev_dir.join("mmcblk0p2"),
            make_ext4_image(other_uuid, 0x0000),
        )
        .unwrap();
        // Non-block-prefix file with matching UUID must be ignored by prefix filter.
        fs::write(
            dev_dir.join("ttyS0"),
            make_ext4_image(target_uuid, EXT4_MAGIC),
        )
        .unwrap();
        let target_path = dev_dir.join("mmcblk0p15");
        fs::write(&target_path, make_ext4_image(target_uuid, EXT4_MAGIC)).unwrap();

        let found = scan_block_dir(dev_dir, expected_str).unwrap();
        assert_eq!(found, Some(target_path));

        let missing = scan_block_dir(dev_dir, "ffffffff-ffff-ffff-ffff-ffffffffffff").unwrap();
        assert_eq!(missing, None);
    }

    #[test]
    fn non_pid1_guard_refuses_to_mount() {
        // SAFETY: getpid() is always safe to call.
        let current_pid = unsafe { libc::getpid() };
        assert_ne!(current_pid, 1, "unit tests must not run as PID 1");
        let err = guard_pid1(current_pid).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        assert!(guard_pid1(1).is_ok());
    }
}
