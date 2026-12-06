// SPDX-License-Identifier: MIT OR Apache-2.0
// SPDX-FileCopyrightText: 2026 Project Quack contributors

//! Opt-in renderer counters. A caller provides its render-thread CPU clock.

use std::cell::Cell;

/// Names of inclusive CPU spans, in sample order.
pub const SPANS: [&str; 9] = [
    "gl_flush",
    "glyph_miss",
    "texture_alloc",
    "texture_upload",
    "gl_buffer_data",
    "gl_shader_compile",
    "gl_commands",
    "gl_invalidate_fb",
    "gl_delete_image",
];
/// Names of command and resource counters, in sample order.
pub const COUNTERS: [&str; 18] = [
    "flushes", "commands", "vertices", "textured_commands", "glyph_commands",
    "offscreen_targets", "offscreen_target_pixels", "new_framebuffers",
    "source_in_offscreen_commands", "filtered_commands", "glyph_misses",
    "texture_allocations", "texture_alloc_pixels", "texture_uploads",
    "texture_upload_pixels", "gray_upload_pixels", "new_programs",
    "deleted_images",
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
    NewPrograms,
    DeletedImages,
}

#[derive(Clone, Copy)]
pub(crate) enum Span {
    Flush,
    GlyphMiss,
    TextureAlloc,
    TextureUpload,
    BufferData,
    ShaderCompile,
    Commands,
    InvalidateFb,
    DeleteImage,
}

/// Breakdown of the single highest-CPU render command in a sampled frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlowestCommand {
    /// Zero-based index of the command in the flush batch.
    pub index: u32,
    /// Numeric discriminant of the command variant (`1..=8`).
    pub kind: u8,
    /// `ShaderType` discriminant used by the command, or `255` when inapplicable.
    pub shader_type: u8,
    /// Whether the command bound a glyph atlas texture.
    pub has_glyph: bool,
    /// Whether the command bound an image texture.
    pub has_image: bool,
    /// Total vertices submitted by the command.
    pub verts: u32,
    /// Elapsed render-thread CPU nanoseconds for this command.
    pub cpu_ns: u64,
}

impl SlowestCommand {
    /// Human-readable command type matching `CommandType`.
    pub fn kind_name(self) -> &'static str {
        match self.kind {
            1 => "convex_fill",
            2 => "concave_fill",
            3 => "stroke",
            4 => "stencil_stroke",
            5 => "triangles",
            6 => "clear_rect",
            7 => "set_render_target",
            8 => "render_filtered_image",
            _ => "none",
        }
    }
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
    /// Single command with the highest CPU time in this frame.
    pub slowest_cmd: SlowestCommand,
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

pub(crate) fn now_ns() -> Option<u64> {
    CLOCK.get().and_then(|clock| clock())
}

pub(crate) fn record_command(cmd: SlowestCommand) {
    if active() {
        let mut sample = SAMPLE.get();
        if cmd.cpu_ns > sample.slowest_cmd.cpu_ns {
            sample.slowest_cmd = cmd;
            SAMPLE.set(sample);
        }
    }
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
        drop(Measure::new(Span::DeleteImage));
        increment(Counter::DeletedImages);
        record_command(SlowestCommand {
            index: 0,
            kind: 1,
            shader_type: 5,
            has_glyph: false,
            has_image: false,
            verts: 12,
            cpu_ns: 99,
        });
        assert_eq!(end_frame().ns, [0; SPANS.len()]);
        assert_eq!(end_frame().counts, [0; COUNTERS.len()]);
        begin_frame(clock);
        drop(Measure::new(Span::Flush));
        drop(Measure::new(Span::DeleteImage));
        increment(Counter::DeletedImages);
        let mut counts = [0; COUNTERS.len()];
        counts[0] = 2;
        note(counts);
        record_command(SlowestCommand {
            index: 1,
            kind: 2,
            shader_type: 5,
            has_glyph: false,
            has_image: false,
            verts: 24,
            cpu_ns: 40,
        });
        record_command(SlowestCommand {
            index: 2,
            kind: 5,
            shader_type: 5,
            has_glyph: true,
            has_image: false,
            verts: 60,
            cpu_ns: 120,
        });
        record_command(SlowestCommand {
            index: 3,
            kind: 1,
            shader_type: 1,
            has_glyph: false,
            has_image: true,
            verts: 6,
            cpu_ns: 80,
        });
        let result = end_frame();
        assert_eq!(result.ns[Span::Flush as usize], 10);
        assert_eq!(result.ns[Span::DeleteImage as usize], 10);
        assert_eq!(result.counts[0], 2);
        assert_eq!(result.counts[Counter::DeletedImages as usize], 1);
        assert_eq!(result.slowest_cmd.index, 2);
        assert_eq!(result.slowest_cmd.kind_name(), "triangles");
        assert_eq!(result.slowest_cmd.cpu_ns, 120);
        assert_eq!(end_frame().counts, [0; COUNTERS.len()]);
        assert_eq!(end_frame().slowest_cmd, SlowestCommand::default());
    }
}
