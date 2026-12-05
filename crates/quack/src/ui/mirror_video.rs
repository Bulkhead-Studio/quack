// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! AirPlay screen mirroring on the screen. UxPlay decodes the video
//! with the hardware decoder (venus) and hands the frames on through GStreamer's `unixfdsink`:
//! a Unix socket carrying each frame's dma-buf, its layout (`GstVideoMeta`) and nothing else,
//! no copy. Here, on the UI thread, a frame is imported into Slint's GL context (NV12 as an
//! external texture), drawn once into an RGBA texture (the colour conversion is the GPU's) and
//! shown as a `slint::Image`; the frame goes back to the decoder at once.
//! Software-decoded HLS frames use shared memory and upload two NV12 planes for GPU conversion.
//!
//! The socket protocol (gst-plugins-bad 1.26, gst/unixfd): every message is a header
//! `{type: u32, size: u32}` (little endian) and `size` bytes; NEW_BUFFER carries the fds as
//! SCM_RIGHTS with its first byte, and must be answered with RELEASE_BUFFER `{id: u64}`.

use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub const CMD_NEW_BUFFER: u32 = 0;
pub const CMD_RELEASE_BUFFER: u32 = 1;
pub const CMD_CAPS: u32 = 2;
pub const CMD_EOS: u32 = 3;
/// `MEMORY_TYPE_DMABUF`: the fds are dma-bufs (anything else would be a copy in shared memory).
pub const MEMORY_DMABUF: u8 = 1;
/// `GST_VIDEO_FORMAT_RGBA`.
pub const GST_FORMAT_RGBA: i32 = 11;
/// `GST_VIDEO_FORMAT_RGBx`.
pub const GST_FORMAT_RGBX: i32 = 15;
/// `GST_VIDEO_FORMAT_NV12`.
pub const GST_FORMAT_NV12: i32 = 23;
pub const FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");
pub const FOURCC_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");

/// One frame's layout, from NEW_BUFFER and its serialized `GstVideoMeta`.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub id: u64,
    pub dmabuf: bool,
    /// (offset, size) of each memory, one fd each.
    pub memories: Vec<(u64, u64)>,
    pub format: i32,
    pub width: u32,
    pub height: u32,
    /// Per plane: offset in the buffer and stride.
    pub planes: Vec<(u64, i32)>,
}

/// NEW_BUFFER's payload (56 bytes, the memories, then the serialized metas).
pub fn parse_new_buffer(p: &[u8]) -> Option<Layout> {
    let u64_at =
        |o: usize| -> Option<u64> { Some(u64::from_le_bytes(p.get(o..o + 8)?.try_into().ok()?)) };
    let u32_at =
        |o: usize| -> Option<u32> { Some(u32::from_le_bytes(p.get(o..o + 4)?.try_into().ok()?)) };
    let id = u64_at(0)?;
    let kind = *p.get(52)?;
    let n_memory = *p.get(53)? as usize;
    let n_meta = u16::from_le_bytes(p.get(54..56)?.try_into().ok()?) as usize;
    let mut memories = Vec::with_capacity(n_memory);
    for i in 0..n_memory {
        let o = 56 + 16 * i;
        memories.push((u64_at(o + 8)?, u64_at(o)?));
    }
    let mut o = 56 + 16 * n_memory;
    let mut layout = None;
    for _ in 0..n_meta {
        // [total size][name length][name][\0][version][payload]
        let total = u32_at(o)? as usize;
        let name_len = u32_at(o + 4)? as usize;
        let name = std::str::from_utf8(p.get(o + 8..o + 8 + name_len)?).ok()?;
        let body = p.get(o + 8 + name_len + 2..o + total)?;
        if name == "GstVideoMeta" {
            layout = parse_video_meta(body);
        }
        o += total.max(1);
    }
    let (format, width, height, planes) = layout?;
    Some(Layout {
        id,
        dmabuf: kind == MEMORY_DMABUF,
        memories,
        format,
        width,
        height,
        planes,
    })
}

/// `GstVideoMeta` as gst-plugins-base serializes it: flags, format, width, height, n_planes,
/// the offsets (u64), the strides (i32), then the alignment (not needed here).
pub type VideoMeta = (i32, u32, u32, Vec<(u64, i32)>);

/// See [`VideoMeta`]: format, width, height and (offset, stride) per plane.
pub fn parse_video_meta(b: &[u8]) -> Option<VideoMeta> {
    let i32_at =
        |o: usize| -> Option<i32> { Some(i32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?)) };
    let format = i32_at(4)?;
    let width = i32_at(8)? as u32;
    let height = i32_at(12)? as u32;
    let n = i32_at(16)? as usize;
    if n == 0 || n > 4 {
        return None;
    }
    let mut planes = Vec::with_capacity(n);
    for i in 0..n {
        let off = u64::from_le_bytes(b.get(20 + 8 * i..28 + 8 * i)?.try_into().ok()?);
        let stride = i32_at(20 + 8 * n + 4 * i)?;
        planes.push((off, stride));
    }
    Some((format, width, height, planes))
}

pub fn release_message(id: u64) -> [u8; 16] {
    let mut m = [0u8; 16];
    m[0..4].copy_from_slice(&CMD_RELEASE_BUFFER.to_le_bytes());
    m[4..8].copy_from_slice(&8u32.to_le_bytes());
    m[8..16].copy_from_slice(&id.to_le_bytes());
    m
}

/// One message from the socket: its type, payload and fds.
struct Message {
    kind: u32,
    payload: Vec<u8>,
    fds: Vec<OwnedFd>,
}

fn scm_rights_fd_count(cmsg_len: usize, header_len: usize) -> usize {
    cmsg_len
        .checked_sub(header_len)
        .map_or(0, |payload_bytes| payload_bytes / std::mem::size_of::<RawFd>())
}

/// Reads one message if one is waiting (never blocks for the first byte).
fn receive(sock: &mut UnixStream) -> std::io::Result<Option<Message>> {
    let fd = sock.as_raw_fd();
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd, no wait.
    if unsafe { libc::poll(&mut pfd, 1, 0) } <= 0 {
        return Ok(None);
    }
    let mut head = [0u8; 8];
    let mut fds = Vec::new();
    // The header with the fds (if any) attached to its first byte.
    let mut cmsg = [0u64; 16]; // room for CMSG_SPACE(16 fds), aligned
    let mut iov = libc::iovec {
        iov_base: head.as_mut_ptr().cast(),
        iov_len: 8,
    };
    // SAFETY: msghdr pointing at our buffers; recvmsg fills them.
    let n = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&cmsg) as _;
        let n = libc::recvmsg(fd, &mut msg, libc::MSG_CMSG_CLOEXEC);
        if n > 0 {
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let data = libc::CMSG_DATA(c) as *const RawFd;
                    let count = scm_rights_fd_count(
                        (*c).cmsg_len as usize,
                        libc::CMSG_LEN(0) as usize,
                    );
                    for i in 0..count {
                        fds.push(OwnedFd::from_raw_fd(std::ptr::read_unaligned(data.add(i))));
                    }
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        n
    };
    if n == 0 {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if (n as usize) < 8 {
        sock.read_exact(&mut head[n as usize..])?;
    }
    let kind = u32::from_le_bytes(head[0..4].try_into().unwrap());
    let size = u32::from_le_bytes(head[4..8].try_into().unwrap()) as usize;
    if size > 1 << 20 {
        return Err(std::io::Error::other(format!("message of {size} bytes")));
    }
    let mut payload = vec![0u8; size];
    sock.read_exact(&mut payload)?;
    Ok(Some(Message { kind, payload, fds }))
}

/// Sample range of the negotiated YUV stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum YuvRange {
    Full,
    Narrow,
}

fn caps_range(caps: &str) -> Option<YuvRange> {
    let value = caps
        .split(',')
        .find_map(|field| field.trim().strip_prefix("colorimetry=(string)"))?
        .trim_end_matches('\0')
        .trim_matches('"');
    match value.split(':').next()? {
        "1" | "sRGB" => Some(YuvRange::Full),
        "2" | "bt601" | "bt709" | "bt2020" | "bt2020-10" | "bt2100-pq" | "bt2100-hlg" => {
            Some(YuvRange::Narrow)
        }
        _ => None,
    }
}

#[cfg(test)]
fn packed_nv12_caps(caps: &str) -> Option<(u32, u32)> {
    match packed_video_caps(caps) {
        Some((GST_FORMAT_NV12, w, h)) => Some((w, h)),
        _ => None,
    }
}

fn packed_video_caps(caps: &str) -> Option<(i32, u32, u32)> {
    let mut fields = caps.trim_end_matches('\0').split(',').map(str::trim);
    if fields.next()? != "video/x-raw" {
        return None;
    }
    let mut width: u32 = 0;
    let mut height: u32 = 0;
    let mut format: Option<i32> = None;
    for field in fields {
        match field.split_once('=') {
            Some(("format", "(string)NV12")) => format = Some(GST_FORMAT_NV12),
            Some(("format", "(string)RGBA")) => format = Some(GST_FORMAT_RGBA),
            Some(("format", "(string)RGBx")) => format = Some(GST_FORMAT_RGBX),
            Some(("width", w)) => width = w.strip_prefix("(int)")?.parse().ok()?,
            Some(("height", h)) => height = h.strip_prefix("(int)")?.parse().ok()?,
            Some(("interlace-mode", mode)) if mode != "(string)progressive" => return None,
            _ => {}
        }
    }
    let fmt = format?;
    ((1..=8192).contains(&width) && (1..=8192).contains(&height))
        .then_some((fmt, width, height))
}

fn packed_nv12_layout(payload: &[u8], (width, height): (u32, u32)) -> Option<Layout> {
    // GStreamer may omit GstVideoMeta for default-layout shared memory. Accept a
    // single segment of exactly the negotiated NV12 size. DMA-BUF always needs meta.
    if payload.len() < 72 || payload[52] != 0 || payload[53] != 1 {
        return None;
    }
    let size = u64::from_le_bytes(payload[56..64].try_into().ok()?);
    let offset = u64::from_le_bytes(payload[64..72].try_into().ok()?);
    let stride = width.next_multiple_of(4);
    let luma_size = u64::from(stride) * u64::from(height.next_multiple_of(2));
    if size != luma_size * 3 / 2 {
        return None;
    }
    Some(Layout {
        id: u64::from_le_bytes(payload[0..8].try_into().ok()?),
        dmabuf: false,
        memories: vec![(offset, size)],
        format: GST_FORMAT_NV12,
        width,
        height,
        planes: vec![(0, stride as i32), (luma_size, stride as i32)],
    })
}

fn packed_rgba_layout(payload: &[u8], format: i32, (width, height): (u32, u32)) -> Option<Layout> {
    if payload.len() < 72 || payload[52] != 0 || payload[53] != 1 {
        return None;
    }
    let size = u64::from_le_bytes(payload[56..64].try_into().ok()?);
    let offset = u64::from_le_bytes(payload[64..72].try_into().ok()?);
    let stride = width.checked_mul(4)?;
    let expected = u64::from(stride).checked_mul(u64::from(height))?;
    if size != expected {
        return None;
    }
    Some(Layout {
        id: u64::from_le_bytes(payload[0..8].try_into().ok()?),
        dmabuf: false,
        memories: vec![(offset, size)],
        format,
        width,
        height,
        planes: vec![(0, stride as i32)],
    })
}

fn packed_video_layout(payload: &[u8], (format, width, height): (i32, u32, u32)) -> Option<Layout> {
    match format {
        GST_FORMAT_NV12 => packed_nv12_layout(payload, (width, height)),
        GST_FORMAT_RGBA | GST_FORMAT_RGBX => packed_rgba_layout(payload, format, (width, height)),
        _ => None,
    }
}

/// Locate a GstVideoMeta offset in the concatenated GstBuffer memories.
fn locate_plane(memories: &[(u64, u64)], mut offset: u64) -> Option<(usize, u64)> {
    for (index, &(_, len)) in memories.iter().enumerate() {
        if offset < len {
            return Some((index, offset));
        }
        offset -= len;
    }
    None
}

/// The client side of UxPlay's video socket, polled on the UI thread.
pub struct Mirror {
    path: PathBuf,
    sock: Option<UnixStream>,
    last_try: Option<Instant>,
    #[cfg(feature = "gpu")]
    gpu: Option<gpu::Converter>,
    #[cfg(feature = "gpu")]
    gpu_unavailable: bool,
    frames: u64,
    started: Option<Instant>,
    last_frame_at: Option<Instant>,
    paused: bool,
    /// The sender's picture's aspect ratio (None: the frame as it is).
    aspect: Option<f32>,
    range_override: Option<YuvRange>,
    caps_range: Option<YuvRange>,
    packed_caps: Option<(i32, u32, u32)>,
}

/// The part of a `w` x `h` frame that is picture, for the sender's aspect ratio: the decoder
/// pads to whole macroblocks on the right and at the bottom (an iPad upright: 556 of 560).
pub fn visible(w: u32, h: u32, aspect: Option<f32>) -> (u32, u32) {
    let Some(a) = aspect.filter(|a| *a > 0.0) else {
        return (w, h);
    };
    let vw = (h as f32 * a).round() as u32;
    let vh = (w as f32 / a).round() as u32;
    // Only small paddings: anything bigger is not padding (a stale ratio after a rotation).
    if vw < w && w - vw <= 16 {
        (vw, h)
    } else if vh < h && h - vh <= 16 {
        (w, vh)
    } else {
        (w, h)
    }
}

impl Mirror {
    pub fn new(path: PathBuf) -> Mirror {
        Mirror {
            path,
            sock: None,
            last_try: None,
            #[cfg(feature = "gpu")]
            gpu: None,
            #[cfg(feature = "gpu")]
            gpu_unavailable: false,
            frames: 0,
            started: None,
            last_frame_at: None,
            paused: false,
            aspect: None,
            range_override: None,
            caps_range: None,
            packed_caps: None,
        }
    }

    pub fn set_aspect(&mut self, a: f32) {
        if self.aspect != Some(a) {
            log::info!(event = "mirror", aspect = a; "mirroring: picture aspect {a:.4}");
            self.aspect = Some(a);
        }
    }

    /// Override the negotiated range for sources whose caps omit or misreport it.
    pub fn set_yuv_range(&mut self, range: Option<YuvRange>) {
        self.range_override = range;
    }

    pub fn connected(&self) -> bool {
        self.sock.is_some()
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Inform the stall watchdog whether video playback is intentionally paused.
    pub fn set_paused(&mut self, paused: bool) {
        if self.paused && !paused && self.frames > 0 {
            self.last_frame_at = Some(Instant::now());
        }
        self.paused = paused;
    }

    /// Connected this long and not one frame: the decoder is stuck (seen when a sender starts
    /// right after another one's session); the session has to be started again.
    pub fn stuck(&self, after: Duration) -> bool {
        self.frames == 0 && self.started.is_some_and(|t| t.elapsed() > after)
    }

    #[cfg(test)]
    pub(crate) fn force_stuck_for_test(&mut self) {
        self.frames = 0;
        self.started = Some(Instant::now() - Duration::from_secs(60));
    }

    /// True if at least one frame was drawn, playback is not paused, and no new frame arrived within `after`.
    pub fn frames_stalled(&self, after: Duration) -> bool {
        self.frames_stalled_at(Instant::now(), after)
    }

    fn frames_stalled_at(&self, now: Instant, after: Duration) -> bool {
        self.frames > 0
            && !self.paused
            && self
                .last_frame_at
                .is_some_and(|t| now.saturating_duration_since(t) > after)
    }

    /// Mirroring is on: connect (again every 20 ms until UxPlay's sink listens), take the
    /// waiting frames; the newest one converted (its image, width and height), if any. Call it
    /// often (every UI tick).
    pub fn poll(&mut self) -> Option<(slint::Image, u32, u32)> {
        if self.sock.is_none() {
            if self
                .last_try
                .is_some_and(|t| t.elapsed() < Duration::from_millis(20))
            {
                return None;
            }
            self.last_try = Some(Instant::now());
            match UnixStream::connect(&self.path) {
                Ok(s) => {
                    let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                    log::info!(event = "mirror", state = "connected"; "mirroring: video socket connected");
                    self.sock = Some(s);
                    self.frames = 0;
                    self.started = Some(Instant::now());
                    self.last_frame_at = None;
                    self.paused = false;
                }
                Err(_) => return None,
            }
        }
        // Everything waiting; only the newest frame is drawn, the others go back at once.
        let mut newest: Option<(Layout, Vec<OwnedFd>)> = None;
        loop {
            let sock = self.sock.as_mut()?;
            match receive(sock) {
                Ok(None) => break,
                Ok(Some(m)) => match m.kind {
                    CMD_NEW_BUFFER => match self.frame_layout(&m.payload) {
                        Some(l) => {
                            if let Some((old, _)) = newest.replace((l, m.fds)) {
                                self.release(old.id);
                            }
                        }
                        None => {
                            // Without a layout we cannot draw it; give it back.
                            if m.payload.len() >= 8 {
                                let id = u64::from_le_bytes(m.payload[0..8].try_into().unwrap());
                                self.release(id);
                            }
                            log::warn!("mirroring: a frame without GstVideoMeta (dropped)");
                        }
                    },
                    CMD_CAPS => {
                        let caps = String::from_utf8_lossy(&m.payload);
                        self.caps_range = caps_range(&caps);
                        self.packed_caps = packed_video_caps(&caps);
                        log::info!(event = "mirror", caps = caps.trim_end_matches('\0'); "mirroring: caps");
                    }
                    CMD_EOS => log::info!("mirroring: end of stream"),
                    _ => {}
                },
                Err(e) => {
                    self.disconnect(&format!("{e}"));
                    return None;
                }
            }
        }
        let (l, fds) = newest?;
        let (vw, vh) = visible(l.width, l.height, self.aspect);
        let img = self.draw(&l, &fds, vw, vh);
        drop(fds);
        self.release(l.id);
        img.map(|i| (i, vw, vh))
    }

    fn frame_layout(&self, payload: &[u8]) -> Option<Layout> {
        parse_new_buffer(payload).or_else(|| packed_video_layout(payload, self.packed_caps?))
    }

    fn draw(&mut self, l: &Layout, fds: &[OwnedFd], vw: u32, vh: u32) -> Option<slint::Image> {
        let valid_planes = (l.format == GST_FORMAT_NV12 && l.planes.len() == 2)
            || ((l.format == GST_FORMAT_RGBA || l.format == GST_FORMAT_RGBX)
                && l.planes.len() == 1);
        if !valid_planes
            || l.memories.len() != fds.len()
            || fds.is_empty()
            || !(1..=8192).contains(&l.width)
            || !(1..=8192).contains(&l.height)
        {
            log::warn!(
                "mirroring: frame not drawn (dma-buf {}, format {}, planes {})",
                l.dmabuf,
                l.format,
                l.planes.len()
            );
            return None;
        }
        let range = self
            .range_override
            .or(self.caps_range)
            .unwrap_or(if l.dmabuf {
                YuvRange::Full
            } else {
                YuvRange::Narrow
            });
        #[cfg(feature = "gpu")]
        {
            if !self.gpu_unavailable {
                if self.gpu.is_none() {
                    match gpu::Converter::new() {
                        Ok(c) => self.gpu = Some(c),
                        Err(e) => {
                            log::info!(
                                "mirroring: GPU converter unavailable ({e}); falling back to CPU NV12"
                            );
                            self.gpu_unavailable = true;
                        }
                    }
                }
                if let Some(converter) = self.gpu.as_mut() {
                    return match converter.convert(l, fds, vw, vh, range) {
                        Ok(img) => {
                            self.frames += 1;
                            self.last_frame_at = Some(Instant::now());
                            if self.frames == 1 {
                                log::info!(event = "mirror", width = l.width, height = l.height; "mirroring: first frame {}x{}", l.width, l.height);
                            }
                            Some(img)
                        }
                        Err(e) => {
                            log::warn!("mirroring: {e}");
                            None
                        }
                    };
                }
            }
        }
        let img = cpu::convert(l, fds, vw, vh, range)?;
        self.frames += 1;
        self.last_frame_at = Some(Instant::now());
        if self.frames == 1 {
            log::info!(event = "mirror", width = l.width, height = l.height; "mirroring: first frame {}x{}", l.width, l.height);
        }
        Some(img)
    }

    fn release(&mut self, id: u64) {
        if let Some(s) = self.sock.as_mut() {
            use std::io::Write;
            if let Err(e) = s.write_all(&release_message(id)) {
                self.disconnect(&format!("release: {e}"));
            }
        }
    }

    /// Mirroring is over (or the socket broke).
    pub fn disconnect(&mut self, why: &str) {
        self.caps_range = None;
        self.last_frame_at = None;
        self.paused = false;
        self.packed_caps = None;
        if self.sock.take().is_some() {
            let secs = self.started.map_or(0.0, |t| t.elapsed().as_secs_f32());
            log::info!(event = "mirror", state = "closed", frames = self.frames; "mirroring: video socket closed ({why}), {} frames in {secs:.0} s", self.frames);
        }
    }
}

#[cfg(feature = "gpu")]
mod gpu {
    use super::{Layout, YuvRange, locate_plane};
    use crate::ui::webview::gl::egl::{self, Api, EGLDisplay, GLuint};
    use std::ffi::c_void;
    use std::os::fd::{AsRawFd, OwnedFd};

    const VS: &str = "attribute vec2 pos;\nuniform vec2 scale;\nvarying vec2 uv;\nvoid main() {\n  uv = (pos * 0.5 + 0.5) * scale;\n  gl_Position = vec4(pos, 0.0, 1.0);\n}\n";
    const FS: &str = "#extension GL_OES_EGL_image_external : require\nprecision mediump float;\nuniform samplerExternalOES tex;\nvarying vec2 uv;\nvoid main() {\n  gl_FragColor = vec4(texture2D(tex, uv).rgb, 1.0);\n}\n";

    const SHM_FS: &str = r#"
precision mediump float;
uniform sampler2D tex_y;
uniform sampler2D tex_uv;
uniform vec2 pitches;
uniform float narrow;
varying vec2 uv;
void main() {
    float y = texture2D(tex_y, vec2(uv.x * pitches.x, uv.y)).r;
    vec2 c = texture2D(tex_uv, vec2(uv.x * pitches.y, uv.y)).ra - vec2(128.0 / 255.0);
    y = mix(y, (y - 16.0 / 255.0) * (255.0 / 219.0), narrow);
    c *= mix(1.0, 255.0 / 224.0, narrow);
    gl_FragColor = vec4(y + 1.5748 * c.y, y - 0.1873 * c.x - 0.4681 * c.y,
                       y + 1.8556 * c.x, 1.0);
}
"#;
    const GL_LUMINANCE: u32 = 0x1909;
    const GL_LUMINANCE_ALPHA: u32 = 0x190a;
    const GL_UNPACK_ALIGNMENT: u32 = 0x0cf5;
    type PixelStore = unsafe extern "C" fn(u32, i32);

    /// NV12 dma-buf → RGBA texture, in Slint's own context (current on the UI thread).
    pub struct Converter {
        api: Api,
        dpy: EGLDisplay,
        program: Option<GLuint>,
        shm: Option<Shm>,
        fbo: GLuint,
        /// Two targets in turn: the image changes every frame, so Slint draws it again.
        targets: [GLuint; 2],
        next: usize,
        size: (u32, u32),
    }

    struct Shm {
        program: GLuint,
        textures: [GLuint; 2],
        pixel_store: PixelStore,
    }

    type GetCurrent = unsafe extern "C" fn() -> *mut c_void;

    impl Converter {
        pub fn new() -> Result<Converter, String> {
            let api = Api::load()?;
            // SAFETY: dlsym of eglGetCurrentDisplay (EGL 1.4, this signature) in the libEGL
            // Slint already loaded.
            let dpy = unsafe {
                let h = libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD);
                if h.is_null() {
                    return Err("libEGL.so.1 not loaded (not the GPU renderer?)".into());
                }
                let p = libc::dlsym(h, c"eglGetCurrentDisplay".as_ptr());
                if p.is_null() {
                    return Err("eglGetCurrentDisplay missing".into());
                }
                std::mem::transmute::<*mut c_void, GetCurrent>(p)()
            };
            if dpy.is_null() {
                return Err(
                    "no current EGL display on the UI thread (not the GPU renderer?)".into(),
                );
            }
            let gl = &api.gl;
            let (mut fbo, mut targets) = (0, [0; 2]);
            // SAFETY: GL calls on the current context.
            unsafe {
                (gl.glGenFramebuffers)(1, &mut fbo);
                (gl.glGenTextures)(2, targets.as_mut_ptr());
                for t in targets {
                    (gl.glBindTexture)(egl::GL_TEXTURE_2D, t);
                    (gl.glTexParameteri)(
                        egl::GL_TEXTURE_2D,
                        egl::GL_TEXTURE_MIN_FILTER,
                        egl::GL_LINEAR,
                    );
                    (gl.glTexParameteri)(
                        egl::GL_TEXTURE_2D,
                        egl::GL_TEXTURE_MAG_FILTER,
                        egl::GL_LINEAR,
                    );
                    (gl.glTexParameteri)(
                        egl::GL_TEXTURE_2D,
                        egl::GL_TEXTURE_WRAP_S,
                        egl::GL_CLAMP_TO_EDGE,
                    );
                    (gl.glTexParameteri)(
                        egl::GL_TEXTURE_2D,
                        egl::GL_TEXTURE_WRAP_T,
                        egl::GL_CLAMP_TO_EDGE,
                    );
                }
                (gl.glBindTexture)(egl::GL_TEXTURE_2D, 0);
            }
            log::info!(
                "mirroring: converting frames on the GPU ({})",
                api.gl_string(egl::GL_RENDERER)
            );
            Ok(Converter {
                api,
                dpy,
                program: None,
                shm: None,
                fbo,
                targets,
                next: 0,
                size: (0, 0),
            })
        }

        /// Converts the frame's top left `vw` x `vh` (the picture without the padding).
        pub fn convert(
            &mut self,
            l: &Layout,
            fds: &[OwnedFd],
            vw: u32,
            vh: u32,
            range: YuvRange,
        ) -> Result<slint::Image, String> {
            let gl = &self.api.gl;
            if !l.dmabuf && l.format != super::GST_FORMAT_NV12 {
                let target = self.targets[self.next];
                self.next = 1 - self.next;
                let plane = PlaneUpload::map(l, fds, 0, l.width, l.height, 4)?;
                let mut packed_scratch = Vec::new();
                let upload_ptr = if plane.pitch == l.width as i32 {
                    plane.map.as_ptr()
                } else {
                    let row_bytes = (l.width as usize) * 4;
                    let src_stride = (plane.pitch as usize) * 4;
                    packed_scratch.reserve_exact(row_bytes * l.height as usize);
                    for row in 0..l.height as usize {
                        let start = row * src_stride;
                        packed_scratch.extend_from_slice(&plane.map[start..start + row_bytes]);
                    }
                    packed_scratch.as_ptr()
                };
                // SAFETY: GL calls on the current context; `plane.map` or `packed_scratch` stays live.
                let result = unsafe {
                    let mut err = (gl.glGetError)();
                    if err == 0 {
                        (gl.glActiveTexture)(egl::GL_TEXTURE0);
                        (gl.glBindTexture)(egl::GL_TEXTURE_2D, target);
                        (gl.glTexImage2D)(
                            egl::GL_TEXTURE_2D,
                            0,
                            egl::GL_RGBA as i32,
                            l.width as i32,
                            l.height as i32,
                            0,
                            egl::GL_RGBA,
                            egl::GL_UNSIGNED_BYTE,
                            upload_ptr.cast(),
                        );
                        (gl.glBindTexture)(egl::GL_TEXTURE_2D, 0);
                        self.size = (l.width, l.height);
                        err = (gl.glGetError)();
                    }
                    err
                };
                if result != 0 {
                    return Err(format!("RGBA SHM upload failed (GL 0x{result:x})"));
                }
                let id = std::num::NonZeroU32::new(target).ok_or("no texture")?;
                // SAFETY: a GL_TEXTURE_2D of the context Slint renders with, alive with the converter.
                return Ok(unsafe {
                    slint::BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture(
                        id,
                        (l.width, l.height).into(),
                    )
                }
                .origin(slint::BorrowedOpenGLTextureOrigin::TopLeft)
                .build());
            }

            let (program, image, external) = if l.dmabuf {
                let program = match self.program {
                    Some(program) => program,
                    None => *self
                        .program
                        .insert(egl::program(&self.api, VS, FS, &["pos"])?),
                };
                let image = self.import_dma(l, fds, range)?;
                let mut texture = 0;
                // SAFETY: the EGL image and Slint's current GL context are live.
                unsafe {
                    (gl.glGenTextures)(1, &mut texture);
                    (gl.glActiveTexture)(egl::GL_TEXTURE0);
                    (gl.glBindTexture)(egl::GL_TEXTURE_EXTERNAL_OES, texture);
                    texture_parameters(gl, egl::GL_TEXTURE_EXTERNAL_OES);
                    (gl.glGetError)();
                    (gl.glEGLImageTargetTexture2DOES)(egl::GL_TEXTURE_EXTERNAL_OES, image);
                }
                (program, image, Some(texture))
            } else {
                let shm = match &mut self.shm {
                    Some(shm) => shm,
                    None => self.shm.insert(Shm::new(&self.api)?),
                };
                shm.upload(gl, l, fds, range)?;
                (shm.program, std::ptr::null_mut(), None)
            };

            let target = self.targets[self.next];
            self.next = 1 - self.next;
            let quad: [f32; 8] = [-1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0];
            // SAFETY: GL calls on the current context. Restore the viewport and framebuffer.
            let result = unsafe {
                let mut err = (gl.glGetError)();
                if err == 0 {
                    let (mut old_fbo, mut vp) = (0, [0i32; 4]);
                    (gl.glGetIntegerv)(egl::GL_FRAMEBUFFER_BINDING, &mut old_fbo);
                    (gl.glGetIntegerv)(egl::GL_VIEWPORT, vp.as_mut_ptr());
                    (gl.glActiveTexture)(egl::GL_TEXTURE0);
                    if self.size != (vw, vh) {
                        for t in self.targets {
                            (gl.glBindTexture)(egl::GL_TEXTURE_2D, t);
                            (gl.glTexImage2D)(
                                egl::GL_TEXTURE_2D,
                                0,
                                egl::GL_RGBA as i32,
                                vw as i32,
                                vh as i32,
                                0,
                                egl::GL_RGBA,
                                egl::GL_UNSIGNED_BYTE,
                                std::ptr::null(),
                            );
                        }
                        (gl.glBindTexture)(egl::GL_TEXTURE_2D, 0);
                        self.size = (vw, vh);
                    }
                    if external.is_none() {
                        let shm = self.shm.as_ref().unwrap();
                        (gl.glBindTexture)(egl::GL_TEXTURE_2D, shm.textures[0]);
                    }
                    (gl.glBindFramebuffer)(egl::GL_FRAMEBUFFER, self.fbo);
                    (gl.glFramebufferTexture2D)(
                        egl::GL_FRAMEBUFFER,
                        egl::GL_COLOR_ATTACHMENT0,
                        egl::GL_TEXTURE_2D,
                        target,
                        0,
                    );
                    if (gl.glCheckFramebufferStatus)(egl::GL_FRAMEBUFFER)
                        == egl::GL_FRAMEBUFFER_COMPLETE
                    {
                        (gl.glViewport)(0, 0, vw as i32, vh as i32);
                        (gl.glDisable)(egl::GL_BLEND);
                        (gl.glDisable)(egl::GL_SCISSOR_TEST);
                        (gl.glDisable)(egl::GL_STENCIL_TEST);
                        (gl.glDisable)(egl::GL_CULL_FACE);
                        (gl.glUseProgram)(program);
                        if external.is_some() {
                            (gl.glUniform1i)(
                                (gl.glGetUniformLocation)(program, c"tex".as_ptr()),
                                0,
                            );
                        }
                        (gl.glUniform2f)(
                            (gl.glGetUniformLocation)(program, c"scale".as_ptr()),
                            vw as f32 / l.width as f32,
                            vh as f32 / l.height as f32,
                        );
                        (gl.glBindBuffer)(egl::GL_ARRAY_BUFFER, 0);
                        (gl.glVertexAttribPointer)(0, 2, egl::GL_FLOAT, 0, 8, quad.as_ptr().cast());
                        (gl.glEnableVertexAttribArray)(0);
                        (gl.glDrawArrays)(egl::GL_TRIANGLE_STRIP, 0, 4);
                        (gl.glDisableVertexAttribArray)(0);
                        (gl.glUseProgram)(0);
                        (gl.glEnable)(egl::GL_BLEND);
                        err = (gl.glGetError)();
                    } else {
                        err = 1;
                    }
                    (gl.glBindFramebuffer)(egl::GL_FRAMEBUFFER, old_fbo as GLuint);
                    (gl.glViewport)(vp[0], vp[1], vp[2], vp[3]);
                }
                if let Some(texture) = external {
                    (gl.glBindTexture)(egl::GL_TEXTURE_EXTERNAL_OES, 0);
                    (gl.glDeleteTextures)(1, &texture);
                    (gl.glFlush)();
                    (self.api.ext.eglDestroyImageKHR)(self.dpy, image);
                } else {
                    (gl.glActiveTexture)(egl::GL_TEXTURE0 + 1);
                    (gl.glBindTexture)(egl::GL_TEXTURE_2D, 0);
                    (gl.glActiveTexture)(egl::GL_TEXTURE0);
                    (gl.glBindTexture)(egl::GL_TEXTURE_2D, 0);
                }
                err
            };
            if result != 0 {
                return Err(format!("NV12 → RGBA failed (GL 0x{result:x})"));
            }
            let id = std::num::NonZeroU32::new(target).ok_or("no texture")?;
            // SAFETY: a GL_TEXTURE_2D of the context Slint renders with, alive with the converter.
            Ok(unsafe {
                slint::BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture(id, (vw, vh).into())
            }
            .origin(slint::BorrowedOpenGLTextureOrigin::TopLeft)
            .build())
        }

        fn import_dma(
            &self,
            l: &Layout,
            fds: &[OwnedFd],
            range: YuvRange,
        ) -> Result<egl::EGLImage, String> {
            let is_nv12 = l.format == super::GST_FORMAT_NV12;
            let fourcc = if is_nv12 {
                super::FOURCC_NV12
            } else {
                super::FOURCC_XBGR8888
            };
            let mut attributes = vec![
                egl::EGL_WIDTH,
                l.width as i32,
                egl::EGL_HEIGHT,
                l.height as i32,
                egl::EGL_LINUX_DRM_FOURCC_EXT,
                fourcc as i32,
            ];
            const PLANES: [[i32; 3]; 2] = [[0x3272, 0x3273, 0x3274], [0x3275, 0x3276, 0x3277]];
            for (&(offset, stride), keys) in l.planes.iter().zip(PLANES) {
                let (i, offset) =
                    locate_plane(&l.memories, offset).ok_or("bad dma-buf plane offset")?;
                let offset = l.memories[i]
                    .0
                    .checked_add(offset)
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or("bad dma-buf fd offset")?;
                attributes.extend_from_slice(&[
                    keys[0],
                    fds[i].as_raw_fd(),
                    keys[1],
                    offset,
                    keys[2],
                    stride,
                ]);
            }
            if is_nv12 {
                attributes.extend_from_slice(&[
                    egl::EGL_YUV_COLOR_SPACE_HINT_EXT,
                    egl::EGL_ITU_REC709_EXT,
                    egl::EGL_SAMPLE_RANGE_HINT_EXT,
                    match range {
                        YuvRange::Full => egl::EGL_YUV_FULL_RANGE_EXT,
                        YuvRange::Narrow => egl::EGL_YUV_NARROW_RANGE_EXT,
                    },
                ]);
            }
            attributes.push(egl::EGL_NONE);
            // SAFETY: attribute list terminated by EGL_NONE; EGL dups the fds.
            let image = unsafe {
                (self.api.ext.eglCreateImageKHR)(
                    self.dpy,
                    std::ptr::null_mut(),
                    egl::EGL_LINUX_DMA_BUF_EXT,
                    std::ptr::null_mut(),
                    attributes.as_ptr(),
                )
            };
            if image.is_null() {
                let kind = if is_nv12 { "NV12" } else { "XBGR8888" };
                return Err(format!("eglCreateImageKHR({kind}): {}", self.api.error()));
            }
            Ok(image)
        }
    }

    // SAFETY: the caller has a current GL context and the appropriate texture bound.
    unsafe fn texture_parameters(gl: &egl::Gl, target: u32) {
        unsafe {
            (gl.glTexParameteri)(target, egl::GL_TEXTURE_MIN_FILTER, egl::GL_LINEAR);
            (gl.glTexParameteri)(target, egl::GL_TEXTURE_MAG_FILTER, egl::GL_LINEAR);
            (gl.glTexParameteri)(target, egl::GL_TEXTURE_WRAP_S, egl::GL_CLAMP_TO_EDGE);
            (gl.glTexParameteri)(target, egl::GL_TEXTURE_WRAP_T, egl::GL_CLAMP_TO_EDGE);
        }
    }

    impl Shm {
        fn new(api: &Api) -> Result<Self, String> {
            let mut textures = [0; 2];
            // SAFETY: resolve a GLES 2 core function with its specified signature.
            let pixel_store = unsafe {
                let p = (api.egl.eglGetProcAddress)(c"glPixelStorei".as_ptr());
                if p.is_null() {
                    return Err("glPixelStorei missing".into());
                }
                std::mem::transmute::<*mut c_void, PixelStore>(p)
            };
            let program = egl::program(api, VS, SHM_FS, &["pos"])?;
            // SAFETY: current GL context.
            unsafe { (api.gl.glGenTextures)(2, textures.as_mut_ptr()) };
            Ok(Self {
                program,
                textures,
                pixel_store,
            })
        }

        fn upload(
            &self,
            gl: &egl::Gl,
            l: &Layout,
            fds: &[OwnedFd],
            range: YuvRange,
        ) -> Result<(), String> {
            let planes = [
                PlaneUpload::map(l, fds, 0, l.width, l.height, 1)?,
                PlaneUpload::map(l, fds, 1, l.width.div_ceil(2), l.height.div_ceil(2), 2)?,
            ];
            // SAFETY: planes cover all uploaded rows and stay mapped until GL copies the data.
            unsafe {
                let mut alignment = 0;
                (gl.glGetIntegerv)(GL_UNPACK_ALIGNMENT, &mut alignment);
                (self.pixel_store)(GL_UNPACK_ALIGNMENT, 1);
                (gl.glGetError)();
                for (i, (plane, format)) in planes
                    .iter()
                    .zip([GL_LUMINANCE, GL_LUMINANCE_ALPHA])
                    .enumerate()
                {
                    (gl.glActiveTexture)(egl::GL_TEXTURE0 + i as u32);
                    (gl.glBindTexture)(egl::GL_TEXTURE_2D, self.textures[i]);
                    texture_parameters(gl, egl::GL_TEXTURE_2D);
                    (gl.glTexImage2D)(
                        egl::GL_TEXTURE_2D,
                        0,
                        format as i32,
                        plane.pitch,
                        plane.rows,
                        0,
                        format,
                        egl::GL_UNSIGNED_BYTE,
                        plane.map.as_ptr().cast(),
                    );
                }
                (self.pixel_store)(GL_UNPACK_ALIGNMENT, alignment);
                (gl.glUseProgram)(self.program);
                (gl.glUniform1i)(
                    (gl.glGetUniformLocation)(self.program, c"tex_y".as_ptr()),
                    0,
                );
                (gl.glUniform1i)(
                    (gl.glGetUniformLocation)(self.program, c"tex_uv".as_ptr()),
                    1,
                );
                (gl.glUniform2f)(
                    (gl.glGetUniformLocation)(self.program, c"pitches".as_ptr()),
                    l.width as f32 / planes[0].pitch as f32,
                    l.width.div_ceil(2) as f32 / planes[1].pitch as f32,
                );
                let narrow = if range == YuvRange::Narrow { 1.0 } else { 0.0 };
                (gl.glUniform1f)(
                    (gl.glGetUniformLocation)(self.program, c"narrow".as_ptr()),
                    narrow,
                );
                (gl.glUseProgram)(0);
            }
            Ok(())
        }
    }

    struct PlaneUpload {
        map: memmap2::Mmap,
        pitch: i32,
        rows: i32,
    }

    impl PlaneUpload {
        fn map(
            l: &Layout,
            fds: &[OwnedFd],
            i: usize,
            width: u32,
            rows: u32,
            bytes_per_texel: u32,
        ) -> Result<Self, String> {
            let (offset, stride) = l.planes[i];
            let stride = u32::try_from(stride).map_err(|_| "negative NV12 stride")?;
            let pitch = stride / bytes_per_texel;
            if pitch < width || !stride.is_multiple_of(bytes_per_texel) || pitch > 8192 {
                return Err("invalid NV12 stride".into());
            }
            let (fd_index, offset) =
                locate_plane(&l.memories, offset).ok_or("bad NV12 plane offset")?;
            let (base, len) = l.memories[fd_index];
            let size = u64::from(stride) * u64::from(rows);
            if size > len - offset {
                return Err("short NV12 plane".into());
            }
            let offset = base.checked_add(offset).ok_or("invalid NV12 fd offset")?;
            let fd = &fds[fd_index];
            // SAFETY: fstat writes to a valid stat structure; fd stays open with this frame.
            let file_size = unsafe {
                let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
                if libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) != 0 {
                    return Err(std::io::Error::last_os_error().to_string());
                }
                stat.assume_init().st_size.max(0) as u64
            };
            if size > file_size.saturating_sub(offset) {
                return Err("short NV12 shared memory fd".into());
            }
            // SAFETY: unixfdsink holds the memfd and its contents until RELEASE_BUFFER.
            let map = unsafe {
                memmap2::MmapOptions::new()
                    .offset(offset)
                    .len(size as usize)
                    .map(fd)
            }
            .map_err(|e| format!("mapping NV12 shared memory: {e}"))?;
            Ok(Self {
                map,
                pitch: pitch as i32,
                rows: rows as i32,
            })
        }
    }
    #[cfg(test)]
    #[test]
    fn maps_padded_shm_planes_and_rejects_truncation() {
        use std::io::Write;
        use std::os::fd::FromRawFd;

        // SAFETY: on success the returned fd belongs to this test.
        let fd = unsafe { libc::memfd_create(c"nv12-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        let bytes: Vec<u8> = (0..20).collect();
        file.write_all(&bytes).unwrap();
        let l = Layout {
            id: 1,
            dmabuf: false,
            memories: vec![(4, 16)],
            format: super::GST_FORMAT_NV12,
            width: 2,
            height: 2,
            planes: vec![(0, 4), (12, 4)],
        };
        let fds = [file.into()];
        let y = PlaneUpload::map(&l, &fds, 0, 2, 2, 1).unwrap();
        let uv = PlaneUpload::map(&l, &fds, 1, 1, 1, 2).unwrap();
        assert_eq!(&y.map[..], &bytes[4..12]);
        assert_eq!(&uv.map[..], &bytes[16..20]);
        assert_eq!((y.pitch, uv.pitch), (4, 2));
        assert!(PlaneUpload::map(&l, &fds, 1, 1, 2, 2).is_err());
    }
}

pub use cpu::nv12_to_rgba_buffer;

mod cpu {
    use super::{Layout, YuvRange, locate_plane};
    use std::os::fd::{AsRawFd, OwnedFd};

    /// RAII read-only shared mapping of a memfd/SHM file descriptor from offset 0.
    struct MappedFd {
        ptr: *mut libc::c_void,
        len: usize,
    }

    impl MappedFd {
        fn map(fd: &OwnedFd) -> Option<Self> {
            let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: `stat` is valid uninitialized storage and `fd` stays open across the call.
            if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
                log::warn!("mirroring: fstat failed: {}", std::io::Error::last_os_error());
                return None;
            }
            // SAFETY: `fstat` succeeded above.
            let st_size = unsafe { stat.assume_init() }.st_size;
            let len = usize::try_from(st_size).ok().filter(|&n| n > 0)?;
            // SAFETY: `fd` is open and mapped read-only across `len` bytes from offset 0.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED || ptr.is_null() {
                log::warn!("mirroring: mmap failed: {}", std::io::Error::last_os_error());
                return None;
            }
            Some(Self { ptr, len })
        }

        fn as_slice(&self) -> &[u8] {
            // SAFETY: `ptr` is non-null and valid for `len` read-only bytes until `Drop`.
            unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
        }
    }

    impl Drop for MappedFd {
        fn drop(&mut self) {
            // SAFETY: `ptr` and `len` were returned by `libc::mmap`.
            unsafe {
                let _ = libc::munmap(self.ptr, self.len);
            }
        }
    }

    /// Convert BT.709 NV12 planes (`Y` + interleaved `UV`) cropped to `width x height` into RGBA8.
    pub fn nv12_to_rgba_buffer(
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        width: u32,
        height: u32,
        range: YuvRange,
    ) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
        if !(1..=8192).contains(&width) || !(1..=8192).contains(&height) {
            return None;
        }
        let w = width as usize;
        let h = height as usize;
        let uv_w = width.div_ceil(2) as usize;
        let uv_h = height.div_ceil(2) as usize;
        if y_stride < w || uv_stride < uv_w.checked_mul(2)? {
            return None;
        }
        let y_needed = y_stride.checked_mul(h)?;
        let uv_needed = uv_stride.checked_mul(uv_h)?;
        if y_plane.len() < y_needed || uv_plane.len() < uv_needed {
            return None;
        }

        let (y_off, y_scale, uv_scale) = match range {
            YuvRange::Full => (0.0_f32, 1.0_f32 / 255.0, 1.0_f32 / 255.0),
            YuvRange::Narrow => (16.0_f32, 1.0_f32 / 219.0, 1.0_f32 / 224.0),
        };

        let mut out = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(width, height);
        let pixels = out.make_mut_slice();
        for row in 0..h {
            let y_row = &y_plane[row * y_stride..row * y_stride + w];
            let uv_row = &uv_plane[(row / 2) * uv_stride..(row / 2) * uv_stride + uv_w * 2];
            let dst_row = &mut pixels[row * w..(row + 1) * w];
            for (col, (&y_raw, dst)) in y_row.iter().zip(dst_row.iter_mut()).enumerate() {
                let uv_idx = (col / 2) * 2;
                let u = (uv_row[uv_idx] as f32 - 128.0) * uv_scale;
                let v = (uv_row[uv_idx + 1] as f32 - 128.0) * uv_scale;
                let y = (y_raw as f32 - y_off) * y_scale;
                let r = ((y + 1.5748 * v).clamp(0.0, 1.0) * 255.0).round() as u8;
                let g = ((y - 0.1873 * u - 0.4681 * v).clamp(0.0, 1.0) * 255.0).round() as u8;
                let b = ((y + 1.8556 * u).clamp(0.0, 1.0) * 255.0).round() as u8;
                *dst = slint::Rgba8Pixel { r, g, b, a: 255 };
            }
        }
        Some(out)
    }

    pub(super) fn convert(
        l: &Layout,
        fds: &[OwnedFd],
        vw: u32,
        vh: u32,
        range: YuvRange,
    ) -> Option<slint::Image> {
        if l.dmabuf {
            log::warn!("mirroring: dma-buf frame dropped (no GPU renderer)");
            return None;
        }
        if vw == 0 || vh == 0 || vw > l.width || vh > l.height {
            return None;
        }
        if l.format == super::GST_FORMAT_RGBA || l.format == super::GST_FORMAT_RGBX {
            let stride = usize::try_from(l.planes.first()?.1).ok()?;
            let min_stride = (l.width as usize).checked_mul(4)?;
            if stride < min_stride {
                return None;
            }
            let (fd_idx, mem_off) = locate_plane(&l.memories, l.planes[0].0)?;
            let mem = *l.memories.get(fd_idx)?;
            let needed = stride.checked_mul(vh as usize)?;
            if mem_off.checked_add(needed as u64)? > mem.1 {
                log::warn!("mirroring: RGBA/RGBx plane exceeds GstMemory bounds");
                return None;
            }
            let map = MappedFd::map(fds.get(fd_idx)?)?;
            let fd_off = usize::try_from(mem.0.checked_add(mem_off)?).ok()?;
            let end = fd_off.checked_add(needed)?;
            let slice = map.as_slice().get(fd_off..end)?;
            let w = vw as usize;
            let h = vh as usize;
            let force_opaque = l.format == super::GST_FORMAT_RGBX;
            let mut out = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(vw, vh);
            let pixels = out.make_mut_slice();
            for row in 0..h {
                let src_row = &slice[row * stride..row * stride + w * 4];
                let dst_row = &mut pixels[row * w..(row + 1) * w];
                for (px, dst) in src_row.chunks_exact(4).zip(dst_row.iter_mut()) {
                    *dst = slint::Rgba8Pixel {
                        r: px[0],
                        g: px[1],
                        b: px[2],
                        a: if force_opaque { 255 } else { px[3] },
                    };
                }
            }
            return Some(slint::Image::from_rgba8(out));
        }

        let y_stride = usize::try_from(l.planes[0].1).ok()?;
        let uv_stride = usize::try_from(l.planes[1].1).ok()?;
        let min_uv_stride = (l.width.div_ceil(2) as usize).checked_mul(2)?;
        if y_stride < l.width as usize || uv_stride < min_uv_stride {
            return None;
        }

        let (y_fd_idx, y_mem_off) = locate_plane(&l.memories, l.planes[0].0)?;
        let (uv_fd_idx, uv_mem_off) = locate_plane(&l.memories, l.planes[1].0)?;
        let y_mem = *l.memories.get(y_fd_idx)?;
        let uv_mem = *l.memories.get(uv_fd_idx)?;

        let y_bytes = y_stride.checked_mul(vh as usize)?;
        let uv_bytes = uv_stride.checked_mul(vh.div_ceil(2) as usize)?;
        if y_mem_off.checked_add(y_bytes as u64)? > y_mem.1
            || uv_mem_off.checked_add(uv_bytes as u64)? > uv_mem.1
        {
            log::warn!("mirroring: NV12 plane exceeds GstMemory bounds");
            return None;
        }

        let y_map = MappedFd::map(fds.get(y_fd_idx)?)?;
        let uv_map_owned = if uv_fd_idx == y_fd_idx {
            None
        } else {
            Some(MappedFd::map(fds.get(uv_fd_idx)?)?)
        };
        let uv_map = uv_map_owned.as_ref().unwrap_or(&y_map);

        let y_fd_off = usize::try_from(y_mem.0.checked_add(y_mem_off)?).ok()?;
        let y_end = y_fd_off.checked_add(y_bytes)?;
        let y_slice = y_map.as_slice().get(y_fd_off..y_end)?;

        let uv_fd_off = usize::try_from(uv_mem.0.checked_add(uv_mem_off)?).ok()?;
        let uv_end = uv_fd_off.checked_add(uv_bytes)?;
        let uv_slice = uv_map.as_slice().get(uv_fd_off..uv_end)?;

        let buf = nv12_to_rgba_buffer(y_slice, y_stride, uv_slice, uv_stride, vw, vh, range)?;
        Some(slint::Image::from_rgba8(buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_default_layout_shared_memory_without_video_meta() {
        let caps = "video/x-raw, format=(string)NV12, width=(int)641, height=(int)359";
        let dimensions = packed_nv12_caps(caps).unwrap();
        let mut payload = [0; 72];
        payload[53] = 1;
        let luma = 644 * 360_u64;
        payload[56..64].copy_from_slice(&(luma * 3 / 2).to_le_bytes());
        let layout = packed_nv12_layout(&payload, dimensions).unwrap();
        assert_eq!(layout.planes, [(0, 644), (luma, 644)]);
        // Also accept shared-memory buffers carrying trailing non-video metadata.
        let mut with_meta = Vec::from(payload);
        with_meta[54] = 1;
        with_meta.extend_from_slice(&[0u8; 16]);
        let layout_with_meta = packed_nv12_layout(&with_meta, dimensions).unwrap();
        assert_eq!(layout_with_meta.planes, [(0, 644), (luma, 644)]);
        payload[52] = MEMORY_DMABUF;
        assert!(packed_nv12_layout(&payload, dimensions).is_none());
        payload[52] = 0;
        payload[56] -= 1;
        assert!(packed_nv12_layout(&payload, dimensions).is_none());
        assert!(packed_nv12_caps(&caps.replace("NV12", "RGBA")).is_none());
    }

    /// NEW_BUFFER as unixfdsink sent it for a 1280x592 frame from venus (captured on the device).
    fn sample() -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&0x1122u64.to_le_bytes()); // id
        p.extend_from_slice(&[0u8; 40]); // pts, dts, duration, offset, offset_end
        p.extend_from_slice(&0u32.to_le_bytes()); // flags
        p.push(MEMORY_DMABUF);
        p.push(1); // n_memory
        p.extend_from_slice(&1u16.to_le_bytes()); // n_meta
        p.extend_from_slice(&1_167_360u64.to_le_bytes()); // size
        p.extend_from_slice(&0u64.to_le_bytes()); // offset
        let body = hex(
            "0000000017000000000500005002000002000000000000000000000000e00b00000000000005000000050000000000001000000000000000000000000000000000000000",
        );
        let name = b"GstVideoMeta";
        let total = 8 + name.len() + 2 + body.len();
        p.extend_from_slice(&(total as u32).to_le_bytes());
        p.extend_from_slice(&(name.len() as u32).to_le_bytes());
        p.extend_from_slice(name);
        p.push(0);
        p.push(0); // version
        p.extend_from_slice(&body);
        p
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn a_venus_frame() {
        let l = parse_new_buffer(&sample()).unwrap();
        assert_eq!(l.id, 0x1122);
        assert!(l.dmabuf);
        assert_eq!(l.memories, vec![(0, 1_167_360)]);
        assert_eq!((l.format, l.width, l.height), (GST_FORMAT_NV12, 1280, 592));
        // The chroma plane after 608 padded rows.
        assert_eq!(l.planes, vec![(0, 1280), (1280 * 608, 1280)]);
    }

    #[test]
    fn no_meta_no_layout() {
        let mut p = sample();
        p[54] = 0; // n_meta
        assert_eq!(parse_new_buffer(&p), None);
        assert_eq!(parse_new_buffer(&[0u8; 20]), None);
    }

    #[test]
    fn padding_cropped() {
        // An iPad upright: 556 of a 560 frame.
        assert_eq!(visible(560, 800, Some(1112.0 / 1600.0)), (556, 800));
        assert_eq!(visible(1280, 592, Some(1280.0 / 590.0)), (1280, 590));
        assert_eq!(visible(368, 800, None), (368, 800));
        // A ratio from before a rotation: left alone.
        assert_eq!(visible(1280, 592, Some(368.0 / 800.0)), (1280, 592));
    }

    #[test]
    fn shm_plane_offsets_and_stream_range() {
        let mut payload = sample();
        payload[52] = 0; // MEMORY_TYPE_DEFAULT
        assert!(!parse_new_buffer(&payload).unwrap().dmabuf);
        let memories = [(16, 32), (8, 24)];
        assert_eq!(locate_plane(&memories, 4), Some((0, 4)));
        assert_eq!(locate_plane(&memories, 36), Some((1, 4)));
        assert_eq!(locate_plane(&memories, 56), None);
        assert_eq!(
            caps_range("video/x-raw, colorimetry=(string)1:3:5:1"),
            Some(YuvRange::Full)
        );
        assert_eq!(
            caps_range("video/x-raw, colorimetry=(string)bt709\0"),
            Some(YuvRange::Narrow)
        );
        assert_eq!(
            caps_range("video/x-raw, colorimetry=(string)2:3:5:1"),
            Some(YuvRange::Narrow)
        );
        assert_eq!(caps_range("video/x-raw"), None);
    }

    #[test]
    fn release() {
        let m = release_message(7);
        assert_eq!(&m[0..8], &[1, 0, 0, 0, 8, 0, 0, 0]);
        assert_eq!(u64::from_le_bytes(m[8..].try_into().unwrap()), 7);
    }

    #[test]
    fn cpu_nv12_bt709_narrow_full_and_bounds() {
        use std::io::Write;
        use std::os::fd::FromRawFd;

        // 4x2 frame with stride 6 (cropped to 4x2): left half red, right half blue.
        let y_narrow = [
            63, 63, 32, 32, 0, 0, // row 0 + padding
            63, 63, 32, 32, 0, 0, // row 1 + padding
        ];
        let uv_narrow = [102, 240, 240, 118, 0, 0];
        let buf = nv12_to_rgba_buffer(&y_narrow, 6, &uv_narrow, 6, 4, 2, YuvRange::Narrow)
            .expect("narrow NV12 decode");
        let px = buf.as_slice();
        assert_eq!(px.len(), 8);
        assert!(px[0].r > 240 && px[0].g < 15 && px[0].b < 15);
        assert!(px[2].b > 240 && px[2].r < 15 && px[2].g < 15);

        // Full range white (Y=255, U=128, V=128) and black (Y=0, U=128, V=128).
        let y_full = [255, 255, 0, 0];
        let uv_full = [128, 128];
        let full_buf =
            nv12_to_rgba_buffer(&y_full, 2, &uv_full, 2, 2, 2, YuvRange::Full).expect("full");
        let fpx = full_buf.as_slice();
        assert_eq!((fpx[0].r, fpx[0].g, fpx[0].b, fpx[0].a), (255, 255, 255, 255));
        assert_eq!((fpx[2].r, fpx[2].g, fpx[2].b, fpx[2].a), (0, 0, 0, 255));

        // Short slice must return None.
        assert!(nv12_to_rgba_buffer(&y_full[..3], 2, &uv_full, 2, 2, 2, YuvRange::Full).is_none());

        // Out-of-bounds memfd must return None cleanly in cpu::convert.
        let fd = unsafe { libc::memfd_create(c"nv12-short".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        file.write_all(&[16u8; 4]).unwrap();
        let fds = [file.into()];
        let bad_layout = Layout {
            id: 9,
            dmabuf: false,
            memories: vec![(0, 12)],
            format: GST_FORMAT_NV12,
            width: 4,
            height: 2,
            planes: vec![(0, 4), (8, 4)],
        };
        assert!(cpu::convert(&bad_layout, &fds, 4, 2, YuvRange::Narrow).is_none());
    }

    #[test]
    fn scm_rights_fd_count_guards_underflow() {
        let hdr = unsafe { libc::CMSG_LEN(0) as usize };
        assert_eq!(scm_rights_fd_count(0, hdr), 0);
        assert_eq!(scm_rights_fd_count(hdr.saturating_sub(1), hdr), 0);
        assert_eq!(scm_rights_fd_count(hdr, hdr), 0);
        assert_eq!(scm_rights_fd_count(hdr + 8, hdr), 2);
    }

    #[test]
    fn frames_stalled_detects_mid_stream_freeze_when_not_paused() {
        let mut m = Mirror::new(PathBuf::from("/tmp/nonexistent-mirror.sock"));
        let t0 = Instant::now();
        assert!(!m.frames_stalled_at(t0 + Duration::from_secs(10), Duration::from_secs(3)));

        m.frames = 1;
        m.last_frame_at = Some(t0);
        assert!(!m.frames_stalled_at(t0 + Duration::from_secs(2), Duration::from_secs(3)));
        assert!(m.frames_stalled_at(t0 + Duration::from_secs(4), Duration::from_secs(3)));

        m.set_paused(true);
        assert!(!m.frames_stalled_at(t0 + Duration::from_secs(20), Duration::from_secs(3)));

        m.set_paused(false);
        assert!(!m.frames_stalled(Duration::from_secs(3)));
    }

    #[test]
    fn packed_rgba_and_rgbx_caps_and_layout_parse_cleanly() {
        assert_eq!(FOURCC_XBGR8888, u32::from_le_bytes(*b"XB24"));
        let rgba_caps =
            "video/x-raw, format=(string)RGBA, width=(int)640, height=(int)360, interlace-mode=(string)progressive\0";
        let rgbx_caps =
            "video/x-raw(memory:DMABuf), format=(string)RGBx, width=(int)1280, height=(int)720";
        // DMA-BUF caps string starts with `video/x-raw(memory:DMABuf)`, not `video/x-raw`.
        assert_eq!(packed_video_caps(rgbx_caps), None);
        assert_eq!(
            packed_video_caps(rgba_caps),
            Some((GST_FORMAT_RGBA, 640, 360))
        );
        assert_eq!(
            packed_video_caps("video/x-raw, format=(string)RGBx, width=(int)320, height=(int)180"),
            Some((GST_FORMAT_RGBX, 320, 180))
        );
        assert!(packed_nv12_caps(rgba_caps).is_none());

        let mut payload = [0u8; 72];
        payload[0..8].copy_from_slice(&42u64.to_le_bytes());
        payload[53] = 1;
        payload[56..64].copy_from_slice(&(640 * 360 * 4_u64).to_le_bytes());
        let l = packed_video_layout(&payload, (GST_FORMAT_RGBA, 640, 360)).unwrap();
        assert_eq!(l.id, 42);
        assert!(!l.dmabuf);
        assert_eq!(l.format, GST_FORMAT_RGBA);
        assert_eq!(l.planes, vec![(0, 640 * 4)]);

        payload[52] = MEMORY_DMABUF;
        assert!(packed_video_layout(&payload, (GST_FORMAT_RGBA, 640, 360)).is_none());
        payload[52] = 0;
        payload[56..64].copy_from_slice(&(640 * 360 * 4_u64 - 4).to_le_bytes());
        assert!(packed_video_layout(&payload, (GST_FORMAT_RGBA, 640, 360)).is_none());
    }

    #[test]
    fn parses_new_buffer_rgbx_dmabuf_and_rgba_shm_video_meta() {
        let mut p = Vec::new();
        p.extend_from_slice(&99u64.to_le_bytes());
        p.extend_from_slice(&[0u8; 40]);
        p.extend_from_slice(&0u32.to_le_bytes());
        p.push(MEMORY_DMABUF);
        p.push(1);
        p.extend_from_slice(&1u16.to_le_bytes());
        p.extend_from_slice(&(1280 * 720 * 4_u64).to_le_bytes()); // size
        p.extend_from_slice(&0u64.to_le_bytes()); // offset

        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes()); // flags
        body.extend_from_slice(&GST_FORMAT_RGBX.to_le_bytes());
        body.extend_from_slice(&1280i32.to_le_bytes());
        body.extend_from_slice(&720i32.to_le_bytes());
        body.extend_from_slice(&1i32.to_le_bytes()); // n_planes
        body.extend_from_slice(&0u64.to_le_bytes()); // plane[0] offset
        body.extend_from_slice(&(1280 * 4_i32).to_le_bytes()); // plane[0] stride
        let name = b"GstVideoMeta";
        let total = 8 + name.len() + 2 + body.len();
        p.extend_from_slice(&(total as u32).to_le_bytes());
        p.extend_from_slice(&(name.len() as u32).to_le_bytes());
        p.extend_from_slice(name);
        p.push(0);
        p.push(0);
        p.extend_from_slice(&body);

        let l = parse_new_buffer(&p).unwrap();
        assert_eq!(l.id, 99);
        assert!(l.dmabuf);
        assert_eq!((l.format, l.width, l.height), (GST_FORMAT_RGBX, 1280, 720));
        assert_eq!(l.planes, vec![(0, 1280 * 4)]);
    }

    #[test]
    fn cpu_convert_handles_rgba_and_forces_alpha_for_rgbx() {
        use std::io::Write;
        use std::os::fd::FromRawFd;

        let fd = unsafe { libc::memfd_create(c"rgba-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        // 2x2 frame (stride 8): pixel 0 has alpha 0, pixel 1 has alpha 128.
        let bytes = [
            10, 20, 30, 0, 40, 50, 60, 128, // row 0
            70, 80, 90, 200, 100, 110, 120, 255, // row 1
        ];
        file.write_all(&bytes).unwrap();
        let fds = [file.into()];

        let rgba_layout = Layout {
            id: 1,
            dmabuf: false,
            memories: vec![(0, bytes.len() as u64)],
            format: GST_FORMAT_RGBA,
            width: 2,
            height: 2,
            planes: vec![(0, 8)],
        };
        let img_rgba = cpu::convert(&rgba_layout, &fds, 2, 2, YuvRange::Full).unwrap();
        let buf_rgba = img_rgba.to_rgba8().unwrap();
        assert_eq!(buf_rgba.as_slice()[0].a, 0);
        assert_eq!(buf_rgba.as_slice()[1].a, 128);

        let rgbx_layout = Layout {
            format: GST_FORMAT_RGBX,
            ..rgba_layout.clone()
        };
        let img_rgbx = cpu::convert(&rgbx_layout, &fds, 2, 2, YuvRange::Full).unwrap();
        let buf_rgbx = img_rgbx.to_rgba8().unwrap();
        assert_eq!(buf_rgbx.as_slice()[0].a, 255);
        assert_eq!(buf_rgbx.as_slice()[1].a, 255);

        let truncated = Layout {
            memories: vec![(0, 8)],
            ..rgba_layout
        };
        assert!(cpu::convert(&truncated, &fds, 2, 2, YuvRange::Full).is_none());
    }
}
