// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

use std::collections::HashSet;
use std::env;
use std::ffi::{CString, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const DEFAULT_PROC_CMDLINE: &str = "/proc/cmdline";
const DEFAULT_BASEDIR: &str = "/lib/firmware/msm-firmware-loader";
const DEFAULT_SYS_BLOCK: &str = "/sys/block";
const DEFAULT_PARAM_PATH: &str = "/sys/module/firmware_class/parameters/path";

const FSTYPES: &[&str] = &["vfat", "ext4", "ext2"];
const VENUS_DIRS: &[&str] = &[
    "venus-1.8",
    "venus-3.0",
    "venus-4.2",
    "venus-4.4",
    "venus-5.2",
    "venus-5.4",
    "vpu-1.0",
    "vpu-2.0",
];

#[derive(Debug, Clone)]
struct Config {
    proc_cmdline: PathBuf,
    basedir: PathBuf,
    sys_block: PathBuf,
    param_path: PathBuf,
    no_mount: bool,
}

impl Config {
    fn should_allow_env_overrides(no_mount: bool, is_root: bool) -> bool {
        // Security hardening: when running as root (euid == 0) in normal mount mode,
        // ignore QUACK_FW_* environment overrides and enforce hardcoded system paths.
        !is_root || no_mount
    }

    fn from_env(no_mount: bool) -> Self {
        // SAFETY: geteuid() has no preconditions and always succeeds.
        let is_root = unsafe { libc::geteuid() } == 0;
        Self::resolve_paths(
            no_mount,
            Self::should_allow_env_overrides(no_mount, is_root),
            |key| env::var_os(key),
        )
    }

    fn resolve_paths<F>(no_mount: bool, allow_env_overrides: bool, get_env: F) -> Self
    where
        F: Fn(&str) -> Option<OsString>,
    {
        let pick = |key: &str, default: &str| -> PathBuf {
            if allow_env_overrides {
                if let Some(val) = get_env(key) {
                    if !val.is_empty() {
                        return PathBuf::from(val);
                    }
                }
            }
            PathBuf::from(default)
        };
        Self {
            proc_cmdline: pick("QUACK_FW_PROC_CMDLINE", DEFAULT_PROC_CMDLINE),
            basedir: pick("QUACK_FW_BASEDIR", DEFAULT_BASEDIR),
            sys_block: pick("QUACK_FW_SYS_BLOCK", DEFAULT_SYS_BLOCK),
            param_path: pick("QUACK_FW_PARAM_PATH", DEFAULT_PARAM_PATH),
            no_mount,
        }
    }
}

/// Validates that a device, partition, or file name contains no path traversal,
/// path separators, or NUL bytes.
fn validate_safe_name(name: &str) -> io::Result<&str> {
    if name.is_empty()
        || name == "."
        || name.contains('/')
        || name.contains('\0')
        || name.contains("..")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsafe name rejected: {name:?}"),
        ));
    }
    Ok(name)
}

fn read_slot_suffix(proc_cmdline: &Path) -> io::Result<String> {
    let content = match fs::read_to_string(proc_cmdline) {
        Ok(c) => c,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(err) => return Err(err),
    };
    for token in content.split_whitespace() {
        if let Some(val) = token.strip_prefix("androidboot.slot_suffix=") {
            if !val.is_empty() {
                validate_safe_name(val)?;
            }
            return Ok(val.to_string());
        }
    }
    Ok(String::new())
}

fn to_cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains interior NUL byte",
        )
    })
}

fn mount_tmpfs(target: &Path) -> io::Result<()> {
    let source = CString::new("none").expect("static string");
    let target_c = to_cstring(target)?;
    let fstype = CString::new("tmpfs").expect("static string");
    let data = CString::new("mode=0755").expect("static string");
    let flags = libc::MS_NODEV | libc::MS_NOEXEC | libc::MS_NOSUID;

    // SAFETY: All pointers are valid NUL-terminated C strings for the duration of the syscall.
    let rc = unsafe {
        libc::mount(
            source.as_ptr(),
            target_c.as_ptr(),
            fstype.as_ptr(),
            flags,
            data.as_ptr().cast(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn mount_ro_block(dev_path: &Path, mount_point: &Path) -> io::Result<()> {
    let dev_c = to_cstring(dev_path)?;
    let target_c = to_cstring(mount_point)?;
    let flags = libc::MS_RDONLY | libc::MS_NODEV | libc::MS_NOEXEC | libc::MS_NOSUID;

    let mut last_err = None;
    for fstype_str in FSTYPES {
        let fstype_c = CString::new(*fstype_str).expect("static fstype");
        // SAFETY: All pointers are valid NUL-terminated C strings for the duration of the syscall.
        let rc = unsafe {
            libc::mount(
                dev_c.as_ptr(),
                target_c.as_ptr(),
                fstype_c.as_ptr(),
                flags,
                std::ptr::null(),
            )
        };
        if rc == 0 {
            return Ok(());
        }
        last_err = Some(io::Error::last_os_error());
    }

    Err(last_err.unwrap_or_else(|| io::Error::other("no filesystem types configured")))
}

fn parse_uevent(content: &str) -> io::Result<(Option<String>, Option<String>)> {
    let mut devname = None;
    let mut partname = None;
    for line in content.lines() {
        if let Some(val) = line.strip_prefix("DEVNAME=") {
            validate_safe_name(val)?;
            devname = Some(val.to_string());
        } else if let Some(val) = line.strip_prefix("PARTNAME=") {
            validate_safe_name(val)?;
            partname = Some(val.to_string());
        }
    }
    Ok((devname, partname))
}

fn sorted_dir_names(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("non-UTF-8 entry in {}", dir.display()),
            )
        })?;
        validate_safe_name(name_str)?;
        names.push(name_str.to_string());
    }
    names.sort();
    Ok(names)
}

fn mount_firmware_partitions(sys_block: &Path, mnt_dir: &Path, slot: &str) -> io::Result<()> {
    let modem_part = format!("modem{slot}");
    let wanted = ["apnhlos", "bluetooth", modem_part.as_str(), "persist"];

    let Ok(block_names) = sorted_dir_names(sys_block) else {
        return Ok(());
    };
    for block_name in block_names {
        if !block_name.starts_with("mmcblk") {
            continue;
        }
        let block_dir = sys_block.join(&block_name);
        let Ok(part_names) = sorted_dir_names(&block_dir) else {
            continue;
        };
        for part_dir_name in part_names {
            if !part_dir_name.starts_with(&block_name)
                || !part_dir_name[block_name.len()..].starts_with('p')
            {
                continue;
            }
            let uevent_path = block_dir.join(&part_dir_name).join("uevent");
            let Ok(content) = fs::read_to_string(&uevent_path) else {
                continue;
            };
            let (Some(devname), Some(partname)) = parse_uevent(&content)? else {
                continue;
            };
            if !wanted.contains(&partname.as_str()) {
                continue;
            }

            let mount_point = mnt_dir.join(&partname);
            fs::create_dir_all(&mount_point)?;
            let dev_path = Path::new("/dev").join(&devname);
            if let Err(err) = mount_ro_block(&dev_path, &mount_point) {
                eprintln!(
                    "quack-fw-loader: failed to mount {} ({}) at {}: {}",
                    dev_path.display(),
                    partname,
                    mount_point.display(),
                    err
                );
                let _ = fs::remove_dir(&mount_point);
            }
        }
    }
    Ok(())
}

fn record_dot_prefixes(name: &str, dot_prefixes: &mut HashSet<String>) {
    for (idx, _) in name.match_indices('.') {
        dot_prefixes.insert(name[..=idx].to_string());
    }
}

fn link_if_absent(src: &Path, dst: &Path) -> io::Result<bool> {
    if dst.symlink_metadata().is_ok() {
        return Ok(false);
    }
    symlink(src, dst)?;
    Ok(true)
}

fn link_extra_path(
    param_path: &Path,
    target_dir: &Path,
    target_names: &mut HashSet<String>,
    target_dot_prefixes: &mut HashSet<String>,
) -> io::Result<()> {
    let extra_raw = match fs::read_to_string(param_path) {
        Ok(s) => s,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let extra_trimmed = extra_raw.trim();
    if extra_trimmed.is_empty() {
        return Ok(());
    }
    let extra_dir = Path::new(extra_trimmed);
    if !extra_dir.is_dir() {
        return Ok(());
    }

    for name in sorted_dir_names(extra_dir)? {
        let src = extra_dir.join(&name);
        let dst = target_dir.join(&name);
        if link_if_absent(&src, &dst)? {
            record_dot_prefixes(&name, target_dot_prefixes);
            target_names.insert(name);
        }
    }
    Ok(())
}

fn blob_stem(filename: &str) -> &str {
    filename.rsplit_once('.').map_or(filename, |(stem, _)| stem)
}

fn link_partition_images(
    mnt_dir: &Path,
    target_dir: &Path,
    target_names: &mut HashSet<String>,
    target_dot_prefixes: &mut HashSet<String>,
) -> io::Result<()> {
    if !mnt_dir.is_dir() {
        return Ok(());
    }
    for part_name in sorted_dir_names(mnt_dir)? {
        let image_dir = mnt_dir.join(&part_name).join("image");
        if !image_dir.is_dir() {
            continue;
        }
        let entries = sorted_dir_names(&image_dir)?;
        for filename in &entries {
            let stem = blob_stem(filename);
            let stem_dot = format!("{stem}.");
            if target_dot_prefixes.contains(&stem_dot) {
                continue;
            }
            for cand in &entries {
                if !cand.starts_with(stem) {
                    continue;
                }
                if target_names.contains(cand) {
                    continue;
                }
                let src = image_dir.join(cand);
                let dst = target_dir.join(cand);
                if link_if_absent(&src, &dst)? {
                    record_dot_prefixes(cand, target_dot_prefixes);
                    target_names.insert(cand.clone());
                }
            }
        }
    }
    Ok(())
}

fn link_persist_wlan_nv(mnt_dir: &Path, target_dir: &Path) -> io::Result<()> {
    let persist_nv = mnt_dir.join("persist").join("WCNSS_qcom_wlan_nv.bin");
    if persist_nv.is_file() {
        let target_nv = target_dir.join("WCNSS_qcom_wlan_nv.bin");
        link_if_absent(&persist_nv, &target_nv)?;
    }
    Ok(())
}

fn link_venus_subdirs(target_dir: &Path) -> io::Result<()> {
    let venus_mdt = target_dir.join("venus.mdt");
    let qcom_dir = target_dir.join("qcom");
    if !venus_mdt.is_file() || qcom_dir.symlink_metadata().is_ok() {
        return Ok(());
    }

    let venus_x = qcom_dir.join("venus-x");
    fs::create_dir_all(&venus_x)?;
    for name in sorted_dir_names(target_dir)? {
        if name.starts_with("venus.") {
            let src = target_dir.join(&name);
            let dst = venus_x.join(&name);
            link_if_absent(&src, &dst)?;
        }
    }
    for vdir in VENUS_DIRS {
        let link_path = qcom_dir.join(vdir);
        link_if_absent(&venus_x, &link_path)?;
    }
    Ok(())
}

fn link_wlan_prima_nv(target_dir: &Path) -> io::Result<()> {
    let target_nv = target_dir.join("WCNSS_qcom_wlan_nv.bin");
    if target_nv.symlink_metadata().is_err() {
        return Ok(());
    }
    let prima_dir = target_dir.join("wlan").join("prima");
    let prima_nv = prima_dir.join("WCNSS_qcom_wlan_nv.bin");
    if prima_nv.symlink_metadata().is_err() {
        fs::create_dir_all(&prima_dir)?;
        link_if_absent(&target_nv, &prima_nv)?;
    }
    Ok(())
}

fn link_bluetooth_qca(mnt_dir: &Path, target_dir: &Path) -> io::Result<()> {
    let bt_image = mnt_dir.join("bluetooth").join("image");
    if !bt_image.is_dir() {
        return Ok(());
    }
    let qca_dir = target_dir.join("qca");
    fs::create_dir_all(&qca_dir)?;
    for name in sorted_dir_names(&bt_image)? {
        let src = bt_image.join(&name);
        let dst = qca_dir.join(&name);
        link_if_absent(&src, &dst)?;
    }
    Ok(())
}

/// Recursively walks real directories under `dir` (never following directory symlinks)
/// and creates sibling `*.mbn` symlinks for any `*.mdt` files or symlinks.
fn create_mbn_symlinks(dir: &Path) -> io::Result<()> {
    let mut subdirs = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let name = entry.file_name();
        let name_str = name.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("non-UTF-8 entry in {}", dir.display()),
            )
        })?;
        validate_safe_name(name_str)?;

        let path = entry.path();
        if ft.is_dir() {
            subdirs.push(path);
        } else if let Some(stem) = name_str.strip_suffix(".mdt") {
            let mbn_path = dir.join(format!("{stem}.mbn"));
            link_if_absent(&path, &mbn_path)?;
        }
    }
    subdirs.sort();
    for subdir in subdirs {
        create_mbn_symlinks(&subdir)?;
    }
    Ok(())
}

fn run(cfg: &Config) -> io::Result<()> {
    let slot = read_slot_suffix(&cfg.proc_cmdline)?;

    let mnt_dir = cfg.basedir.join("mnt");
    let target_dir = cfg.basedir.join("target");

    if !cfg.no_mount {
        mount_tmpfs(&cfg.basedir)?;
    }
    fs::create_dir_all(&mnt_dir)?;
    fs::create_dir_all(&target_dir)?;

    if !cfg.no_mount {
        mount_firmware_partitions(&cfg.sys_block, &mnt_dir, &slot)?;
    }

    let mut target_names = HashSet::new();
    let mut target_dot_prefixes = HashSet::new();
    for existing in sorted_dir_names(&target_dir)? {
        record_dot_prefixes(&existing, &mut target_dot_prefixes);
        target_names.insert(existing);
    }

    link_extra_path(
        &cfg.param_path,
        &target_dir,
        &mut target_names,
        &mut target_dot_prefixes,
    )?;
    link_partition_images(
        &mnt_dir,
        &target_dir,
        &mut target_names,
        &mut target_dot_prefixes,
    )?;
    link_persist_wlan_nv(&mnt_dir, &target_dir)?;
    link_venus_subdirs(&target_dir)?;
    link_wlan_prima_nv(&target_dir)?;
    link_bluetooth_qca(&mnt_dir, &target_dir)?;
    create_mbn_symlinks(&target_dir)?;

    if let Some(parent) = cfg.param_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&cfg.param_path, target_dir.as_os_str().as_bytes())?;
    Ok(())
}

fn main() -> ExitCode {
    let mut no_mount = false;
    for arg in env::args().skip(1) {
        match arg.as_str() {
            "--no-mount" => no_mount = true,
            "-h" | "--help" => {
                println!("Usage: quack-fw-loader [--no-mount]");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("quack-fw-loader: unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
    }

    let cfg = Config::from_env(no_mount);
    if let Err(err) = run(&cfg) {
        eprintln!("quack-fw-loader: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = env::temp_dir().join(format!(
                "quack-fw-loader-test-{}-{}-{}",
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

    #[test]
    fn full_no_mount_160_blobs_overrides_and_symlinks() {
        let tmp = TempDir::new("full");
        let root = tmp.path();

        let proc_cmdline = root.join("cmdline");
        fs::write(&proc_cmdline, "console=tty0 androidboot.slot_suffix=_a quiet\n").unwrap();

        let basedir = root.join("fw");
        let mnt = basedir.join("mnt");
        let modem_img = mnt.join("modem_a").join("image");
        let apnhlos_img = mnt.join("apnhlos").join("image");
        let bt_img = mnt.join("bluetooth").join("image");
        let persist_dir = mnt.join("persist");
        let extra_dir = root.join("extra-fw");
        let param_path = root.join("sys/module/firmware_class/parameters/path");

        fs::create_dir_all(&modem_img).unwrap();
        fs::create_dir_all(&apnhlos_img).unwrap();
        fs::create_dir_all(&bt_img).unwrap();
        fs::create_dir_all(&persist_dir).unwrap();
        fs::create_dir_all(&extra_dir).unwrap();
        fs::create_dir_all(param_path.parent().unwrap()).unwrap();
        fs::write(&param_path, format!("{}\n", extra_dir.display())).unwrap();

        // Override blob in EXTRA_PATH (must take precedence over partition blob).
        fs::write(extra_dir.join("adsp.mdt"), b"override-adsp-mdt").unwrap();
        fs::write(extra_dir.join("adsp.b00"), b"override-adsp-b00").unwrap();
        fs::write(modem_img.join("adsp.mdt"), b"partition-adsp-mdt").unwrap();
        fs::write(modem_img.join("adsp.b00"), b"partition-adsp-b00").unwrap();
        fs::write(modem_img.join("adsp.b01"), b"partition-adsp-b01").unwrap();

        // Venus blobs in apnhlos partition.
        fs::write(apnhlos_img.join("venus.mdt"), b"venus-mdt").unwrap();
        fs::write(apnhlos_img.join("venus.b00"), b"venus-b00").unwrap();

        // Persist Wi-Fi NV calibration blob.
        fs::write(persist_dir.join("WCNSS_qcom_wlan_nv.bin"), b"wlan-nv").unwrap();

        // Bluetooth QCA firmware blob.
        fs::write(bt_img.join("crnv21.bin"), b"bt-nv").unwrap();

        // Fill up to 160 synthetic partition blobs across modem_a and apnhlos.
        // We already wrote 7 partition blobs above; add 153 more across synthetic firmware groups.
        for idx in 0..153 {
            let group = idx / 4;
            let part = idx % 4;
            let dir = if group % 2 == 0 {
                &modem_img
            } else {
                &apnhlos_img
            };
            let ext = if part == 0 {
                "mdt".to_string()
            } else {
                format!("b{:02}", part - 1)
            };
            fs::write(dir.join(format!("synth{group:02}.{ext}")), b"blob").unwrap();
        }

        let cfg = Config {
            proc_cmdline,
            basedir: basedir.clone(),
            sys_block: root.join("sys-block"),
            param_path: param_path.clone(),
            no_mount: true,
        };
        run(&cfg).unwrap();

        let target = basedir.join("target");

        // 1. EXTRA_PATH override took precedence over partition adsp.*
        assert_eq!(
            fs::read(target.join("adsp.mdt")).unwrap(),
            b"override-adsp-mdt"
        );
        assert_eq!(
            fs::read(target.join("adsp.b00")).unwrap(),
            b"override-adsp-b00"
        );
        assert!(target.join("adsp.b01").symlink_metadata().is_err());

        // 2. All qcom/venus-* symlinks exist and resolve
        assert_eq!(fs::read(target.join("qcom/venus-x/venus.mdt")).unwrap(), b"venus-mdt");
        assert_eq!(fs::read(target.join("qcom/venus-x/venus.b00")).unwrap(), b"venus-b00");
        assert_eq!(fs::read(target.join("qcom/venus-x/venus.mbn")).unwrap(), b"venus-mdt");
        for vdir in VENUS_DIRS {
            let vpath = target.join("qcom").join(vdir);
            assert!(vpath.symlink_metadata().unwrap().file_type().is_symlink());
            assert_eq!(fs::read(vpath.join("venus.mdt")).unwrap(), b"venus-mdt");
            assert_eq!(fs::read(vpath.join("venus.mbn")).unwrap(), b"venus-mdt");
        }

        // 3. wlan/prima/WCNSS_qcom_wlan_nv.bin exists and resolves
        assert_eq!(
            fs::read(target.join("wlan/prima/WCNSS_qcom_wlan_nv.bin")).unwrap(),
            b"wlan-nv"
        );

        // 4. qca/crnv21.bin exists and resolves
        assert_eq!(fs::read(target.join("qca/crnv21.bin")).unwrap(), b"bt-nv");

        // 5. .mdt -> .mbn symlinks exist and resolve
        assert_eq!(fs::read(target.join("venus.mbn")).unwrap(), b"venus-mdt");
        assert_eq!(fs::read(target.join("adsp.mbn")).unwrap(), b"override-adsp-mdt");
        assert_eq!(fs::read(target.join("synth00.mbn")).unwrap(), b"blob");

        // 6. QUACK_FW_PARAM_PATH receives <basedir>/target with no trailing newline
        assert_eq!(
            fs::read_to_string(&param_path).unwrap(),
            target.to_string_lossy()
        );
    }

    #[test]
    fn rejects_path_traversal_and_unsafe_names() {
        for bad in [
            "",
            ".",
            "..",
            "../evil",
            "a/b",
            "foo..bar",
            "bad\0name",
        ] {
            assert!(validate_safe_name(bad).is_err(), "expected rejection for {bad:?}");
        }
        assert!(validate_safe_name("mmcblk0p13").is_ok());
        assert!(validate_safe_name("modem_a").is_ok());
        assert!(validate_safe_name("WCNSS_qcom_wlan_nv.bin").is_ok());

        // Reject unsafe uevent values
        assert!(parse_uevent("DEVNAME=../sda1\nPARTNAME=modem\n").is_err());
        assert!(parse_uevent("DEVNAME=mmcblk0p1\nPARTNAME=../../etc\n").is_err());
        assert!(parse_uevent("DEVNAME=mmcblk0p1\nPARTNAME=modem_a\n").is_ok());

        // Reject unsafe slot suffix in cmdline and unsafe blob filename on disk
        let tmp = TempDir::new("traversal");
        let root = tmp.path();
        let cmdline = root.join("cmdline");
        fs::write(&cmdline, "androidboot.slot_suffix=../bad\n").unwrap();
        let err = read_slot_suffix(&cmdline).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let basedir = root.join("fw");
        let img = basedir.join("mnt/modem/image");
        fs::create_dir_all(&img).unwrap();
        fs::write(img.join("bad..blob.bin"), b"x").unwrap();
        let cfg = Config {
            proc_cmdline: root.join("missing-cmdline"),
            basedir,
            sys_block: root.join("sys-block"),
            param_path: root.join("param"),
            no_mount: true,
        };
        let err = run(&cfg).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn root_mount_ignores_env_overrides_while_non_root_and_no_mount_allow_them() {
        use std::collections::HashMap;

        assert!(!Config::should_allow_env_overrides(false, true));
        assert!(Config::should_allow_env_overrides(true, true));
        assert!(Config::should_allow_env_overrides(false, false));
        assert!(Config::should_allow_env_overrides(true, false));

        let overrides: HashMap<&str, OsString> = [
            ("QUACK_FW_PROC_CMDLINE", OsString::from("/tmp/fake-cmdline")),
            ("QUACK_FW_BASEDIR", OsString::from("/tmp/fake-fw")),
            ("QUACK_FW_SYS_BLOCK", OsString::from("/tmp/fake-block")),
            ("QUACK_FW_PARAM_PATH", OsString::from("/tmp/fake-param")),
        ]
        .into_iter()
        .collect();
        let lookup = |k: &str| overrides.get(k).cloned();

        // Root + normal mount: must ignore all overrides and use hardcoded defaults.
        let root_cfg = Config::resolve_paths(
            false,
            Config::should_allow_env_overrides(false, true),
            lookup,
        );
        assert_eq!(root_cfg.proc_cmdline, Path::new(DEFAULT_PROC_CMDLINE));
        assert_eq!(root_cfg.basedir, Path::new(DEFAULT_BASEDIR));
        assert_eq!(root_cfg.sys_block, Path::new(DEFAULT_SYS_BLOCK));
        assert_eq!(root_cfg.param_path, Path::new(DEFAULT_PARAM_PATH));
        assert!(!root_cfg.no_mount);

        // Root + --no-mount OR non-root: overrides remain active for offline simulation/tests.
        for (no_mount, is_root) in [(true, true), (false, false), (true, false)] {
            let cfg = Config::resolve_paths(
                no_mount,
                Config::should_allow_env_overrides(no_mount, is_root),
                lookup,
            );
            assert_eq!(cfg.proc_cmdline, Path::new("/tmp/fake-cmdline"));
            assert_eq!(cfg.basedir, Path::new("/tmp/fake-fw"));
            assert_eq!(cfg.sys_block, Path::new("/tmp/fake-block"));
            assert_eq!(cfg.param_path, Path::new("/tmp/fake-param"));
            assert_eq!(cfg.no_mount, no_mount);
        }
    }
}
