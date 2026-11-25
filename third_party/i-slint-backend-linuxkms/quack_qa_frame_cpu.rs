// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! QA-only CPU samples from the KMS renderer's successful render/present submissions.
//! Thread CPU time excludes time blocked waiting for EGL or a DRM page flip.

use std::cell::Cell;

use nix::time::{ClockId, clock_gettime};

use crate::display::RenderingRotation;

#[derive(Clone, Copy, Default)]
pub struct FrameCpuStats {
    pub submitted_frames: u64,
    pub submitted_rotation: Option<u16>,
    pub measured_frames: u64,
    pub clock_failures: u64,
    pub max_cpu_ns: u64,
    sampling: bool,
}

thread_local! {
    static STATS: Cell<FrameCpuStats> = Cell::new(FrameCpuStats::default());
}

pub fn snapshot() -> FrameCpuStats {
    STATS.get()
}

pub fn begin_sample() {
    let mut stats = snapshot();
    stats.measured_frames = 0;
    stats.max_cpu_ns = 0;
    stats.clock_failures = 0;
    stats.sampling = true;
    STATS.set(stats);
}

pub fn end_sample() -> FrameCpuStats {
    let mut stats = snapshot();
    stats.sampling = false;
    STATS.set(stats);
    stats
}

fn thread_cpu_ns() -> Option<u64> {
    let ts = clock_gettime(ClockId::CLOCK_THREAD_CPUTIME_ID).ok()?;
    Some(ts.tv_sec() as u64 * 1_000_000_000 + ts.tv_nsec() as u64)
}

pub(crate) fn start_frame() -> Option<u64> {
    if snapshot().sampling { thread_cpu_ns() } else { None }
}

pub(crate) fn end_frame(started: Option<u64>, rotation: RenderingRotation) {
    let mut stats = snapshot();
    stats.submitted_frames += 1;
    stats.submitted_rotation = Some(rotation.degrees() as u16);
    if stats.sampling {
        match started.and_then(|start| thread_cpu_ns()?.checked_sub(start)) {
            Some(cpu_ns) => {
                stats.measured_frames += 1;
                stats.max_cpu_ns = stats.max_cpu_ns.max(cpu_ns);
            }
            None => stats.clock_failures += 1,
        }
    }
    STATS.set(stats);
}
