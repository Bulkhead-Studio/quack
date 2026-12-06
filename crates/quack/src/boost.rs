// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Zero-UI-blocking, board-agnostic CPU/GPU interactive governor booster.
//!
//! Discovers writable cpufreq (`policy*/scaling_governor`) and GPU devfreq (`*/governor`)
//! sysfs nodes on a dedicated `"quack-boost"` background thread, temporarily snaps them to
//! `"performance"` during active touch/wake/orientation bursts, and restores each node's
//! original governor on deadline expiry, sleep (`release_for_sleep`), or drop.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const DEFAULT_CPUFREQ_ROOT: &str = "/sys/devices/system/cpu/cpufreq";
const DEFAULT_DEVFREQ_ROOT: &str = "/sys/class/devfreq";
const GPU_DEVFREQ_MARKERS: [&str; 6] = ["gpu", "kgsl", "1c00000", "panfrost", "mali", "adreno"];

#[derive(Debug)]
struct GovernorTarget {
    path: PathBuf,
    saved_on_boost: Option<String>,
}

struct BoosterState {
    epoch: Instant,
    /// Monotonic deadline in nanoseconds since `epoch`. `0` means idle / sleep-released.
    boost_until_ns: AtomicU64,
    boosted: AtomicBool,
    disabled: AtomicBool,
    shutdown: AtomicBool,
    target_count: AtomicUsize,
    /// Only locked around `Condvar::wait` / `wait_timeout` and `notify_one` — never during sysfs I/O.
    wake_lock: Mutex<()>,
    cvar: Condvar,
}

impl BoosterState {
    fn now_ns(&self) -> u64 {
        let ns = self.epoch.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        ns.max(1)
    }
}

struct BoosterInner {
    state: Arc<BoosterState>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for BoosterInner {
    fn drop(&mut self) {
        self.state.shutdown.store(true, Ordering::SeqCst);
        {
            let _g = self
                .state
                .wake_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.state.cvar.notify_one();
        }
        if let Some(handle) = self
            .worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

/// Cheaply cloneable handle to the background CPU/GPU interactive governor booster.
#[derive(Clone)]
pub struct InteractiveBooster {
    inner: Arc<BoosterInner>,
}

impl InteractiveBooster {
    /// Starts the background `"quack-boost"` worker for standard Linux sysfs governor paths.
    /// Becomes an O(1) no-op if no writable governors exist (e.g. desktop or simulator).
    pub fn new_system() -> Self {
        Self::with_roots(
            PathBuf::from(DEFAULT_CPUFREQ_ROOT),
            PathBuf::from(DEFAULT_DEVFREQ_ROOT),
        )
    }

    /// Starts the background `"quack-boost"` worker against custom sysfs roots (for testing).
    pub fn with_roots(cpufreq_root: PathBuf, devfreq_root: PathBuf) -> Self {
        let state = Arc::new(BoosterState {
            epoch: Instant::now(),
            boost_until_ns: AtomicU64::new(0),
            boosted: AtomicBool::new(false),
            disabled: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            target_count: AtomicUsize::new(0),
            wake_lock: Mutex::new(()),
            cvar: Condvar::new(),
        });
        let worker_state = Arc::clone(&state);
        let worker = match std::thread::Builder::new()
            .name("quack-boost".into())
            .spawn(move || boost_worker(worker_state, &cpufreq_root, &devfreq_root))
        {
            Ok(h) => Some(h),
            Err(err) => {
                log::warn!("boost: failed to spawn quack-boost thread: {err}");
                state.disabled.store(true, Ordering::Relaxed);
                None
            }
        };
        Self {
            inner: Arc::new(BoosterInner {
                state,
                worker: Mutex::new(worker),
            }),
        }
    }

    /// Extends the interactive boost deadline non-blockingly (< 5 µs on the UI thread).
    pub fn pulse(&self, duration: Duration) {
        if duration.is_zero() || self.inner.state.disabled.load(Ordering::Relaxed) {
            return;
        }
        let now_ns = self.inner.state.now_ns();
        let add_ns = duration.as_nanos().min(u64::MAX as u128) as u64;
        let target_ns = now_ns.saturating_add(add_ns).max(1);
        let prev = self
            .inner
            .state
            .boost_until_ns
            .fetch_max(target_ns, Ordering::SeqCst);
        // Only wake the worker when transitioning out of idle/sleep or near expiry; while already
        // boosted, the worker re-reads `boost_until_ns` when its current timeout expires.
        if prev <= now_ns.saturating_add(5_000_000) {
            if let Ok(_g) = self.inner.state.wake_lock.try_lock() {
                self.inner.state.cvar.notify_one();
            } else {
                let _g = self
                    .inner
                    .state
                    .wake_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                self.inner.state.cvar.notify_one();
            }
        }
    }

    /// Immediately cancels any active boost and asks the worker to restore original governors.
    pub fn release_for_sleep(&self) {
        if self.inner.state.disabled.load(Ordering::Relaxed) {
            return;
        }
        self.inner.state.boost_until_ns.store(0, Ordering::SeqCst);
        let _g = self
            .inner
            .state
            .wake_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.inner.state.cvar.notify_one();
    }

    /// Returns `true` while governors are currently snapped to `"performance"`.
    pub fn is_boosted(&self) -> bool {
        self.inner.state.boosted.load(Ordering::Acquire)
    }

    /// Number of writable governor targets discovered by `"quack-boost"`.
    pub fn target_count(&self) -> usize {
        self.inner.state.target_count.load(Ordering::Acquire)
    }
}

fn is_writable_governor(path: &Path) -> bool {
    path.is_file()
        && OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .is_ok()
}

fn supports_performance_governor(dir: &Path, available_file: &str) -> bool {
    let Ok(available) = std::fs::read_to_string(dir.join(available_file)) else {
        // Sysfs test fixtures or kernels omitting availability lists still allow probing.
        return true;
    };
    available.split_whitespace().any(|gov| gov == "performance")
}

fn discover_governors(cpufreq_root: &Path, devfreq_root: &Path) -> Vec<GovernorTarget> {
    let mut paths = Vec::new();
    if let Ok(entries) = std::fs::read_dir(cpufreq_root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with("policy")
                && supports_performance_governor(&entry.path(), "scaling_available_governors")
            {
                let gov = entry.path().join("scaling_governor");
                if is_writable_governor(&gov) {
                    paths.push(gov);
                }
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(devfreq_root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let lower = name.to_string_lossy().to_ascii_lowercase();
            if GPU_DEVFREQ_MARKERS.iter().any(|m| lower.contains(m))
                && supports_performance_governor(&entry.path(), "available_governors")
            {
                let gov = entry.path().join("governor");
                if is_writable_governor(&gov) {
                    paths.push(gov);
                }
            }
        }
    }
    paths.sort();
    paths
        .into_iter()
        .map(|path| GovernorTarget {
            path,
            saved_on_boost: None,
        })
        .collect()
}

fn engage_boost(targets: &mut [GovernorTarget]) {
    for target in targets {
        let Ok(raw) = std::fs::read_to_string(&target.path) else {
            continue;
        };
        let current = raw.trim();
        if current.is_empty() || current == "performance" {
            // Leave already-performance governors untouched so restore never clobbers them.
            target.saved_on_boost = None;
            continue;
        }
        if let Err(err) = std::fs::write(&target.path, "performance\n") {
            log::debug!("boost: write performance to {}: {err}", target.path.display());
            target.saved_on_boost = None;
        } else {
            target.saved_on_boost = Some(current.to_string());
        }
    }
}

fn restore_governors(targets: &mut [GovernorTarget]) {
    for target in targets {
        if let Some(orig) = target.saved_on_boost.take() {
            if let Err(err) = std::fs::write(&target.path, format!("{orig}\n")) {
                log::debug!(
                    "boost: restore {} on {}: {err}",
                    orig,
                    target.path.display()
                );
            }
        }
    }
}

fn boost_worker(state: Arc<BoosterState>, cpufreq_root: &Path, devfreq_root: &Path) {
    let mut targets = discover_governors(cpufreq_root, devfreq_root);
    state.target_count.store(targets.len(), Ordering::Release);
    if targets.is_empty() {
        state.disabled.store(true, Ordering::Release);
        log::debug!("boost: no writable cpufreq/devfreq governors; booster inactive");
        return;
    }
    log::info!(
        "boost: managing {} writable governor target(s)",
        targets.len()
    );

    let mut boosted = false;
    loop {
        let shutdown = state.shutdown.load(Ordering::SeqCst);
        let now_ns = state.now_ns();
        let deadline_ns = state.boost_until_ns.load(Ordering::SeqCst);
        let want_boost = !shutdown && deadline_ns > now_ns;

        if want_boost && !boosted {
            engage_boost(&mut targets);
            boosted = true;
            state.boosted.store(true, Ordering::Release);
        } else if !want_boost && boosted {
            restore_governors(&mut targets);
            boosted = false;
            state.boosted.store(false, Ordering::Release);
        }

        if shutdown {
            break;
        }

        // Re-check before parking so a concurrent `pulse` or `release_for_sleep` is never missed.
        let mut guard = state.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.shutdown.load(Ordering::SeqCst) {
            continue;
        }
        let now_ns = state.now_ns();
        let deadline_ns = state.boost_until_ns.load(Ordering::SeqCst);
        if boosted {
            if deadline_ns <= now_ns {
                continue;
            }
            let rem = Duration::from_nanos(deadline_ns - now_ns);
            let (g, _) = state
                .cvar
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        } else {
            if deadline_ns > now_ns {
                continue;
            }
            guard = state.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        drop(guard);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_fake_sysfs(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "quack-boost-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let cpufreq = root.join("cpufreq");
        let devfreq = root.join("devfreq");
        std::fs::create_dir_all(cpufreq.join("policy0")).unwrap();
        std::fs::create_dir_all(cpufreq.join("policy4")).unwrap();
        std::fs::create_dir_all(devfreq.join("1c00000.qcom,kgsl-3d0")).unwrap();
        std::fs::create_dir_all(devfreq.join("soc:qcom,cpubw")).unwrap();

        std::fs::write(cpufreq.join("policy0/scaling_governor"), "schedutil\n").unwrap();
        std::fs::write(cpufreq.join("policy4/scaling_governor"), "schedutil\n").unwrap();
        std::fs::write(
            devfreq.join("1c00000.qcom,kgsl-3d0/governor"),
            "msm-adreno-tz\n",
        )
        .unwrap();
        std::fs::write(devfreq.join("soc:qcom,cpubw/governor"), "bw_hwmon\n").unwrap();
        (root, cpufreq, devfreq)
    }

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        pred()
    }

    #[test]
    fn pulse_boosts_cpu_and_gpu_and_auto_restores() {
        let (root, cpufreq, devfreq) = make_fake_sysfs("auto-restore");
        let cpu0 = cpufreq.join("policy0/scaling_governor");
        let cpu4 = cpufreq.join("policy4/scaling_governor");
        let gpu = devfreq.join("1c00000.qcom,kgsl-3d0/governor");
        let non_gpu = devfreq.join("soc:qcom,cpubw/governor");

        let booster = InteractiveBooster::with_roots(cpufreq, devfreq);
        assert!(wait_until(Duration::from_secs(2), || booster.target_count() == 3));

        booster.pulse(Duration::from_millis(90));
        assert!(wait_until(Duration::from_secs(2), || {
            booster.is_boosted()
                && std::fs::read_to_string(&cpu0).unwrap().trim() == "performance"
                && std::fs::read_to_string(&cpu4).unwrap().trim() == "performance"
                && std::fs::read_to_string(&gpu).unwrap().trim() == "performance"
        }));
        // Non-GPU devfreq node must remain untouched.
        assert_eq!(std::fs::read_to_string(&non_gpu).unwrap().trim(), "bw_hwmon");

        // Wait for auto-restore once deadline expires.
        assert!(wait_until(Duration::from_secs(2), || {
            !booster.is_boosted()
                && std::fs::read_to_string(&cpu0).unwrap().trim() == "schedutil"
                && std::fs::read_to_string(&cpu4).unwrap().trim() == "schedutil"
                && std::fs::read_to_string(&gpu).unwrap().trim() == "msm-adreno-tz"
        }));

        drop(booster);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn release_for_sleep_restores_immediately() {
        let (root, cpufreq, devfreq) = make_fake_sysfs("sleep-release");
        let cpu0 = cpufreq.join("policy0/scaling_governor");
        let gpu = devfreq.join("1c00000.qcom,kgsl-3d0/governor");

        let booster = InteractiveBooster::with_roots(cpufreq, devfreq);
        assert!(wait_until(Duration::from_secs(2), || booster.target_count() == 3));

        booster.pulse(Duration::from_secs(10));
        assert!(wait_until(Duration::from_secs(2), || {
            booster.is_boosted()
                && std::fs::read_to_string(&cpu0).unwrap().trim() == "performance"
                && std::fs::read_to_string(&gpu).unwrap().trim() == "performance"
        }));

        let start = Instant::now();
        booster.release_for_sleep();
        assert!(wait_until(Duration::from_millis(500), || {
            !booster.is_boosted()
                && std::fs::read_to_string(&cpu0).unwrap().trim() == "schedutil"
                && std::fs::read_to_string(&gpu).unwrap().trim() == "msm-adreno-tz"
        }));
        assert!(start.elapsed() < Duration::from_millis(500));

        drop(booster);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn already_performance_is_not_clobbered() {
        let (root, cpufreq, devfreq) = make_fake_sysfs("already-perf");
        let cpu0 = cpufreq.join("policy0/scaling_governor");
        let gpu = devfreq.join("1c00000.qcom,kgsl-3d0/governor");
        std::fs::write(&gpu, "performance\n").unwrap();

        let booster = InteractiveBooster::with_roots(cpufreq, devfreq);
        assert!(wait_until(Duration::from_secs(2), || booster.target_count() == 3));

        booster.pulse(Duration::from_millis(80));
        assert!(wait_until(Duration::from_secs(2), || {
            booster.is_boosted() && std::fs::read_to_string(&cpu0).unwrap().trim() == "performance"
        }));
        assert_eq!(std::fs::read_to_string(&gpu).unwrap().trim(), "performance");

        booster.release_for_sleep();
        assert!(wait_until(Duration::from_secs(2), || {
            !booster.is_boosted() && std::fs::read_to_string(&cpu0).unwrap().trim() == "schedutil"
        }));
        assert_eq!(std::fs::read_to_string(&gpu).unwrap().trim(), "performance");

        drop(booster);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pulse_is_non_blocking_under_1ms() {
        let (root, cpufreq, devfreq) = make_fake_sysfs("non-blocking");
        let booster = InteractiveBooster::with_roots(cpufreq, devfreq);
        assert!(wait_until(Duration::from_secs(2), || booster.target_count() == 3));

        let t0 = Instant::now();
        for _ in 0..200 {
            booster.pulse(Duration::from_millis(2500));
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(1),
            "200 pulse() calls took {elapsed:?}, expected < 1ms"
        );

        booster.release_for_sleep();
        drop(booster);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn skips_governors_without_performance_mode() {
        let (root, cpufreq, devfreq) = make_fake_sysfs("avail-filter");
        std::fs::write(
            cpufreq.join("policy0/scaling_available_governors"),
            "schedutil performance\n",
        )
        .unwrap();
        std::fs::write(
            cpufreq.join("policy4/scaling_available_governors"),
            "powersave schedutil\n",
        )
        .unwrap();
        std::fs::write(
            devfreq.join("1c00000.qcom,kgsl-3d0/available_governors"),
            "simple_ondemand\n",
        )
        .unwrap();

        let cpu0 = cpufreq.join("policy0/scaling_governor");
        let cpu4 = cpufreq.join("policy4/scaling_governor");
        let gpu = devfreq.join("1c00000.qcom,kgsl-3d0/governor");

        let booster = InteractiveBooster::with_roots(cpufreq, devfreq);
        assert!(wait_until(Duration::from_secs(2), || booster.target_count() == 1));

        booster.pulse(Duration::from_millis(200));
        assert!(wait_until(Duration::from_secs(2), || {
            booster.is_boosted() && std::fs::read_to_string(&cpu0).unwrap().trim() == "performance"
        }));
        assert_eq!(std::fs::read_to_string(&cpu4).unwrap().trim(), "schedutil");
        assert_eq!(std::fs::read_to_string(&gpu).unwrap().trim(), "msm-adreno-tz");

        booster.release_for_sleep();
        drop(booster);
        let _ = std::fs::remove_dir_all(&root);
    }
}
