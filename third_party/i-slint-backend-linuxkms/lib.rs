// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0

// cSpell: ignore drmoutput fullscreenwindowadapter
#![doc = include_str!("README.md")]
#![doc(html_logo_url = "https://slint.dev/logo/slint-logo-square-light.svg")]

#[cfg(target_os = "linux")]
mod fullscreenwindowadapter;

#[cfg(all(target_os = "linux", feature = "quack-qa-frame-cpu"))]
pub mod quack_qa_frame_cpu;

/// PATCH (quack): lightweight always-on atomic counters for presented KMS GPU frames and
/// render-thread CPU time (`CLOCK_THREAD_CPUTIME_ID`), active in both `qa` and release builds.
/// Avoids attaching Slint's `set_rendering_notifier` (which breaks 270° KMS rotation in FemtoVG).
pub mod frame_stats {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static PRESENTED_FRAMES: AtomicU64 = AtomicU64::new(0);
    static PRESENTED_CPU_NS: AtomicU64 = AtomicU64::new(0);

    #[cfg(target_os = "linux")]
    fn thread_cpu_ns() -> Option<u64> {
        let ts = nix::time::clock_gettime(nix::time::ClockId::CLOCK_THREAD_CPUTIME_ID).ok()?;
        Some((ts.tv_sec() as u64).saturating_mul(1_000_000_000).saturating_add(ts.tv_nsec() as u64))
    }

    #[cfg(not(target_os = "linux"))]
    fn thread_cpu_ns() -> Option<u64> {
        None
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn begin_frame() -> Option<u64> {
        thread_cpu_ns()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn record_presented(start_cpu_ns: Option<u64>) {
        let cpu_ns = start_cpu_ns
            .zip(thread_cpu_ns())
            .map_or(0, |(start, end)| end.saturating_sub(start));
        record_presented_cpu_ns(cpu_ns);
    }

    /// Record one presented frame with its measured render-thread CPU duration in nanoseconds.
    pub fn record_presented_cpu_ns(cpu_ns: u64) {
        PRESENTED_FRAMES.fetch_add(1, Ordering::Relaxed);
        PRESENTED_CPU_NS.fetch_add(cpu_ns, Ordering::Relaxed);
    }

    /// Atomically take and reset `(presented_frames, render_thread_cpu_duration)` since the last call.
    pub fn take_presented_stats() -> (u64, Duration) {
        let frames = PRESENTED_FRAMES.swap(0, Ordering::AcqRel);
        let cpu_ns = PRESENTED_CPU_NS.swap(0, Ordering::AcqRel);
        (frames, Duration::from_nanos(cpu_ns))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn take_presented_stats_accumulates_and_resets_atomically() {
            let _ = take_presented_stats();
            record_presented_cpu_ns(1_250_000);
            record_presented_cpu_ns(2_750_000);
            assert_eq!(take_presented_stats(), (2, Duration::from_nanos(4_000_000)));
            assert_eq!(take_presented_stats(), (0, Duration::ZERO));
        }
    }
}

#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;

#[cfg(target_os = "linux")]
type DeviceOpener<'a> = dyn Fn(&std::path::Path) -> Result<std::rc::Rc<OwnedFd>, i_slint_core::platform::PlatformError>
    + 'a;

#[cfg(all(target_os = "linux", feature = "drm"))]
mod drmoutput;

#[cfg(target_os = "linux")]
mod display;

#[cfg(target_os = "linux")]
mod renderer {
    use i_slint_core::platform::PlatformError;

    use crate::fullscreenwindowadapter::FullscreenRenderer;

    #[cfg(enable_skia)]
    pub mod skia;

    #[cfg(feature = "renderer-femtovg")]
    pub mod femtovg;
    #[cfg(feature = "renderer-femtovg-wgpu")]
    pub mod femtovg_wgpu;

    #[cfg(feature = "renderer-software")]
    pub mod sw;
    #[cfg(feature = "renderer-vello")]
    pub mod vello;

    pub fn try_skia_then_femtovg_then_software(
        device_opener: &crate::DeviceOpener,
        requested_graphics_api: Option<&i_slint_core::graphics::RequestedGraphicsAPI>,
    ) -> Result<Box<dyn FullscreenRenderer>, PlatformError> {
        #[allow(unused)]
        type FactoryFn = fn(
            &crate::DeviceOpener,
            Option<&i_slint_core::graphics::RequestedGraphicsAPI>,
        ) -> Result<Box<(dyn FullscreenRenderer)>, PlatformError>;

        let renderers = [
            #[cfg(enable_skia)]
            (
                "Skia",
                skia::SkiaRendererAdapter::new_try_wgpu_then_opengl_then_software as FactoryFn,
            ),
            #[cfg(feature = "renderer-femtovg")]
            ("FemtoVG", femtovg::FemtoVGRendererAdapter::new as FactoryFn),
            #[cfg(feature = "renderer-femtovg-wgpu")]
            ("FemtoVG wgpu", femtovg_wgpu::FemtoVGWgpuRendererAdapter::new as FactoryFn),
            #[cfg(feature = "renderer-vello")]
            ("vello", vello::VelloRendererAdapter::new as FactoryFn),
            #[cfg(feature = "renderer-software")]
            ("Software", sw::SoftwareRendererAdapter::new as FactoryFn),
            ("", |_, _| Err(PlatformError::NoPlatform)),
        ];

        let mut renderer_errors: Vec<String> = Vec::new();
        for (name, factory) in renderers {
            match factory(device_opener, requested_graphics_api) {
                Ok(renderer) => return Ok(renderer),
                Err(err) => {
                    renderer_errors.push(if !name.is_empty() {
                        format!("Error from {} renderer: {}", name, err)
                    } else {
                        "No renderers configured.".into()
                    });
                }
            }
        }

        Err(PlatformError::Other(format!(
            "Could not initialize any renderer for LinuxKMS backend.\n{}",
            renderer_errors.join("\n")
        )))
    }
}

#[cfg(target_os = "linux")]
mod calloop_backend;

#[cfg(target_os = "linux")]
use calloop_backend::*;

#[cfg(not(target_os = "linux"))]
mod noop_backend;
use i_slint_core::api::PlatformError;
#[cfg(not(target_os = "linux"))]
use noop_backend::*;

#[derive(Default)]
pub struct BackendBuilder {
    pub(crate) renderer_name: Option<String>,
    pub(crate) requested_graphics_api: Option<i_slint_core::graphics::RequestedGraphicsAPI>,
    #[cfg(all(target_os = "linux", feature = "libinput"))]
    pub(crate) libinput_event_hook: Option<Box<dyn Fn(&input::Event) -> bool>>,
}

impl BackendBuilder {
    pub fn with_renderer_name(mut self, name: String) -> Self {
        self.renderer_name = Some(name);
        self
    }

    pub fn request_graphics_api(
        mut self,
        graphics_api: i_slint_core::graphics::RequestedGraphicsAPI,
    ) -> Self {
        self.requested_graphics_api = Some(graphics_api);
        self
    }

    #[cfg(all(target_os = "linux", feature = "libinput"))]
    pub fn with_libinput_event_hook(
        mut self,
        event_hook: Box<dyn Fn(&input::Event) -> bool>,
    ) -> Self {
        self.libinput_event_hook = Some(event_hook);
        self
    }

    pub fn build(self) -> Result<Backend, PlatformError> {
        Backend::build(self)
    }
}

#[cfg(target_os = "linux")]
static PENDING_ROTATION: std::sync::atomic::AtomicU16 =
    std::sync::atomic::AtomicU16::new(u16::MAX);

/// PATCH (home-companion): request a runtime KMS rendering rotation (`0`, `90`, `180`, or `270`
/// degrees clockwise), applied on the next linuxkms event-loop tick without recreating DRM/GBM/EGL.
pub fn set_runtime_rotation(degrees: u16) -> Result<(), String> {
    if !matches!(degrees, 0 | 90 | 180 | 270) {
        return Err(format!("invalid KMS rotation {degrees}: expected 0, 90, 180, or 270"));
    }
    #[cfg(target_os = "linux")]
    PENDING_ROTATION.store(degrees, std::sync::atomic::Ordering::Release);
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn take_pending_rotation() -> Option<crate::display::RenderingRotation> {
    match PENDING_ROTATION.swap(u16::MAX, std::sync::atomic::Ordering::AcqRel) {
        0 => Some(crate::display::RenderingRotation::NoRotation),
        90 => Some(crate::display::RenderingRotation::Rotate90),
        180 => Some(crate::display::RenderingRotation::Rotate180),
        270 => Some(crate::display::RenderingRotation::Rotate270),
        _ => None,
    }
}

#[doc(hidden)]
pub type NativeWidgets = ();
#[doc(hidden)]
pub type NativeGlobals = ();
#[doc(hidden)]
pub const HAS_NATIVE_STYLE: bool = false;
#[doc(hidden)]
pub mod native_widgets {}
