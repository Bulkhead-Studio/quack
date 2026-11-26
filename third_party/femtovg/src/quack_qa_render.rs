// SPDX-License-Identifier: MIT OR Apache-2.0
// SPDX-FileCopyrightText: 2026 Project Quack contributors

//! Opt-in renderer counters. A caller provides its render-thread CPU clock.

use std::cell::Cell;

/// Names of inclusive CPU spans, in sample order.
pub const SPANS: [&str; 4] = ["gl_flush", "glyph_miss", "texture_alloc", "texture_upload"];
/// Names of command and resource counters, in sample order.
pub const COUNTERS: [&str; 16] = [
    "flushes", "commands", "vertices", "textured_commands", "glyph_commands",
    "offscreen_targets", "offscreen_target_pixels", "new_framebuffers",
    "source_in_offscreen_commands", "filtered_commands", "glyph_misses",
    "texture_allocations", "texture_alloc_pixels", "texture_uploads",
    "texture_upload_pixels", "gray_upload_pixels",
];

#[derive(Clone, Copy)]
pub(crate) enum Counter {
    Flushes,
    Commands,
    Vertices,
    Textured,
    Glyphs,
    OffscreenTargets,
    OffscreenPixels,
    NewFramebuffers,
    SourceInOffscreen,
    Filtered,
    GlyphMisses,
    TextureAllocations,
    TextureAllocPixels,
    TextureUploads,
    TextureUploadPixels,
    GrayUploadPixels,
}

#[derive(Clone, Copy)]
pub(crate) enum Span {
    Flush,
    GlyphMiss,
    TextureAlloc,
    TextureUpload,
}

/// Diagnostic observations from the sampled frame.
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderSample {
    /// Inclusive elapsed render-thread CPU nanoseconds for each span.
    pub ns: [u64; SPANS.len()],
    /// Per-frame counts for the resources and commands in `COUNTERS`.
    pub counts: [u64; COUNTERS.len()],
    /// CPU clock failures in nested spans.
    pub clock_failures: u64,
}

type Clock = fn() -> Option<u64>;
thread_local! {
    static CLOCK: Cell<Option<Clock>> = const { Cell::new(None) };
    static SAMPLE: Cell<RenderSample> = Cell::new(RenderSample::default());
}

/// Reset diagnostics and enable sampling on the calling render thread.
pub fn begin_frame(clock: Clock) {
    SAMPLE.set(RenderSample::default());
    CLOCK.set(Some(clock));
}

/// Disable sampling and take the observations accumulated on the calling thread.
pub fn end_frame() -> RenderSample {
    CLOCK.set(None);
    SAMPLE.take()
}

pub(crate) fn active() -> bool {
    CLOCK.get().is_some()
}

pub(crate) fn note(values: [u64; COUNTERS.len()]) {
    let mut sample = SAMPLE.get();
    for (counter, value) in sample.counts.iter_mut().zip(values) {
        *counter += value;
    }
    SAMPLE.set(sample);
}

pub(crate) fn increment(counter: Counter) {
    if active() {
        let mut sample = SAMPLE.get();
        sample.counts[counter as usize] += 1;
        SAMPLE.set(sample);
    }
}

pub(crate) struct Measure(Option<(Clock, Span, Option<u64>)>);

impl Measure {
    pub(crate) fn new(span: Span) -> Self {
        Self(CLOCK.get().map(|clock| (clock, span, clock())))
    }
}

impl Drop for Measure {
    fn drop(&mut self) {
        if let Some((clock, span, start)) = self.0 {
            let mut sample = SAMPLE.get();
            if let Some(ns) = start.and_then(|start| clock()?.checked_sub(start)) {
                sample.ns[span as usize] += ns;
            } else {
                sample.clock_failures += 1;
            }
            SAMPLE.set(sample);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampling_is_frame_local_and_opt_in() {
        thread_local! { static TICKS: Cell<u64> = const { Cell::new(0) }; }
        fn clock() -> Option<u64> {
            let now = TICKS.get();
            TICKS.set(now + 10);
            Some(now)
        }

        drop(Measure::new(Span::Flush));
        assert_eq!(end_frame().ns, [0; SPANS.len()]);
        begin_frame(clock);
        drop(Measure::new(Span::Flush));
        let mut counts = [0; COUNTERS.len()];
        counts[0] = 2;
        note(counts);
        let result = end_frame();
        assert_eq!(result.ns[Span::Flush as usize], 10);
        assert_eq!(result.counts[0], 2);
        assert_eq!(end_frame().counts, [0; COUNTERS.len()]);
    }
}
