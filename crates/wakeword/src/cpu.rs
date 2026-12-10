// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! CPU time metering for wake detectors: single-thread `CLOCK_THREAD_CPUTIME_ID` plus
//! Linux `/proc/self/task/*/stat` multi-thread pool attribution (e.g., `wake-whisper` +
//! its ONNX Runtime intra-op worker pool threads).

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Minimum interval between `/proc/self/task` scans from external observer threads (`stats()`).
/// Keeps per-frame wake-manager `stats()` calls O(1) without scanning `/proc` 100×/s when idle.
const EXTERNAL_PROC_SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

/// CPU seconds used by the calling thread so far (`CLOCK_THREAD_CPUTIME_ID`, a vDSO call).
pub fn thread_cpu_seconds() -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime only writes into the struct we pass.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    if rc != 0 {
        return 0.0;
    }
    ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9
}

/// Returns the calling thread's kernel TID on Linux (or `0` on non-Linux).
pub fn current_tid() -> u32 {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `SYS_gettid` takes no arguments and always returns the caller's positive TID.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) };
        u32::try_from(tid).unwrap_or(0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// Parses `utime + stime` ticks (fields 14 and 15) from one Linux `/proc/<pid>/task/<tid>/stat`
/// line, handling arbitrary `comm` names containing spaces or parentheses.
pub(crate) fn parse_proc_stat_cpu_ticks(stat: &str) -> Option<u64> {
    let rparen = stat.rfind(')')?;
    let rest = stat.get(rparen + 1..)?.trim_start();
    // After `") "`, tokens start at field 3 (`state`), so field 14 (`utime`) is index 11
    // and field 15 (`stime`) is index 12.
    let mut iter = rest.split_ascii_whitespace();
    let utime: u64 = iter.nth(11)?.parse().ok()?;
    let stime: u64 = iter.next()?.parse().ok()?;
    Some(utime.saturating_add(stime))
}

#[cfg(target_os = "linux")]
fn proc_clk_tck() -> f64 {
    // SAFETY: `sysconf(_SC_CLK_TCK)` is thread-safe and returns ticks per second.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if hz > 0 { hz as f64 } else { 100.0 }
}

/// Samples cumulative CPU seconds per TID for all live threads in this process whose Linux
/// `/proc/self/task/<tid>/comm` exactly matches `target_comm`, excluding `exclude_tid` (when non-zero).
///
/// Returns `None` on non-Linux platforms or when `/proc/self/task` is unavailable.
#[cfg(target_os = "linux")]
pub fn named_other_threads_cpu_seconds(target_comm: &str, exclude_tid: u32) -> Option<Vec<(u32, f64)>> {
    let entries = std::fs::read_dir("/proc/self/task").ok()?;
    let hz = proc_clk_tck();
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(tid_str) = fname.to_str() else {
            continue;
        };
        let Ok(tid) = tid_str.parse::<u32>() else {
            continue;
        };
        if exclude_tid != 0 && tid == exclude_tid {
            continue;
        }
        let dir = entry.path();
        let Ok(comm) = std::fs::read_to_string(dir.join("comm")) else {
            continue;
        };
        if comm.trim_end_matches(&['\n', '\r'][..]) != target_comm {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(dir.join("stat")) else {
            continue;
        };
        if let Some(ticks) = parse_proc_stat_cpu_ticks(&stat) {
            out.push((tid, ticks as f64 / hz));
        }
    }
    Some(out)
}

#[cfg(not(target_os = "linux"))]
pub fn named_other_threads_cpu_seconds(
    _target_comm: &str,
    _exclude_tid: u32,
) -> Option<Vec<(u32, f64)>> {
    None
}

/// Monotonic multi-thread CPU meter combining high-resolution `CLOCK_THREAD_CPUTIME_ID` for a
/// named coordinator thread (e.g., `wake-whisper`) with Linux `/proc/self/task/*/stat` deltas for
/// every sibling worker-pool thread sharing its `comm` name (e.g., ORT intra-op threads spawned
/// inside `wake-whisper`).
pub struct PoolCpuMeter {
    target_comm: &'static str,
    worker_tid: u32,
    last_worker_cpu_s: f64,
    seen_pool_tids: HashMap<u32, f64>,
    worker_cpu_s: f64,
    pool_cpu_s: f64,
    last_pool_sample_at: Option<Instant>,
}

impl PoolCpuMeter {
    pub fn new(target_comm: &'static str) -> Self {
        Self {
            target_comm,
            worker_tid: 0,
            last_worker_cpu_s: 0.0,
            seen_pool_tids: HashMap::new(),
            worker_cpu_s: 0.0,
            pool_cpu_s: 0.0,
            last_pool_sample_at: None,
        }
    }

    /// Binds this meter to the calling worker thread (call once before spawning the ORT pool so
    /// all newly created pool threads start accumulating from 0.0 s).
    pub fn bind_worker_thread(&mut self) {
        self.worker_tid = current_tid();
        self.last_worker_cpu_s = thread_cpu_seconds();
        self.seen_pool_tids.clear();
        if let Some(existing) = named_other_threads_cpu_seconds(self.target_comm, self.worker_tid) {
            for (tid, cpu_s) in existing {
                self.seen_pool_tids.insert(tid, cpu_s);
            }
        }
        self.last_pool_sample_at = Some(Instant::now());
    }

    fn sample_pool_delta(&mut self) -> f64 {
        self.last_pool_sample_at = Some(Instant::now());
        let Some(live) = named_other_threads_cpu_seconds(self.target_comm, self.worker_tid) else {
            return 0.0;
        };
        let mut delta = 0.0;
        let mut next_seen = HashMap::with_capacity(live.len());
        for (tid, cpu_s) in live {
            let prev = self.seen_pool_tids.get(&tid).copied().unwrap_or(0.0);
            if cpu_s > prev {
                delta += cpu_s - prev;
            }
            next_seen.insert(tid, cpu_s);
        }
        self.seen_pool_tids = next_seen;
        self.pool_cpu_s += delta;
        delta
    }

    /// Samples both the calling worker thread (`CLOCK_THREAD_CPUTIME_ID`) and all sibling pool
    /// threads, returning `(delta_worker_s, delta_pool_s)`.
    pub fn sample_from_worker(&mut self) -> (f64, f64) {
        let now_worker = thread_cpu_seconds();
        let delta_worker = (now_worker - self.last_worker_cpu_s).max(0.0);
        self.last_worker_cpu_s = now_worker;
        self.worker_cpu_s += delta_worker;
        let delta_pool = self.sample_pool_delta();
        (delta_worker, delta_pool)
    }

    /// Samples sibling pool threads from an external observer thread (rate-limited to at most once
    /// per [`EXTERNAL_PROC_SAMPLE_INTERVAL`] so per-frame `stats()` queries never scan `/proc`
    /// 100×/s while idle) and returns cumulative total CPU seconds (`worker_cpu_s + pool_cpu_s`).
    pub fn sample_external_total_s(&mut self) -> f64 {
        let due = self
            .last_pool_sample_at
            .is_none_or(|t| t.elapsed() >= EXTERNAL_PROC_SAMPLE_INTERVAL);
        if due {
            let _ = self.sample_pool_delta();
        }
        self.total_cpu_s()
    }

    #[cfg(test)]
    pub fn worker_cpu_s(&self) -> f64 {
        self.worker_cpu_s
    }

    #[cfg(test)]
    pub fn pool_cpu_s(&self) -> f64 {
        self.pool_cpu_s
    }

    pub fn total_cpu_s(&self) -> f64 {
        self.worker_cpu_s + self.pool_cpu_s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_cpu_ticks_with_spaces_and_parens() {
        let line = "4210 (wake (1) whisper) S 1 4200 4200 0 -1 4194368 12 0 0 0 135 25 0 0 20 0 4 0 12345 0 0";
        assert_eq!(parse_proc_stat_cpu_ticks(line), Some(160));
        let simple = "31 (wake-whisper) R 1 31 31 0 -1 0 0 0 0 0 70 15 0 0 20 0 4 0 100";
        assert_eq!(parse_proc_stat_cpu_ticks(simple), Some(85));
        assert_eq!(parse_proc_stat_cpu_ticks("malformed line"), None);
    }

    #[test]
    fn pool_cpu_meter_attributes_named_sibling_threads() {
        const NAME: &str = "quack-cpu-test";
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();

        let worker = std::thread::Builder::new()
            .name(NAME.into())
            .spawn(move || {
                let mut meter = PoolCpuMeter::new(NAME);
                meter.bind_worker_thread();

                // Spawn a sibling thread with the same `comm` (mirroring ORT intra-op threads
                // inheriting `wake-whisper` on Linux) and burn ~80 ms of CPU on it.
                let sibling = std::thread::Builder::new()
                    .name(NAME.into())
                    .spawn(move || {
                        let start = std::time::Instant::now();
                        let mut acc = 0u64;
                        while start.elapsed() < std::time::Duration::from_millis(80) {
                            for i in 0..10_000u64 {
                                acc = acc.wrapping_mul(6364136223846793005).wrapping_add(i);
                            }
                            std::hint::black_box(acc);
                        }
                        let _ = ready_tx.send(());
                        let _ = done_rx.recv();
                    })
                    .unwrap();

                ready_rx.recv().unwrap();
                let (_dw, dp) = meter.sample_from_worker();
                let total = meter.total_cpu_s();
                let pool = meter.pool_cpu_s();
                let _ = done_tx.send(());
                sibling.join().unwrap();
                (dp, pool, total)
            })
            .unwrap();

        let (dp, pool, total) = worker.join().unwrap();
        #[cfg(target_os = "linux")]
        {
            assert!(
                pool >= 0.02 && dp >= 0.02,
                "expected PoolCpuMeter to capture sibling thread CPU on Linux, got dp={dp:.4}s pool={pool:.4}s total={total:.4}s"
            );
            assert!(total >= pool);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (dp, pool, total);
        }
    }

    #[test]
    fn external_total_sample_is_rate_limited_inside_interval() {
        let mut meter = PoolCpuMeter::new("quack-cpu-ratelimit-test");
        meter.bind_worker_thread();
        let first_ts = meter.last_pool_sample_at.expect("bind sets timestamp");
        let _ = meter.sample_external_total_s();
        assert_eq!(
            meter.last_pool_sample_at,
            Some(first_ts),
            "immediate external stats poll must reuse cached timestamp without rescanning /proc"
        );
        meter.last_pool_sample_at = Some(first_ts - EXTERNAL_PROC_SAMPLE_INTERVAL - Duration::from_millis(10));
        let _ = meter.sample_external_total_s();
        assert!(
            meter.last_pool_sample_at.unwrap() > first_ts - EXTERNAL_PROC_SAMPLE_INTERVAL,
            "external stats poll after interval must refresh sample timestamp"
        );
    }
}
