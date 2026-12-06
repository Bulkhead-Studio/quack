// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! QA-only CPU samples from the KMS renderer's successful render/present submissions.
//! Thread CPU time excludes time blocked waiting for EGL or a DRM page flip.

use std::cell::Cell;
use std::time::Instant;

use nix::time::{ClockId, clock_gettime};

use crate::display::RenderingRotation;

#[cfg(feature = "quack-qa-render-detail")]
pub use femtovg::quack_qa_render::{COUNTERS as RENDER_COUNTERS, SPANS as RENDER_SPANS};
#[cfg(feature = "quack-qa-render-detail")]
use femtovg::quack_qa_render::{self as render_qa, RenderSample};

#[cfg(feature = "quack-qa-render-detail")]
#[derive(Clone, Copy, Default)]
pub struct FrameProcDelta {
    pub wall_ns: u64,
    pub wall_by_phase_ns: [u64; PHASE_NAMES.len()],
    pub cpu_freq_start_khz: Option<u32>,
    pub cpu_freq_end_khz: Option<u32>,
    pub gpu_freq_start_hz: Option<u64>,
    pub gpu_freq_end_hz: Option<u64>,
    pub minflt: u64,
    pub majflt: u64,
    pub utime_ticks: u64,
    pub stime_ticks: u64,
    pub sched_run_ns: u64,
    pub sched_wait_ns: u64,
    pub sched_slices: u64,
}

#[cfg(feature = "quack-qa-render-detail")]
#[derive(Clone, Copy, Default)]
struct ProcSnapshot {
    cpu_freq_khz: Option<u32>,
    gpu_freq_hz: Option<u64>,
    minflt: u64,
    majflt: u64,
    utime_ticks: u64,
    stime_ticks: u64,
    sched_run_ns: u64,
    sched_wait_ns: u64,
    sched_slices: u64,
}

#[cfg(feature = "quack-qa-render-detail")]
fn parse_proc_stat(raw: &str) -> (u64, u64, u64, u64) {
    let Some(tail_start) = raw.rfind(')') else {
        return (0, 0, 0, 0);
    };
    let tail: Vec<&str> = raw[tail_start + 1..].split_whitespace().collect();
    let parse_at = |idx: usize| -> u64 {
        tail.get(idx).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0)
    };
    // After ") ", field index 7 is minflt, 9 is majflt, 11 is utime, 12 is stime.
    (parse_at(7), parse_at(9), parse_at(11), parse_at(12))
}

#[cfg(feature = "quack-qa-render-detail")]
fn parse_proc_schedstat(raw: &str) -> (u64, u64, u64) {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    let parse_at = |idx: usize| -> u64 {
        parts.get(idx).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0)
    };
    (parse_at(0), parse_at(1), parse_at(2))
}

#[cfg(feature = "quack-qa-render-detail")]
fn read_proc_snapshot() -> ProcSnapshot {
    let cpu_freq_khz = std::fs::read_to_string("/sys/devices/system/cpu/cpufreq/policy0/scaling_cur_freq")
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());
    let gpu_freq_hz = std::fs::read_to_string("/sys/class/devfreq/1c00000.gpu/cur_freq")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    let (minflt, majflt, utime_ticks, stime_ticks) = std::fs::read_to_string("/proc/thread-self/stat")
        .map(|s| parse_proc_stat(&s))
        .unwrap_or((0, 0, 0, 0));
    let (sched_run_ns, sched_wait_ns, sched_slices) = std::fs::read_to_string("/proc/thread-self/schedstat")
        .map(|s| parse_proc_schedstat(&s))
        .unwrap_or((0, 0, 0));
    ProcSnapshot {
        cpu_freq_khz,
        gpu_freq_hz,
        minflt,
        majflt,
        utime_ticks,
        stime_ticks,
        sched_run_ns,
        sched_wait_ns,
        sched_slices,
    }
}

#[cfg(feature = "quack-qa-render-detail")]
#[derive(Clone, Copy)]
pub struct RenderDetail {
    pub frame: u64,
    pub draw_ns: u64,
    pub submitted_monotonic_ns: Option<u64>,
    pub draw_cpu_by_cursor_callback_ns: Option<[u64; DRAW_CALLBACK_NAMES.len()]>,
    pub extra: FrameProcDelta,
    pub sample: RenderSample,
}

pub const PHASE_NAMES: [&str; 4] = ["draw", "flip_wait", "egl_swap", "present"];
/// The post-callback portion includes GL flush and draw cleanup.
#[cfg(feature = "quack-qa-render-detail")]
pub const DRAW_CALLBACK_NAMES: [&str; 3] = ["before_cursor", "cursor", "after_cursor"];

#[derive(Clone, Copy)]
pub(crate) enum Phase {
    Draw,
    FlipWait,
    EglSwap,
    Present,
}

#[derive(Clone, Copy)]
struct ActiveFrame {
    start_ns: u64,
    phase_start_ns: u64,
    phase: Phase,
    cpu_by_phase_ns: [u64; PHASE_NAMES.len()],
    #[cfg(feature = "quack-qa-render-detail")]
    wall_phase_start_ns: u64,
    #[cfg(feature = "quack-qa-render-detail")]
    wall_by_phase_ns: [u64; PHASE_NAMES.len()],
}

impl ActiveFrame {
    fn new(now: u64) -> Self {
        #[cfg(feature = "quack-qa-render-detail")]
        let wall_now = clock_ns(ClockId::CLOCK_MONOTONIC).unwrap_or(0);
        Self {
            start_ns: now,
            phase_start_ns: now,
            phase: Phase::Draw,
            cpu_by_phase_ns: [0; PHASE_NAMES.len()],
            #[cfg(feature = "quack-qa-render-detail")]
            wall_phase_start_ns: wall_now,
            #[cfg(feature = "quack-qa-render-detail")]
            wall_by_phase_ns: [0; PHASE_NAMES.len()],
        }
    }

    fn advance_to(mut self, now: u64, phase: Phase) -> Option<Self> {
        self.cpu_by_phase_ns[self.phase as usize] += now.checked_sub(self.phase_start_ns)?;
        #[cfg(feature = "quack-qa-render-detail")]
        {
            let wall_now = clock_ns(ClockId::CLOCK_MONOTONIC).unwrap_or(self.wall_phase_start_ns);
            self.wall_by_phase_ns[self.phase as usize] += wall_now.saturating_sub(self.wall_phase_start_ns);
            self.wall_phase_start_ns = wall_now;
        }
        self.phase_start_ns = now;
        self.phase = phase;
        Some(self)
    }

    #[cfg(feature = "quack-qa-render-detail")]
    fn draw_cpu_by_cursor_callback(self, (entered, exited): (u64, u64)) -> Option<[u64; 3]> {
        let before_cursor = entered.checked_sub(self.start_ns)?;
        let cursor = exited.checked_sub(entered)?;
        let after_cursor = self.cpu_by_phase_ns[Phase::Draw as usize]
            .checked_sub(exited.checked_sub(self.start_ns)?)?;
        Some([before_cursor, cursor, after_cursor])
    }
}

#[derive(Clone, Copy, Default)]
pub struct FrameCpuStats {
    pub submitted_frames: u64,
    pub submitted_rotation: Option<u16>,
    pub measured_frames: u64,
    pub clock_failures: u64,
    pub max_cpu_ns: u64,
    pub max_frame_number: u64,
    pub max_frame_cpu_by_phase_ns: [u64; PHASE_NAMES.len()],
    pub max_cpu_by_phase_ns: [u64; PHASE_NAMES.len()],
    pub gbm_framebuffer_hits: u64,
    pub gbm_framebuffer_adds: u64,
    #[cfg(feature = "quack-qa-render-detail")]
    pub first_render_details: [Option<RenderDetail>; 3],
    #[cfg(feature = "quack-qa-render-detail")]
    pub peak_render_detail: Option<RenderDetail>,
    #[cfg(feature = "quack-qa-render-detail")]
    pub pointer_down_frame: Option<u64>,
    #[cfg(feature = "quack-qa-render-detail")]
    pub pointer_move_frame: Option<u64>,
    active: Option<ActiveFrame>,
    sampling: bool,
}

impl FrameCpuStats {
    fn record_frame(&mut self, cpu_ns: u64, cpu_by_phase_ns: [u64; PHASE_NAMES.len()]) {
        self.measured_frames += 1;
        if self.measured_frames == 1 || cpu_ns > self.max_cpu_ns {
            self.max_cpu_ns = cpu_ns;
            self.max_frame_number = self.measured_frames;
            self.max_frame_cpu_by_phase_ns = cpu_by_phase_ns;
        }
        for (maximum, sample) in self.max_cpu_by_phase_ns.iter_mut().zip(cpu_by_phase_ns) {
            *maximum = (*maximum).max(sample);
        }
    }
}

thread_local! {
    static STATS: Cell<FrameCpuStats> = Cell::new(FrameCpuStats::default());
    static SUBMISSION_PROBE: Cell<SubmissionProbe> = const { Cell::new(SubmissionProbe::Idle) };
    #[cfg(feature = "quack-qa-render-detail")]
    static CURSOR_CALLBACK_CPU: Cell<Option<(u64, u64)>> = const { Cell::new(None) };
    #[cfg(feature = "quack-qa-render-detail")]
    static START_PROC: Cell<Option<ProcSnapshot>> = const { Cell::new(None) };
}

#[derive(Clone, Copy)]
enum SubmissionProbe {
    Idle,
    Armed,
    Submitted(Instant),
}

/// Record the time of the first successful KMS submission after this call.
/// This must be armed and read on the rendering thread.
pub fn arm_submission_probe() {
    SUBMISSION_PROBE.set(SubmissionProbe::Armed);
}

pub fn first_probed_submission_at() -> Option<Instant> {
    match SUBMISSION_PROBE.get() {
        SubmissionProbe::Submitted(at) => Some(at),
        _ => None,
    }
}

pub fn snapshot() -> FrameCpuStats {
    STATS.get()
}

pub fn begin_sample() {
    let previous = snapshot();
    STATS.set(FrameCpuStats {
        submitted_frames: previous.submitted_frames,
        submitted_rotation: previous.submitted_rotation,
        sampling: true,
        ..FrameCpuStats::default()
    });
}

pub fn end_sample() -> FrameCpuStats {
    #[cfg(feature = "quack-qa-render-detail")]
    render_qa::end_frame();
    let mut stats = snapshot();
    stats.sampling = false;
    stats.active = None;
    STATS.set(stats);
    stats
}

fn thread_cpu_ns() -> Option<u64> {
    clock_ns(ClockId::CLOCK_THREAD_CPUTIME_ID)
}

fn clock_ns(clock: ClockId) -> Option<u64> {
    let ts = clock_gettime(clock).ok()?;
    Some(ts.tv_sec() as u64 * 1_000_000_000 + ts.tv_nsec() as u64)
}

pub(crate) fn start_frame() {
    let mut stats = snapshot();
    if stats.sampling {
        #[cfg(feature = "quack-qa-render-detail")]
        {
            // Sample sysfs/procfs before starting the frame CPU clock so I/O is excluded.
            START_PROC.set(Some(read_proc_snapshot()));
            render_qa::begin_frame(thread_cpu_ns);
            CURSOR_CALLBACK_CPU.set(None);
        }
        stats.active = thread_cpu_ns().map(ActiveFrame::new);
        STATS.set(stats);
    }
}

/// Slint calls the cursor callback after rendering scene items and before flushing GL.
#[cfg(all(feature = "quack-qa-render-detail", feature = "renderer-femtovg"))]
pub(crate) fn measure_cursor_callback(draw_cursor: impl FnOnce()) {
    if !STATS.with(|stats| stats.get().active.is_some()) {
        draw_cursor();
        return;
    }
    let entered = thread_cpu_ns();
    draw_cursor();
    CURSOR_CALLBACK_CPU.set(entered.zip(thread_cpu_ns()));
}

pub(crate) fn enter_phase(phase: Phase) {
    let mut stats = snapshot();
    if let Some(frame) = stats.active {
        stats.active = thread_cpu_ns().and_then(|now| frame.advance_to(now, phase));
        STATS.set(stats);
    }
}

pub(crate) fn record_gbm_framebuffer(reused: bool) {
    let mut stats = snapshot();
    if stats.sampling {
        if reused {
            stats.gbm_framebuffer_hits += 1;
        } else {
            stats.gbm_framebuffer_adds += 1;
        }
        STATS.set(stats);
    }
}

/// Record which successful renderer frame follows the first dispatched input.
#[cfg(feature = "quack-qa-render-detail")]
pub fn mark_pointer_input(is_move: bool) {
    let mut stats = snapshot();
    if !stats.sampling {
        return;
    }
    let target = if is_move {
        // An earlier unpressed pointer movement does not mark a drag.
        if stats.pointer_down_frame.is_none() {
            return;
        }
        &mut stats.pointer_move_frame
    } else {
        &mut stats.pointer_down_frame
    };
    if target.is_none() {
        *target = Some(stats.measured_frames + 1);
        STATS.set(stats);
    }
}

pub(crate) fn end_frame(rotation: RenderingRotation) {
    let mut stats = snapshot();
    stats.submitted_frames += 1;
    stats.submitted_rotation = Some(rotation.degrees() as u16);
    if stats.sampling {
        let frame = stats
            .active
            .take()
            .and_then(|frame| frame.advance_to(thread_cpu_ns()?, frame.phase));
        #[cfg(feature = "quack-qa-render-detail")]
        let (sample, end_proc, start_proc) = (
            render_qa::end_frame(),
            read_proc_snapshot(),
            START_PROC.take().unwrap_or_default(),
        );
        match frame {
            Some(frame) => {
                stats.record_frame(frame.phase_start_ns - frame.start_ns, frame.cpu_by_phase_ns);
                #[cfg(feature = "quack-qa-render-detail")]
                {
                    let extra = FrameProcDelta {
                        wall_ns: frame.wall_by_phase_ns.iter().sum(),
                        wall_by_phase_ns: frame.wall_by_phase_ns,
                        cpu_freq_start_khz: start_proc.cpu_freq_khz,
                        cpu_freq_end_khz: end_proc.cpu_freq_khz,
                        gpu_freq_start_hz: start_proc.gpu_freq_hz,
                        gpu_freq_end_hz: end_proc.gpu_freq_hz,
                        minflt: end_proc.minflt.saturating_sub(start_proc.minflt),
                        majflt: end_proc.majflt.saturating_sub(start_proc.majflt),
                        utime_ticks: end_proc.utime_ticks.saturating_sub(start_proc.utime_ticks),
                        stime_ticks: end_proc.stime_ticks.saturating_sub(start_proc.stime_ticks),
                        sched_run_ns: end_proc.sched_run_ns.saturating_sub(start_proc.sched_run_ns),
                        sched_wait_ns: end_proc.sched_wait_ns.saturating_sub(start_proc.sched_wait_ns),
                        sched_slices: end_proc.sched_slices.saturating_sub(start_proc.sched_slices),
                    };
                    let detail = RenderDetail {
                        frame: stats.measured_frames,
                        draw_ns: frame.cpu_by_phase_ns[Phase::Draw as usize],
                        submitted_monotonic_ns: clock_ns(ClockId::CLOCK_MONOTONIC),
                        draw_cpu_by_cursor_callback_ns: CURSOR_CALLBACK_CPU
                            .take()
                            .and_then(|timestamps| frame.draw_cpu_by_cursor_callback(timestamps)),
                        extra,
                        sample,
                    };
                    if let Some(slot) = stats.first_render_details.get_mut((detail.frame - 1) as usize) {
                        *slot = Some(detail);
                    }
                    if detail.frame == stats.max_frame_number {
                        stats.peak_render_detail = Some(detail);
                    }
                }
            }
            None => stats.clock_failures += 1,
        }
    }
    STATS.set(stats);
    if matches!(SUBMISSION_PROBE.get(), SubmissionProbe::Armed) {
        SUBMISSION_PROBE.set(SubmissionProbe::Submitted(Instant::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_samples_add_up_and_peak_matches_one_actual_frame() {
        let frame = ActiveFrame::new(0)
            .advance_to(10, Phase::FlipWait).unwrap()
            .advance_to(12, Phase::EglSwap).unwrap()
            .advance_to(20, Phase::Draw).unwrap()
            .advance_to(21, Phase::Present).unwrap()
            .advance_to(30, Phase::Present).unwrap();
        assert_eq!(frame.cpu_by_phase_ns, [11, 2, 8, 9]);
        assert_eq!(frame.cpu_by_phase_ns.iter().sum::<u64>(), 30);

        let mut stats = FrameCpuStats::default();
        stats.record_frame(30, frame.cpu_by_phase_ns);
        stats.record_frame(26, [1, 3, 2, 20]);
        assert_eq!(stats.max_cpu_ns, 30);
        assert_eq!(stats.max_frame_number, 1);
        assert_eq!(stats.max_frame_cpu_by_phase_ns, [11, 2, 8, 9]);
        assert_eq!(stats.max_cpu_by_phase_ns, [11, 3, 8, 20]);
    }

    #[cfg(feature = "quack-qa-render-detail")]
    #[test]
    fn cursor_callback_parts_cover_draw_cpu_and_exclude_swap_wait_and_present() {
        let frame = ActiveFrame::new(100)
            .advance_to(110, Phase::FlipWait)
            .unwrap()
            .advance_to(115, Phase::EglSwap)
            .unwrap()
            .advance_to(119, Phase::Draw)
            .unwrap()
            .advance_to(121, Phase::Present)
            .unwrap()
            .advance_to(134, Phase::Present)
            .unwrap();
        assert_eq!(frame.draw_cpu_by_cursor_callback((104, 107)), Some([4, 3, 5]));
        assert_eq!(frame.draw_cpu_by_cursor_callback((99, 107)), None);
        assert_eq!(frame.draw_cpu_by_cursor_callback((108, 107)), None);
        assert_eq!(frame.draw_cpu_by_cursor_callback((108, 113)), None);
    }

    #[cfg(all(feature = "quack-qa-render-detail", feature = "renderer-femtovg"))]
    #[test]
    fn cursor_callback_measurement_is_opt_in_and_frame_local() {
        let mut calls = 0;
        measure_cursor_callback(|| calls += 1);
        assert!(CURSOR_CALLBACK_CPU.get().is_none());

        begin_sample();
        start_frame();
        measure_cursor_callback(|| calls += 1);
        enter_phase(Phase::Present);
        end_frame(RenderingRotation::NoRotation);

        start_frame();
        enter_phase(Phase::Present);
        end_frame(RenderingRotation::NoRotation);
        let stats = end_sample();

        let first = stats.first_render_details[0].unwrap();
        assert!(first.submitted_monotonic_ns.is_some());
        assert_eq!(
            first.draw_cpu_by_cursor_callback_ns.unwrap().iter().sum::<u64>(),
            first.draw_ns
        );
        assert!(stats.first_render_details[1].unwrap().draw_cpu_by_cursor_callback_ns.is_none());
        assert_eq!(calls, 2);
    }

    #[test]
    fn submission_probe_keeps_only_the_first_frame_until_rearmed() {
        end_frame(RenderingRotation::NoRotation);
        assert!(first_probed_submission_at().is_none());

        let armed_at = Instant::now();
        arm_submission_probe();
        end_frame(RenderingRotation::NoRotation);
        let first = first_probed_submission_at().unwrap();
        assert!(first >= armed_at);
        end_frame(RenderingRotation::NoRotation);
        assert_eq!(first_probed_submission_at(), Some(first));

        arm_submission_probe();
        assert!(first_probed_submission_at().is_none());
        end_frame(RenderingRotation::NoRotation);
        assert!(first_probed_submission_at().unwrap() >= first);
    }

    #[cfg(feature = "quack-qa-render-detail")]
    #[test]
    fn proc_stat_and_schedstat_parsers_handle_spaces_and_parens_in_comm() {
        let stat = "1234 (quack (ir3) worker) R 1 123 123 0 -1 4194304 512 0 3 0 42 7 0 0 10 -10 12 0 100 0 0";
        assert_eq!(parse_proc_stat(stat), (512, 3, 42, 7));
        assert_eq!(parse_proc_schedstat("1234567 89012 19\n"), (1_234_567, 89_012, 19));
    }
}
