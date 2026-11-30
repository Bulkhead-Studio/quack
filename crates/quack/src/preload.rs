// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Low-priority background page-cache pre-warming via `posix_fadvise(POSIX_FADV_WILLNEED)`.
//!
//! Warms `/proc/self/exe` (and optional asset files) off the Slint UI thread so cold flash
//! page faults do not stall interactive transitions after boot.

use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

/// Maximum bytes requested per file during background page-cache pre-warming (64 MiB).
pub const MAX_PRELOAD_BYTES: u64 = 64 * 1024 * 1024;

/// Advises the kernel page cache (`POSIX_FADV_WILLNEED`) for up to `max_bytes` of `path`.
/// Returns the byte count advised.
pub fn advise_willneed_path(path: &Path, max_bytes: u64) -> std::io::Result<u64> {
    let file = std::fs::File::open(path)?;
    let file_len = file.metadata()?.len();
    let len = file_len.min(max_bytes);
    if len == 0 {
        return Ok(0);
    }
    #[cfg(target_os = "linux")]
    {
        let bounded = len.min(libc::off_t::MAX as u64) as libc::off_t;
        // SAFETY: `file.as_raw_fd()` is an open readable file descriptor for the call's lifetime.
        let rc = unsafe {
            libc::posix_fadvise(file.as_raw_fd(), 0, bounded, libc::POSIX_FADV_WILLNEED)
        };
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc));
        }
        return Ok(bounded as u64);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = file.as_raw_fd();
        Ok(len)
    }
}

/// Spawns a low-priority `"quack-preload"` background thread to warm `/proc/self/exe`
/// (capped at [`MAX_PRELOAD_BYTES`]) in the kernel page cache.
pub fn spawn_self_preload() {
    spawn_preload_paths(Vec::new());
}

/// Spawns a low-priority `"quack-preload"` background thread to warm `/proc/self/exe` and
/// `extra_paths` in the kernel page cache.
pub fn spawn_preload_paths(extra_paths: Vec<PathBuf>) {
    if let Err(err) = std::thread::Builder::new()
        .name("quack-preload".into())
        .spawn(move || {
            #[cfg(target_os = "linux")]
            // SAFETY: PRIO_PROCESS with who=0 lowers only this thread's nice priority on Linux.
            unsafe {
                let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 10);
            }
            if let Err(err) = advise_willneed_path(Path::new("/proc/self/exe"), MAX_PRELOAD_BYTES) {
                log::debug!("preload: /proc/self/exe skipped: {err}");
            }
            for path in extra_paths {
                if let Err(err) = advise_willneed_path(&path, MAX_PRELOAD_BYTES) {
                    log::debug!("preload: {} skipped: {err}", path.display());
                }
            }
        })
    {
        log::debug!("preload: failed to spawn quack-preload thread: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advise_willneed_succeeds_and_respects_max_bytes() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "quack-preload-test-{}-{nanos}.bin",
            std::process::id()
        ));
        let payload = vec![0x5Au8; 4096];
        std::fs::write(&path, &payload).unwrap();

        let capped = advise_willneed_path(&path, 512).unwrap();
        assert_eq!(capped, 512);

        let full = advise_willneed_path(&path, MAX_PRELOAD_BYTES).unwrap();
        assert_eq!(full, 4096);

        let _ = std::fs::remove_file(&path);
    }
}
