// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! On-demand WPE WebKit Canvas Mode controller, canonical `quack-asset://` resolver,
//! bidirectional `window.quack` event/command types, and headless simulator fallback.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use webview_proto::{self as proto, CanvasLoad, Hello, Message, Presented, Recv, Resize};

/// Inline HTML threshold: payloads larger than 48 KiB are staged to a `0600` file under
/// `canvas_dir` and transferred via `CANVAS_LOAD_FILE_PATH` so packets never exceed 64 KiB.
pub const MAX_INLINE_HTML_BYTES: usize = 48 * 1024;
/// Hard ceiling on Canvas HTML size.
pub const MAX_CANVAS_HTML_BYTES: usize = 128 * 1024;
/// Hard ceiling on `quack-asset://` file size (8 MiB).
pub const MAX_ASSET_BYTES: u64 = 8 * 1024 * 1024;
/// Hard ceiling on incoming `CANVAS_EVENT` JSON payloads.
pub const MAX_BRIDGE_EVENT_BYTES: usize = 32 * 1024;
/// Hard ceiling on `window.quack.sfx(cue)` cue length.
pub const MAX_SFX_CUE_LEN: usize = 64;
/// Maximum retained command history entries for simulator / diagnostics inspection.
pub const MAX_COMMAND_HISTORY: usize = 64;
/// Default Canvas base URL (`quack-asset://` read-only sandbox).
pub const DEFAULT_CANVAS_BASE_URL: &str = "quack-asset://canvas/";
/// Default idle teardown delay once a Canvas session closes or stays idle.
pub const DEFAULT_IDLE_TEARDOWN: Duration = Duration::from_secs(30);

/// The parent needs VT control. Bubblewrap requires an unprivileged helper.
/// SAFETY: the post-fork hook uses only stack storage and direct Linux syscalls.
#[cfg(target_os = "linux")]
fn drop_canvas_capabilities(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        cmd.pre_exec(|| {
            // Linux capability ABI v3, current thread, two zeroed 32-bit capability sets.
            let header = [0x2008_0522_u32, 0];
            let empty = [0_u32; 6];
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(
                    libc::PR_CAP_AMBIENT,
                    libc::PR_CAP_AMBIENT_CLEAR_ALL,
                    0,
                    0,
                    0,
                ) != 0
                || libc::syscall(libc::SYS_capset, header.as_ptr(), empty.as_ptr()) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Read-only filesystem roots exposed through `quack-asset://<host>/<path>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanvasAssetRoots {
    pub sounds_dir: PathBuf,
    pub characters_dir: PathBuf,
    pub canvas_dir: PathBuf,
}

/// Allowed `quack-asset://` extensions mapped to strict MIME types.
/// Includes `.png`, `.webp`, and `.json` so Option 1B character rigs (`rig.json` + WebP layers)
/// load directly without WPE changes.
fn asset_mime_for_extension(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "svg" => Some("image/svg+xml"),
        "opus" | "ogg" => Some("audio/ogg"),
        "wav" => Some("audio/wav"),
        "json" => Some("application/json"),
        "css" => Some("text/css"),
        "js" => Some("application/javascript"),
        _ => None,
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Strictly percent-decodes one path segment, rejecting invalid escapes, NUL/control bytes,
/// and encoded path separators (`/` or `\`).
fn decode_asset_segment(seg: &str) -> Result<String, String> {
    let bytes = seg.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            if i + 2 >= bytes.len() {
                return Err("malformed percent-encoding in quack-asset URI".into());
            }
            let hi = hex_val(bytes[i + 1])
                .ok_or_else(|| "invalid hex escape in quack-asset URI".to_string())?;
            let lo = hex_val(bytes[i + 2])
                .ok_or_else(|| "invalid hex escape in quack-asset URI".to_string())?;
            let decoded = (hi << 4) | lo;
            if decoded < 0x20 || decoded == 0x7f || decoded == b'/' || decoded == b'\\' {
                return Err("disallowed encoded byte in quack-asset path segment".into());
            }
            out.push(decoded);
            i += 3;
        } else {
            if b < 0x20 || b == 0x7f || b == b'\\' {
                return Err("disallowed character in quack-asset path segment".into());
            }
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "non-UTF-8 path segment in quack-asset URI".into())
}

/// Resolves a read-only `quack-asset://<sounds|characters|canvas>/<rel_path>` URI to its
/// canonical path and MIME type, blocking path traversal, percent-encoded traversal,
/// symlink escapes outside the configured root, non-regular files, and disallowed extensions.
pub fn resolve_quack_asset(
    roots: &CanvasAssetRoots,
    uri: &str,
) -> Result<(PathBuf, &'static str), String> {
    if uri.is_empty() || uri.chars().any(|c| c.is_control()) {
        return Err("quack-asset URI is empty or contains control characters".into());
    }
    if uri.contains('\\') || uri.contains('?') || uri.contains('#') {
        return Err("quack-asset URI contains disallowed delimiter".into());
    }
    let rest = uri
        .strip_prefix("quack-asset://")
        .ok_or_else(|| "URI must use quack-asset:// scheme".to_string())?;
    let (host, raw_rel) = rest
        .split_once('/')
        .ok_or_else(|| "quack-asset URI missing path component".to_string())?;
    if raw_rel.is_empty() {
        return Err("quack-asset path is empty".into());
    }

    let root = match host {
        "sounds" => &roots.sounds_dir,
        "characters" => &roots.characters_dir,
        "canvas" => &roots.canvas_dir,
        _ => return Err(format!("unknown quack-asset host: {host}")),
    };

    let mut clean_rel = PathBuf::new();
    for raw_seg in raw_rel.split('/') {
        if raw_seg.is_empty() {
            return Err("empty segment in quack-asset path".into());
        }
        let seg = decode_asset_segment(raw_seg)?;
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('/') || seg.contains('\\') {
            return Err("path traversal rejected in quack-asset URI".into());
        }
        clean_rel.push(&seg);
    }

    let ext = clean_rel
        .extension()
        .and_then(|e| e.to_str())
        .ok_or_else(|| "quack-asset file must have an allowlisted extension".to_string())?;
    let mime = asset_mime_for_extension(ext)
        .ok_or_else(|| format!("disallowed quack-asset extension: .{ext}"))?;

    let canon_root = fs::canonicalize(root)
        .map_err(|e| format!("failed to canonicalize asset root {}: {e}", root.display()))?;
    let candidate = canon_root.join(&clean_rel);
    let canon_path = fs::canonicalize(&candidate)
        .map_err(|e| format!("asset not found ({}): {e}", clean_rel.display()))?;

    if !canon_path.starts_with(&canon_root) || canon_path == canon_root {
        return Err("symlink escape outside quack-asset root rejected".into());
    }

    let meta = fs::metadata(&canon_path)
        .map_err(|e| format!("failed to stat asset {}: {e}", canon_path.display()))?;
    if !meta.is_file() {
        return Err("quack-asset target is not a regular file".into());
    }
    if meta.len() > MAX_ASSET_BYTES {
        return Err(format!(
            "quack-asset file exceeds {} byte cap ({} bytes)",
            MAX_ASSET_BYTES,
            meta.len()
        ));
    }

    Ok((canon_path, mime))
}

/// Active Canvas viewport dimensions and orientation (`1280×800` landscape / `800×1280` portrait).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CanvasViewport {
    pub width: u32,
    pub height: u32,
    pub orientation: &'static str,
}

impl CanvasViewport {
    pub const fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            orientation: if width >= height {
                "landscape"
            } else {
                "portrait"
            },
        }
    }

    pub const fn landscape() -> Self {
        Self::new(1280, 800)
    }

    pub const fn portrait() -> Self {
        Self::new(800, 1280)
    }
}

impl Default for CanvasViewport {
    fn default() -> Self {
        Self::landscape()
    }
}

/// Structured event received from the page's `window.quack` bridge via `CANVAS_EVENT`.
#[derive(Debug, Clone, PartialEq)]
pub enum CanvasBridgeEvent {
    /// Silent state update (no voice latency or LLM tokens).
    State {
        round_id: Option<u64>,
        payload: Value,
    },
    /// Conversational touch/interaction prompt destined for `VoiceInbox` (`350 ms` debounced).
    Prompt {
        round_id: Option<u64>,
        text: Option<String>,
        payload: Value,
    },
    /// Sound effect cue routed through Quack's single `MixBus` (`0 dB`-guarded in QA).
    Sfx { cue: String },
    /// Automatic JS runtime / `1500 ms` non-empty-paint health check (drives 1-shot auto-heal).
    Health { ok: bool, error: Option<String> },
}

impl CanvasBridgeEvent {
    /// Parses and validates a raw JSON string delivered over `Message::CanvasEvent`.
    pub fn from_json(raw: &str) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("empty canvas event JSON".into());
        }
        if raw.len() > MAX_BRIDGE_EVENT_BYTES {
            return Err(format!(
                "canvas event exceeds {} byte cap ({} bytes)",
                MAX_BRIDGE_EVENT_BYTES,
                raw.len()
            ));
        }
        if raw.bytes().any(|b| b == 0) {
            return Err("canvas event contains NUL byte".into());
        }

        let v: Value =
            serde_json::from_str(raw).map_err(|e| format!("invalid canvas event JSON: {e}"))?;
        let obj = v
            .as_object()
            .ok_or_else(|| "canvas event must be a JSON object".to_string())?;
        let kind = obj
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| "canvas event missing string 'kind'".to_string())?;

        match kind {
            "state" => {
                let round_id = parse_optional_round_id(obj.get("round_id"))?;
                let payload = obj.get("payload").cloned().unwrap_or(Value::Null);
                Ok(Self::State { round_id, payload })
            }
            "prompt" => {
                let round_id = parse_optional_round_id(obj.get("round_id"))?;
                let text = match obj.get("text") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => {
                        if s.chars().any(|c| c == '\0') {
                            return Err("prompt text contains NUL".into());
                        }
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            None
                        } else if trimmed.len() > 2048 {
                            return Err("prompt text exceeds 2048 byte limit".into());
                        } else {
                            Some(trimmed.to_string())
                        }
                    }
                    Some(_) => return Err("prompt 'text' must be a string or null".into()),
                };
                let payload = obj.get("payload").cloned().unwrap_or(Value::Null);
                if text.is_none() && payload.is_null() {
                    return Err("prompt event must include text or non-null payload".into());
                }
                Ok(Self::Prompt {
                    round_id,
                    text,
                    payload,
                })
            }
            "sfx" => {
                let cue = obj
                    .get("cue")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "sfx event missing string 'cue'".to_string())?;
                validate_sfx_cue(cue)?;
                Ok(Self::Sfx {
                    cue: cue.to_string(),
                })
            }
            "health" => {
                let ok = obj
                    .get("ok")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| "health event missing bool 'ok'".to_string())?;
                let error = match obj.get("error") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => {
                        if s.chars().any(|c| c == '\0') {
                            return Err("health error contains NUL".into());
                        }
                        let cleaned: String = s
                            .chars()
                            .filter(|c| !c.is_control() || *c == ' ')
                            .take(512)
                            .collect();
                        if cleaned.is_empty() {
                            None
                        } else {
                            Some(cleaned)
                        }
                    }
                    Some(_) => return Err("health 'error' must be a string or null".into()),
                };
                Ok(Self::Health { ok, error })
            }
            other => Err(format!("unknown canvas event kind: {other}")),
        }
    }
}

fn parse_optional_round_id(v: Option<&Value>) -> Result<Option<u64>, String> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| "round_id must be a non-negative integer".to_string()),
        Some(_) => Err("round_id must be an integer or null".into()),
    }
}

fn validate_sfx_cue(cue: &str) -> Result<(), String> {
    if cue.is_empty() || cue.len() > MAX_SFX_CUE_LEN {
        return Err(format!("sfx cue length must be 1..={MAX_SFX_CUE_LEN}"));
    }
    if !cue
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err("sfx cue contains disallowed characters".into());
    }
    Ok(())
}

/// Live Voice → Canvas command serialized for `Message::CanvasCommand`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CanvasBridgeCommand {
    pub command: String,
    pub args: Value,
    pub round_id: u64,
    pub viewport: CanvasViewport,
}

impl CanvasBridgeCommand {
    pub fn to_json(&self) -> Result<String, String> {
        if self.command.is_empty()
            || self.command.len() > 128
            || self.command.chars().any(|c| c.is_control())
        {
            return Err("invalid canvas command name".into());
        }
        let json = serde_json::to_string(self)
            .map_err(|e| format!("failed to serialize canvas command: {e}"))?;
        if json.len() > proto::MAX_MESSAGE - 64 {
            return Err("serialized canvas command exceeds protocol packet budget".into());
        }
        Ok(json)
    }
}

/// Execution backend for `CanvasWebController`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanvasBackendMode {
    /// On-demand `home-companion-web --canvas` helper spawned only while active (`0 MiB` idle).
    WpeOnDemand {
        binary: PathBuf,
        socket_path: PathBuf,
        render_node: PathBuf,
        memory_limit_mb: u32,
    },
    /// Headless simulator / non-GPU software mode (`wpe_active()` is always `false`).
    HeadlessSoftware,
}

/// Configuration for `CanvasWebController`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanvasWebConfig {
    pub mode: CanvasBackendMode,
    pub roots: CanvasAssetRoots,
    pub viewport: CanvasViewport,
    pub scale_milli: u32,
    pub idle_teardown: Duration,
}

impl CanvasWebConfig {
    pub fn headless(roots: CanvasAssetRoots) -> Self {
        Self {
            mode: CanvasBackendMode::HeadlessSoftware,
            roots,
            viewport: CanvasViewport::landscape(),
            scale_milli: 1000,
            idle_teardown: DEFAULT_IDLE_TEARDOWN,
        }
    }
}

/// Manages the on-demand WPE WebKit Canvas Mode lifecycle, `0600` HTML staging for payloads
/// `> 48 KiB` (up to `128 KiB`), dynamic `1280×800 ↔ 800×1280` resize, bidirectional bridge
/// messages, and deterministic `0 MiB` idle teardown (or `HeadlessSoftware` fallback).
pub struct CanvasWebController {
    config: CanvasWebConfig,
    viewport: CanvasViewport,
    open: bool,
    last_activity: Option<Instant>,
    staged_file: Option<PathBuf>,
    child: Option<Child>,
    sock: Option<OwnedFd>,
    events: VecDeque<CanvasBridgeEvent>,
    command_history: Vec<CanvasBridgeCommand>,
    last_loaded_html: Option<String>,
    last_base_url: Option<String>,
    importer: Option<super::gl::Importer>,
    textures: HashMap<u32, super::gl::Imported>,
    shm_buffers: HashMap<u32, (OwnedFd, proto::Frame)>,
    on_screen_frame: Option<(u32, u64, Image)>,
    pending_frame: Option<(u32, u64, Image)>,
    retire_buffers_after_swap: Vec<u32>,
    doomed_textures: Vec<super::gl::Imported>,
    disconnected: bool,
    document_ready: bool,
    pending_loads: u32,
    pending_commands: VecDeque<CanvasBridgeCommand>,
}

impl CanvasWebController {
    pub fn new(config: CanvasWebConfig) -> Self {
        let viewport = config.viewport;
        Self {
            config,
            viewport,
            open: false,
            last_activity: None,
            staged_file: None,
            child: None,
            sock: None,
            events: VecDeque::new(),
            command_history: Vec::new(),
            last_loaded_html: None,
            last_base_url: None,
            importer: None,
            textures: HashMap::new(),
            shm_buffers: HashMap::new(),
            on_screen_frame: None,
            pending_frame: None,
            retire_buffers_after_swap: Vec::new(),
            doomed_textures: Vec::new(),
            disconnected: false,
            document_ready: true,
            pending_loads: 0,
            pending_commands: VecDeque::new(),
        }
    }

    pub fn headless(roots: CanvasAssetRoots) -> Self {
        Self::new(CanvasWebConfig::headless(roots))
    }

    /// True while a live WPE helper child or socket connection is resident.
    /// Always `false` in `HeadlessSoftware` mode and after `close()` / idle teardown.
    pub fn wpe_active(&self) -> bool {
        self.child.is_some() || self.sock.is_some()
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn viewport(&self) -> CanvasViewport {
        self.viewport
    }

    pub fn staged_path(&self) -> Option<&Path> {
        self.staged_file.as_deref()
    }

    pub fn last_loaded_html(&self) -> Option<&str> {
        self.last_loaded_html.as_deref()
    }

    pub fn last_base_url(&self) -> Option<&str> {
        self.last_base_url.as_deref()
    }

    pub fn command_history(&self) -> &[CanvasBridgeCommand] {
        &self.command_history
    }

    pub fn roots(&self) -> &CanvasAssetRoots {
        &self.config.roots
    }

    /// True when the WPE helper socket closed/errored and awaits safe stage clear + `close()`.
    pub fn is_disconnected(&self) -> bool {
        self.disconnected
    }

    /// True when the idle teardown timeout has elapsed (caller should clear Slint's stage
    /// BEFORE invoking `close()` so no borrowed GL texture is freed while still bound).
    pub fn is_idle_teardown_due(&self, now: Instant) -> bool {
        if self.config.idle_teardown.is_zero() || (!self.open && !self.wpe_active()) {
            return false;
        }
        let Some(last) = self.last_activity else {
            return false;
        };
        now.saturating_duration_since(last) >= self.config.idle_teardown
    }

    /// Latest rendered WPE WebKit frame `(seq, Image)` when available (`None` when headless or disconnected).
    pub fn latest_frame(&self) -> Option<(u64, Image)> {
        if self.disconnected {
            return None;
        }
        self.pending_frame
            .as_ref()
            .map(|(_, seq, img)| (*seq, img.clone()))
            .or_else(|| {
                self.on_screen_frame
                    .as_ref()
                    .map(|(_, seq, img)| (*seq, img.clone()))
            })
    }

    /// Forward a pointer touch event (`Down`, `Motion`, `Up`, `Cancel`) to the live WPE helper.
    pub fn send_touch(&mut self, touch: proto::Touch) -> Result<(), String> {
        if !self.open {
            return Err("cannot send canvas touch while canvas is closed".into());
        }
        if let Some(sock) = &self.sock {
            proto::send(sock.as_fd(), &Message::Touch(touch), &[])
                .map_err(|e| format!("failed to send canvas Touch: {e}"))?;
        }
        self.last_activity = Some(Instant::now());
        Ok(())
    }

    /// Opens or updates the Canvas with UTF-8 HTML (`<= 128 KiB`).
    /// Payloads `> 48 KiB` are written atomically (`0600`) inside `roots.canvas_dir` and loaded
    /// via `CANVAS_LOAD_FILE_PATH`.
    pub fn open_html(&mut self, html: &str, base_url: Option<&str>) -> Result<(), String> {
        if html.trim().is_empty() {
            return Err("canvas HTML must not be empty".into());
        }
        if html.len() > MAX_CANVAS_HTML_BYTES {
            return Err(format!(
                "canvas HTML exceeds {} byte cap ({} bytes)",
                MAX_CANVAS_HTML_BYTES,
                html.len()
            ));
        }
        if html.bytes().any(|b| b == 0) {
            return Err("canvas HTML contains NUL byte".into());
        }

        let resolved_base = base_url.unwrap_or(DEFAULT_CANVAS_BASE_URL);
        if resolved_base.chars().any(|c| c.is_control())
            || !resolved_base.starts_with("quack-asset://")
        {
            return Err("canvas base_url must use quack-asset:// scheme without control chars".into());
        }

        let load_msg = if html.len() > MAX_INLINE_HTML_BYTES {
            let staged = self.stage_html_file(html)?;
            let canon = fs::canonicalize(&staged).unwrap_or_else(|_| staged.clone());
            Message::CanvasLoad(CanvasLoad {
                flags: proto::CANVAS_LOAD_FILE_PATH,
                base_url: resolved_base.to_string(),
                content: canon.to_string_lossy().into_owned(),
            })
        } else {
            self.cleanup_staged_file();
            Message::CanvasLoad(CanvasLoad {
                flags: proto::CANVAS_LOAD_INLINE_HTML,
                base_url: resolved_base.to_string(),
                content: html.to_string(),
            })
        };

        if matches!(self.config.mode, CanvasBackendMode::WpeOnDemand { .. }) && self.sock.is_none()
        {
            self.ensure_wpe_running()?;
        }

        // Fence document transitions: clear any buffered commands from an older document and wait
        // for ALL outstanding `CanvasLoad` navigations (`pending_loads == 0`) to finish before
        // dispatching commands to a live WPE helper.
        self.pending_commands.clear();
        self.disconnected = false;
        if let Some(sock) = &self.sock {
            proto::send(sock.as_fd(), &Message::Show, &[])
                .map_err(|e| format!("failed to send Show to canvas helper: {e}"))?;
            proto::send(sock.as_fd(), &load_msg, &[])
                .map_err(|e| format!("failed to send CanvasLoad to canvas helper: {e}"))?;
            // Increment `pending_loads` strictly AFTER `CanvasLoad` is accepted on the socket.
            self.document_ready = false;
            self.pending_loads = self.pending_loads.saturating_add(1);
        } else {
            self.document_ready = true;
            self.pending_loads = 0;
        }

        self.open = true;
        self.last_activity = Some(Instant::now());
        self.last_base_url = Some(resolved_base.to_string());
        if matches!(self.config.mode, CanvasBackendMode::HeadlessSoftware) {
            self.last_loaded_html = Some(html.to_string());
        }
        Ok(())
    }

    /// Sends a live `<50 ms` JSON command to `window.quack._dispatchCommand`.
    /// When a live WPE document is still loading (`!self.document_ready`), buffers the command
    /// in FIFO order and flushes it once `LoadState::Ready` arrives for the new document.
    pub fn send_command(&mut self, cmd: CanvasBridgeCommand) -> Result<(), String> {
        if !self.open {
            return Err("cannot send canvas command while canvas is closed".into());
        }
        let json = cmd.to_json()?;
        if let Some(sock) = &self.sock {
            if !self.document_ready {
                if self.pending_commands.len() >= 16 {
                    self.pending_commands.pop_front();
                }
                self.pending_commands.push_back(cmd);
                self.last_activity = Some(Instant::now());
                return Ok(());
            }
            proto::send(sock.as_fd(), &Message::CanvasCommand { json }, &[])
                .map_err(|e| format!("failed to send CanvasCommand: {e}"))?;
        }
        if self.command_history.len() >= MAX_COMMAND_HISTORY {
            self.command_history.remove(0);
        }
        self.command_history.push(cmd);
        self.last_activity = Some(Instant::now());
        Ok(())
    }

    fn flush_pending_commands(&mut self) {
        if !self.document_ready || self.pending_loads > 0 || self.sock.is_none() {
            return;
        }
        while let Some(cmd) = self.pending_commands.front() {
            let Ok(json) = cmd.to_json() else {
                self.pending_commands.pop_front();
                continue;
            };
            if let Some(sock) = &self.sock
                && let Err(e) = proto::send(sock.as_fd(), &Message::CanvasCommand { json }, &[])
            {
                // Preserve unsent command at front of queue for retry on next poll tick.
                log::debug!("canvas: flush pending command deferred: {e}");
                break;
            }
            if let Some(sent) = self.pending_commands.pop_front() {
                if self.command_history.len() >= MAX_COMMAND_HISTORY {
                    self.command_history.remove(0);
                }
                self.command_history.push(sent);
            }
        }
    }

    /// Dynamically resizes the Canvas viewport (`1280×800` ↔ `800×1280`) without restarting WPE.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<CanvasViewport, String> {
        if !(64..=4096).contains(&width) || !(64..=4096).contains(&height) {
            return Err(format!(
                "canvas resize dimensions out of bounds: {width}x{height}"
            ));
        }
        let vp = CanvasViewport::new(width, height);
        self.viewport = vp;
        if let Some(sock) = &self.sock {
            let msg = Message::Resize(Resize {
                width,
                height,
                scale_milli: self.config.scale_milli,
            });
            proto::send(sock.as_fd(), &msg, &[])
                .map_err(|e| format!("failed to send Resize to canvas helper: {e}"))?;
        }
        if self.open {
            self.last_activity = Some(Instant::now());
        }
        Ok(vp)
    }

    /// Unloads the Canvas and terminates any on-demand WPE helper so idle RAM returns to `0 MiB`.
    pub fn close(&mut self) {
        if let Some(sock) = self.sock.take() {
            let _ = proto::send(sock.as_fd(), &Message::CanvasClose, &[]);
        }
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_millis(150);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        if let CanvasBackendMode::WpeOnDemand { socket_path, .. } = &self.config.mode {
            let _ = fs::remove_file(socket_path);
        }
        self.cleanup_staged_file();
        if let Some(imp) = self.importer.as_ref() {
            for tex in self.doomed_textures.drain(..) {
                imp.forget(tex);
            }
            for (_, tex) in self.textures.drain() {
                imp.forget(tex);
            }
        } else {
            self.doomed_textures.clear();
            self.textures.clear();
        }
        self.shm_buffers.clear();
        self.on_screen_frame = None;
        self.pending_frame = None;
        self.retire_buffers_after_swap.clear();
        self.disconnected = false;
        self.document_ready = true;
        self.pending_loads = 0;
        self.pending_commands.clear();
        self.open = false;
        self.last_loaded_html = None;
        self.last_base_url = None;
        self.last_activity = None;
    }

    /// Tears down an idle Canvas / WPE helper once `idle_teardown` has elapsed since last activity.
    /// Callers displaying borrowed GL textures in Slint should check `is_idle_teardown_due()` and
    /// clear the Slint stage BEFORE calling `close()`.
    pub fn idle_teardown_if_due(&mut self, now: Instant) -> bool {
        if self.is_idle_teardown_due(now) {
            self.close();
            return true;
        }
        false
    }

    /// Drains non-blocking `CANVAS_EVENT`, `STATE`, `FRAME`, and `DROP` packets from the WPE socket
    /// in strict wire arrival order. On EOF/error, marks `disconnected = true` and tears down the
    /// transport WITHOUT deleting GL textures while Slint may still display `on_screen_frame`; the
    /// UI clears Slint first and then invokes `close()`.
    pub fn poll_events(&mut self) -> Vec<CanvasBridgeEvent> {
        enum WireItem {
            Event(String),
            State(proto::LoadState),
            Frame(proto::Frame, Vec<OwnedFd>),
            Drop(u32),
        }

        let mut disconnected_now = false;
        let mut wire_items: Vec<WireItem> = Vec::new();
        if let Some(sock) = &self.sock {
            loop {
                match proto::recv(sock.as_fd()) {
                    Ok(Recv::Message(Message::CanvasEvent { json }, _fds)) => {
                        wire_items.push(WireItem::Event(json));
                    }
                    Ok(Recv::Message(Message::State(st), _fds)) => {
                        wire_items.push(WireItem::State(st.state));
                    }
                    Ok(Recv::Message(Message::Frame(f), fds)) => {
                        wire_items.push(WireItem::Frame(f, fds));
                    }
                    Ok(Recv::Message(Message::Drop { buffer }, _fds)) => {
                        wire_items.push(WireItem::Drop(buffer));
                    }
                    Ok(Recv::Message(_other, _fds)) => {}
                    Ok(Recv::Eof) => {
                        disconnected_now = true;
                        break;
                    }
                    Err(proto::Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        break;
                    }
                    Err(e) if e.is_unknown() => {
                        log::debug!("canvas: unknown protocol message skipped: {e}");
                    }
                    Err(e) => {
                        log::warn!("canvas: socket error ({e}); deferring texture teardown until stage clears");
                        disconnected_now = true;
                        break;
                    }
                }
            }
        }
        // Process strictly in wire arrival order so State/Frame/Drop/Event interleavings never reorder.
        for item in wire_items {
            match item {
                WireItem::Event(json) => match CanvasBridgeEvent::from_json(&json) {
                    Ok(ev) => {
                        self.last_activity = Some(Instant::now());
                        self.events.push_back(ev);
                    }
                    Err(e) => {
                        log::warn!("canvas: dropped malformed bridge event: {e}");
                    }
                },
                WireItem::State(load_state) => match load_state {
                    proto::LoadState::Ready => {
                        self.pending_loads = self.pending_loads.saturating_sub(1);
                        if self.pending_loads == 0 {
                            self.document_ready = true;
                            self.flush_pending_commands();
                        }
                    }
                    proto::LoadState::Loading => {
                        self.document_ready = false;
                    }
                    proto::LoadState::Error => {
                        self.pending_loads = self.pending_loads.saturating_sub(1);
                        self.document_ready = false;
                        self.pending_commands.clear();
                    }
                },
                WireItem::Frame(frame, fds) => self.handle_frame(frame, fds),
                WireItem::Drop(buffer) => self.handle_drop(buffer),
            }
        }
        if disconnected_now {
            // Stop socket & child immediately, but DO NOT call `imp.forget()` here — Slint may
            // still reference `on_screen_frame` until the UI runs `clear_stage()` -> `close()`.
            self.sock = None;
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            self.pending_frame = None;
            self.pending_commands.clear();
            self.pending_loads = 0;
            self.document_ready = false;
            self.disconnected = true;
        } else if self.document_ready && !self.pending_commands.is_empty() {
            // Retry any commands deferred by a transient non-blocking socket send error.
            self.flush_pending_commands();
        }
        self.events.drain(..).collect()
    }

    /// Call right AFTER the UI (`screen.set_canvas_stage`) installs the latest frame (and on
    /// subsequent UI ticks once Slint has rendered away from previous buffers).
    ///
    /// Frees doomed textures and releases superseded WPE buffers strictly after Slint has
    /// swapped away from them, preventing GL use-after-free or WPE buffer recycling races.
    pub fn acknowledge_stage_rendered(&mut self) {
        // 1. Retire textures and WPE buffers from the PREVIOUS render swap (now safe to free).
        if let Some(imp) = self.importer.as_ref() {
            for tex in self.doomed_textures.drain(..) {
                imp.forget(tex);
            }
        } else {
            self.doomed_textures.clear();
        }
        let on_screen_id = self.on_screen_frame.as_ref().map(|(b, _, _)| *b);
        let pending_id = self.pending_frame.as_ref().map(|(b, _, _)| *b);
        let to_release: Vec<u32> = self.retire_buffers_after_swap.drain(..).collect();
        for buf in to_release {
            if on_screen_id != Some(buf) && pending_id != Some(buf) {
                self.send_wire(&Message::Release { buffer: buf });
            }
        }

        // 2. Acknowledge the newly installed frame and defer releasing the superseded buffer
        //    until the next render tick so Slint finishes drawing it cleanly.
        if let Some((buf, seq, img)) = self.pending_frame.take() {
            let prev = self.on_screen_frame.replace((buf, seq, img));
            self.send_wire(&Message::Presented(Presented {
                buffer: buf,
                skipped: false,
                seq,
                time_ns: proto::monotonic_ns(),
            }));
            if let Some((prev_buf, _, _)) = prev
                && prev_buf != buf
                && !self.retire_buffers_after_swap.contains(&prev_buf)
            {
                self.retire_buffers_after_swap.push(prev_buf);
            }
        }
    }

    fn send_wire(&self, msg: &Message) {
        if let Some(sock) = &self.sock
            && let Err(e) = proto::send(sock.as_fd(), msg, &[])
        {
            log::debug!("canvas: wire send failed: {e}");
        }
    }

    fn handle_drop(&mut self, buffer: u32) {
        if let Some((pending_buf, seq, _)) = self.pending_frame.as_ref()
            && *pending_buf == buffer
        {
            let seq = *seq;
            self.pending_frame = None;
            self.send_wire(&Message::Presented(Presented {
                buffer,
                skipped: true,
                seq,
                time_ns: proto::monotonic_ns(),
            }));
        }
        self.shm_buffers.remove(&buffer);
        let is_on_screen = self
            .on_screen_frame
            .as_ref()
            .is_some_and(|(b, _, _)| *b == buffer);
        if let Some(tex) = self.textures.remove(&buffer) {
            if is_on_screen {
                // Defer GL texture deletion until Slint clears/swaps off this frame.
                self.doomed_textures.push(tex);
            } else if let Some(imp) = self.importer.as_ref() {
                // Pending or idle buffer was never installed into Slint — safe to forget now.
                imp.forget(tex);
            }
        }
        if is_on_screen {
            // Clear ONLY `on_screen_frame`; leave any newer `pending_frame` untouched!
            self.on_screen_frame = None;
        }
    }

    fn handle_frame(&mut self, f: proto::Frame, mut fds: Vec<OwnedFd>) {
        if f.width == 0 || f.height == 0 || f.width > 4096 || f.height > 4096 {
            log::warn!("canvas: invalid frame dimensions {}x{}", f.width, f.height);
            self.send_wire(&Message::Presented(Presented {
                buffer: f.buffer,
                skipped: true,
                seq: f.seq,
                time_ns: proto::monotonic_ns(),
            }));
            let held_on_screen = self
                .on_screen_frame
                .as_ref()
                .is_some_and(|(b, _, _)| *b == f.buffer);
            let held_pending = self
                .pending_frame
                .as_ref()
                .is_some_and(|(b, _, _)| *b == f.buffer);
            if !held_on_screen && !held_pending {
                self.send_wire(&Message::Release { buffer: f.buffer });
            }
            return;
        }

        let imported_img: Option<Image> = if f.has_fds {
            // 1. Prefer zero-copy EGL DMA-BUF import on GPU-enabled builds when EGL context is current.
            let mut gpu_img = None;
            if cfg!(feature = "gpu") {
                if self.importer.is_none() {
                    match super::gl::Importer::new() {
                        Ok(imp) => self.importer = Some(imp),
                        Err(e) => log::debug!("canvas: GL DMA-BUF importer unavailable: {e}"),
                    }
                }
                if let Some(imp) = self.importer.as_ref() {
                    match imp.import(&f, &fds) {
                        Ok(tex) => {
                            let img = super::gl::Importer::image(&tex);
                            if let Some(old) = self.textures.insert(f.buffer, tex) {
                                // Never forget while Slint may still be rendering this texture.
                                self.doomed_textures.push(old);
                            }
                            self.shm_buffers.remove(&f.buffer);
                            gpu_img = Some(img);
                        }
                        Err(e) => {
                            log::debug!("canvas: DMA-BUF import failed for buffer {}: {e}", f.buffer);
                        }
                    }
                }
            }
            // 2. Zero-unsafe linear SHM/memfd pixel fallback for headless/software renderers.
            //    Retains the `OwnedFd` so subsequent fd-less reuses re-read fresh pixels!
            if let Some(img) = gpu_img {
                Some(img)
            } else if f.modifier == proto::MOD_LINEAR && !fds.is_empty() {
                let fd = fds.remove(0);
                match import_linear_shm_frame(&f, &fd) {
                    Ok(img) => {
                        self.shm_buffers.insert(f.buffer, (fd, f.clone()));
                        Some(img)
                    }
                    Err(e) => {
                        log::warn!("canvas: linear frame import failed for buffer {}: {e}", f.buffer);
                        None
                    }
                }
            } else {
                None
            }
        } else if let Some(tex) = self.textures.get(&f.buffer) {
            Some(super::gl::Importer::image(tex))
        } else if let Some((fd, meta)) = self.shm_buffers.get(&f.buffer) {
            // Re-decode fresh pixels from the retained SHM fd on buffer reuse.
            let effective = if f.planes.is_empty() { meta } else { &f };
            match import_linear_shm_frame(effective, fd) {
                Ok(img) => Some(img),
                Err(e) => {
                    log::warn!("canvas: SHM refresh failed for buffer {}: {e}", f.buffer);
                    None
                }
            }
        } else {
            None
        };
        drop(fds);

        let Some(img) = imported_img else {
            self.send_wire(&Message::Presented(Presented {
                buffer: f.buffer,
                skipped: true,
                seq: f.seq,
                time_ns: proto::monotonic_ns(),
            }));
            // Always release rejected buffers that the UI is not holding so the ring never stalls.
            let held_on_screen = self
                .on_screen_frame
                .as_ref()
                .is_some_and(|(b, _, _)| *b == f.buffer);
            let held_pending = self
                .pending_frame
                .as_ref()
                .is_some_and(|(b, _, _)| *b == f.buffer);
            if !held_on_screen && !held_pending {
                self.send_wire(&Message::Release { buffer: f.buffer });
            }
            return;
        };

        // If an earlier un-installed frame was superseded within the same poll tick, skip it cleanly.
        if let Some((prev_buf, prev_seq, _)) = self.pending_frame.replace((f.buffer, f.seq, img)) {
            self.send_wire(&Message::Presented(Presented {
                buffer: prev_buf,
                skipped: true,
                seq: prev_seq,
                time_ns: proto::monotonic_ns(),
            }));
            let held_on_screen = self
                .on_screen_frame
                .as_ref()
                .is_some_and(|(b, _, _)| *b == prev_buf);
            if prev_buf != f.buffer && !held_on_screen {
                self.send_wire(&Message::Release { buffer: prev_buf });
            }
        }
        self.last_activity = Some(Instant::now());
    }

    /// Queues a simulated `CanvasBridgeEvent` (for headless simulator & integration tests).
    pub fn push_simulated_event(&mut self, event: CanvasBridgeEvent) {
        self.last_activity = Some(Instant::now());
        self.events.push_back(event);
    }

    #[cfg(test)]
    fn attach_socket_for_test(&mut self, sock: OwnedFd) {
        let _ = proto::set_nonblocking(sock.as_fd(), true);
        self.sock = Some(sock);
    }

    fn stage_html_file(&mut self, html: &str) -> Result<PathBuf, String> {
        self.cleanup_staged_file();
        fs::create_dir_all(&self.config.roots.canvas_dir).map_err(|e| {
            format!(
                "failed to create canvas staging dir {}: {e}",
                self.config.roots.canvas_dir.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(
                &self.config.roots.canvas_dir,
                fs::Permissions::from_mode(0o700),
            );
        }

        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = self
            .config
            .roots
            .canvas_dir
            .join(format!("canvas-stage-{}-{seq}.html", std::process::id()));

        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&path)
            .map_err(|e| format!("failed to create staged canvas file {}: {e}", path.display()))?;
        f.write_all(html.as_bytes())
            .and_then(|_| f.flush())
            .map_err(|e| format!("failed to write staged canvas file {}: {e}", path.display()))?;
        self.staged_file = Some(path.clone());
        Ok(path)
    }

    fn cleanup_staged_file(&mut self) {
        if let Some(p) = self.staged_file.take() {
            let _ = fs::remove_file(p);
        }
    }

    fn ensure_wpe_running(&mut self) -> Result<(), String> {
        let (binary, socket_path, render_node, memory_limit_mb) = match &self.config.mode {
            CanvasBackendMode::WpeOnDemand {
                binary,
                socket_path,
                render_node,
                memory_limit_mb,
            } => (
                binary.clone(),
                socket_path.clone(),
                render_node.clone(),
                *memory_limit_mb,
            ),
            CanvasBackendMode::HeadlessSoftware => return Ok(()),
        };

        if let Some(parent) = socket_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::remove_file(&socket_path);

        let scale_str = format!("{:.3}", f64::from(self.config.scale_milli) / 1000.0);
        let mut cmd = Command::new(&binary);
        crate::airplay::apply_safe_subprocess_env(&mut cmd, &[]);
        #[cfg(target_os = "linux")]
        drop_canvas_capabilities(&mut cmd);
        cmd.arg("--canvas")
            .arg("--socket")
            .arg(&socket_path)
            .arg("--width")
            .arg(self.viewport.width.to_string())
            .arg("--height")
            .arg(self.viewport.height.to_string())
            .arg("--scale")
            .arg(scale_str)
            .arg("--render-node")
            .arg(&render_node)
            .arg("--asset-sounds-dir")
            .arg(&self.config.roots.sounds_dir)
            .arg("--asset-characters-dir")
            .arg(&self.config.roots.characters_dir)
            .arg("--asset-canvas-dir")
            .arg(&self.config.roots.canvas_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // WHY: a null stderr hid bwrap/WPE sandbox crashes (10/10 socket resets, 0 frames).
            .stderr(Stdio::piped());
        if memory_limit_mb > 0 {
            cmd.arg("--memory-limit").arg(memory_limit_mb.to_string());
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn WPE canvas helper {}: {e}", binary.display()))?;
        if let Some(stderr) = child.stderr.take() {
            spawn_canvas_stderr_drain(stderr);
        }
        self.child = Some(child);

        // Wait up to 3 s for the helper to bind its SEQPACKET socket.
        let deadline = Instant::now() + Duration::from_secs(3);
        let sock = loop {
            match proto::connect_timeout(&socket_path, Duration::from_millis(250)) {
                Ok(s) => break s,
                Err(e) if Instant::now() < deadline => {
                    if let Some(c) = &mut self.child
                        && let Ok(Some(status)) = c.try_wait()
                    {
                        self.close();
                        return Err(format!(
                            "WPE canvas helper exited early with status {status}"
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                    let _ = e;
                }
                Err(e) => {
                    self.close();
                    return Err(format!(
                        "timed out connecting to WPE canvas helper socket {}: {e}",
                        socket_path.display()
                    ));
                }
            }
        };

        let hello = Hello {
            version: proto::VERSION,
            width: self.viewport.width,
            height: self.viewport.height,
            scale_milli: self.config.scale_milli,
        };
        if let Err(e) = proto::send(sock.as_fd(), &Message::Hello(hello), &[]) {
            self.close();
            return Err(format!("failed to send v3 Hello to canvas helper: {e}"));
        }
        if let Err(e) = proto::set_nonblocking(sock.as_fd(), true) {
            self.close();
            return Err(format!("failed to set canvas socket non-blocking: {e}"));
        }
        self.sock = Some(sock);
        Ok(())
    }
}

/// Longest canvas helper stderr chunk read as one line (longer lines are split).
const MAX_CANVAS_STDERR_LINE_BYTES: u64 = 1024;

/// Reads non-empty `\n`-terminated lines of at most `MAX_CANVAS_STDERR_LINE_BYTES` until EOF.
fn for_each_canvas_stderr_line<R: Read>(reader: R, mut on_line: impl FnMut(&str)) {
    use std::io::BufRead;
    let mut reader = std::io::BufReader::new(reader);
    let mut buf = Vec::with_capacity(256);
    loop {
        buf.clear();
        match reader
            .by_ref()
            .take(MAX_CANVAS_STDERR_LINE_BYTES)
            .read_until(b'\n', &mut buf)
        {
            Ok(0) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buf);
                let line = line.trim();
                if !line.is_empty() {
                    on_line(line);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

/// Journals the canvas helper's stderr as `canvas_web_stderr` (redacted, rate-limited) so
/// bwrap/WPE crashes are visible; the thread ends when the helper closes stderr.
fn spawn_canvas_stderr_drain(stderr: std::process::ChildStderr) {
    static LIMITER: std::sync::Mutex<crate::airplay::LogLineLimiter> =
        std::sync::Mutex::new(crate::airplay::LogLineLimiter::new(
            crate::airplay::SUBPROCESS_LOG_LINES_PER_WINDOW,
            crate::airplay::SUBPROCESS_LOG_WINDOW,
        ));
    let spawned = std::thread::Builder::new()
        .name("canvas-web-stderr".into())
        .spawn(move || {
            for_each_canvas_stderr_line(stderr, |line| {
                crate::airplay::warn_subprocess_line(
                    &LIMITER,
                    "canvas_web_stderr",
                    "quack-web --canvas",
                    line,
                );
            });
        });
    if let Err(e) = spawned {
        log::warn!(event = "canvas_web_stderr"; "canvas helper stderr drain unavailable: {e}");
    }
}

impl Drop for CanvasWebController {
    fn drop(&mut self) {
        self.close();
    }
}

/// Safe zero-`unsafe` fallback that decodes a linear 32-bit RGBA/BGRA memfd/SHM frame
/// into a Slint `Image` when EGL DMA-BUF import is unavailable (e.g., headless QA).
fn import_linear_shm_frame(f: &proto::Frame, fd: &OwnedFd) -> Result<Image, String> {
    const MAX_SHM_FRAME_BYTES: usize = 32 * 1024 * 1024;
    let plane = f
        .planes
        .first()
        .ok_or_else(|| "linear frame missing plane metadata".to_string())?;
    let w = f.width as usize;
    let h = f.height as usize;
    let min_stride = w
        .checked_mul(4)
        .ok_or_else(|| "frame row stride overflow".to_string())?;
    let stride = plane.stride as usize;
    if stride < min_stride {
        return Err(format!("plane stride {stride} < width*4 ({min_stride})"));
    }
    let total_bytes = h
        .checked_mul(stride)
        .ok_or_else(|| "frame buffer size overflow".to_string())?;
    let offset = plane.offset as u64;
    if total_bytes == 0
        || total_bytes > MAX_SHM_FRAME_BYTES
        || offset.saturating_add(total_bytes as u64) > MAX_SHM_FRAME_BYTES as u64
    {
        return Err(format!("frame buffer size out of bounds ({total_bytes} bytes)"));
    }
    let swap_rb = match f.fourcc {
        proto::FOURCC_ABGR8888 | proto::FOURCC_XBGR8888 => false,
        proto::FOURCC_ARGB8888 | proto::FOURCC_XRGB8888 => true,
        other => return Err(format!("unsupported linear frame fourcc 0x{other:08x}")),
    };
    let force_opaque = matches!(f.fourcc, proto::FOURCC_XBGR8888 | proto::FOURCC_XRGB8888);

    let cloned = fd
        .try_clone()
        .map_err(|e| format!("dup frame fd: {e}"))?;
    let mut file = fs::File::from(cloned);
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("seek frame fd: {e}"))?;
    let mut raw = vec![0u8; total_bytes];
    file.read_exact(&mut raw)
        .map_err(|e| format!("read frame pixels: {e}"))?;

    let mut pixel_buf = SharedPixelBuffer::<Rgba8Pixel>::new(f.width, f.height);
    let dst = pixel_buf.make_mut_bytes();
    for y in 0..h {
        let src_row = &raw[y * stride..y * stride + min_stride];
        let dst_row = &mut dst[y * min_stride..(y + 1) * min_stride];
        if !swap_rb && !force_opaque {
            dst_row.copy_from_slice(src_row);
        } else {
            for x in 0..w {
                let s = x * 4;
                if swap_rb {
                    dst_row[s] = src_row[s + 2];
                    dst_row[s + 1] = src_row[s + 1];
                    dst_row[s + 2] = src_row[s];
                } else {
                    dst_row[s] = src_row[s];
                    dst_row[s + 1] = src_row[s + 1];
                    dst_row[s + 2] = src_row[s + 2];
                }
                dst_row[s + 3] = if force_opaque { 255 } else { src_row[s + 3] };
            }
        }
    }
    Ok(Image::from_rgba8(pixel_buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(target_os = "linux")]
    #[test]
    fn board_helper_inherits_no_display_capabilities() {
        let mut cmd = Command::new("cat");
        cmd.arg("/proc/self/status");
        drop_canvas_capabilities(&mut cmd);
        let status = cmd.output().unwrap();
        assert!(status.status.success());
        let text = String::from_utf8(status.stdout).unwrap();
        for key in ["CapInh:", "CapEff:", "CapPrm:", "CapAmb:"] {
            let value = text.lines().find_map(|l| l.strip_prefix(key)).unwrap();
            assert_eq!(u64::from_str_radix(value.trim(), 16).unwrap(), 0, "{key}");
        }
    }

    #[test]
    fn canvas_stderr_lines_are_bounded_split_and_drained_to_eof() {
        let long = "b".repeat(3000);
        let input = format!(
            "bwrap: setting up uid map: Permission denied\n\n{long}\ntail-without-newline"
        );
        let mut lines = Vec::new();
        for_each_canvas_stderr_line(input.as_bytes(), |l| lines.push(l.to_string()));
        assert_eq!(lines[0], "bwrap: setting up uid map: Permission denied");
        assert!(
            lines
                .iter()
                .all(|l| l.len() <= MAX_CANVAS_STDERR_LINE_BYTES as usize)
        );
        let long_bytes: usize = lines[1..lines.len() - 1].iter().map(String::len).sum();
        assert_eq!(long_bytes, 3000, "long line split without loss: {lines:?}");
        assert_eq!(lines.last().map(String::as_str), Some("tail-without-newline"));
    }

    fn make_roots() -> (tempfile::TempDir, CanvasAssetRoots) {
        let dir = tempfile::tempdir().unwrap();
        let sounds_dir = dir.path().join("sounds");
        let characters_dir = dir.path().join("characters");
        let canvas_dir = dir.path().join("canvas");
        fs::create_dir_all(sounds_dir.join("duck")).unwrap();
        fs::create_dir_all(characters_dir.join("hero")).unwrap();
        fs::create_dir_all(&canvas_dir).unwrap();
        (
            dir,
            CanvasAssetRoots {
                sounds_dir,
                characters_dir,
                canvas_dir,
            },
        )
    }

    #[test]
    fn resolves_valid_assets_including_option_1b_rig_formats() {
        let (_tmp, roots) = make_roots();
        fs::write(roots.sounds_dir.join("duck/photo.webp"), b"RIFF").unwrap();
        fs::write(roots.sounds_dir.join("duck/take1.opus"), b"OggS").unwrap();
        fs::write(roots.characters_dir.join("hero/rig.json"), b"{}").unwrap();
        fs::write(roots.characters_dir.join("hero/head.webp"), b"RIFF").unwrap();
        fs::write(roots.characters_dir.join("hero/idle.png"), b"\x89PNG").unwrap();
        fs::write(roots.canvas_dir.join("theme.css"), b"body{}").unwrap();

        let (p1, m1) = resolve_quack_asset(&roots, "quack-asset://sounds/duck/photo.webp").unwrap();
        assert_eq!(m1, "image/webp");
        assert!(p1.ends_with("sounds/duck/photo.webp"));

        let (_, m2) = resolve_quack_asset(&roots, "quack-asset://sounds/duck/take1.opus").unwrap();
        assert_eq!(m2, "audio/ogg");

        let (_, m3) =
            resolve_quack_asset(&roots, "quack-asset://characters/hero/rig.json").unwrap();
        assert_eq!(m3, "application/json");

        let (_, m4) =
            resolve_quack_asset(&roots, "quack-asset://characters/hero/head.webp").unwrap();
        assert_eq!(m4, "image/webp");

        let (_, m5) =
            resolve_quack_asset(&roots, "quack-asset://characters/hero/idle.png").unwrap();
        assert_eq!(m5, "image/png");

        let (_, m6) = resolve_quack_asset(&roots, "quack-asset://canvas/theme.css").unwrap();
        assert_eq!(m6, "text/css");
    }

    #[test]
    fn blocks_traversal_encoded_escape_symlinks_bad_extensions_and_control_chars() {
        let (tmp, roots) = make_roots();
        let secret = tmp.path().join("outside.png");
        fs::write(&secret, b"secret-png").unwrap();
        fs::write(roots.canvas_dir.join("secrets.env"), b"API_KEY=1").unwrap();
        fs::write(roots.canvas_dir.join("run.sh"), b"#!/bin/sh").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret, roots.canvas_dir.join("escape.png")).unwrap();
        }

        let bad_uris = [
            "http://example.com/a.png",
            "file:///etc/passwd",
            "quack-asset://unknown/a.png",
            "quack-asset://sounds/",
            "quack-asset://sounds/../outside.png",
            "quack-asset://sounds/%2e%2e/outside.png",
            "quack-asset://sounds/duck%2f..%2foutside.png",
            "quack-asset://sounds/duck\\photo.png",
            "quack-asset://canvas/secrets.env",
            "quack-asset://canvas/run.sh",
            "quack-asset://canvas/escape.png",
            "quack-asset://canvas/a.png?foo=bar",
            "quack-asset://canvas/a.png#frag",
            "quack-asset://canvas/a\0.png",
            "quack-asset://canvas/a\n.png",
        ];

        for uri in bad_uris {
            assert!(
                resolve_quack_asset(&roots, uri).is_err(),
                "expected URI to be rejected: {uri:?}"
            );
        }
    }

    #[test]
    fn parses_valid_bridge_events_and_rejects_malformed_ones() {
        let state = CanvasBridgeEvent::from_json(
            r#"{"kind":"state","round_id":3,"payload":{"score":2}}"#,
        )
        .unwrap();
        assert_eq!(
            state,
            CanvasBridgeEvent::State {
                round_id: Some(3),
                payload: json!({"score": 2}),
            }
        );

        let prompt = CanvasBridgeEvent::from_json(
            r#"{"kind":"prompt","round_id":4,"text":"Mars tapped","payload":{"body":"mars"}}"#,
        )
        .unwrap();
        assert_eq!(
            prompt,
            CanvasBridgeEvent::Prompt {
                round_id: Some(4),
                text: Some("Mars tapped".into()),
                payload: json!({"body": "mars"}),
            }
        );

        let sfx = CanvasBridgeEvent::from_json(r#"{"kind":"sfx","cue":"chime_ok-1"}"#).unwrap();
        assert_eq!(
            sfx,
            CanvasBridgeEvent::Sfx {
                cue: "chime_ok-1".into()
            }
        );

        let health =
            CanvasBridgeEvent::from_json(r#"{"kind":"health","ok":false,"error":"TypeError"}"#)
                .unwrap();
        assert_eq!(
            health,
            CanvasBridgeEvent::Health {
                ok: false,
                error: Some("TypeError".into()),
            }
        );

        // Reject invalid cues, unknown kinds, control chars, oversize events, and empty prompts.
        assert!(CanvasBridgeEvent::from_json("").is_err());
        assert!(CanvasBridgeEvent::from_json(r#"{"kind":"eval","code":"1"}"#).is_err());
        assert!(CanvasBridgeEvent::from_json(r#"{"kind":"sfx","cue":"bad\ncue"}"#).is_err());
        assert!(CanvasBridgeEvent::from_json(r#"{"kind":"sfx","cue":"../hack"}"#).is_err());
        assert!(CanvasBridgeEvent::from_json(r#"{"kind":"prompt","text":"   "}"#).is_err());
        assert!(CanvasBridgeEvent::from_json(&"x".repeat(MAX_BRIDGE_EVENT_BYTES + 1)).is_err());
    }

    #[test]
    fn headless_lifecycle_resize_commands_and_128k_cap() {
        let (_tmp, roots) = make_roots();
        let mut ctrl = CanvasWebController::headless(roots);
        assert!(!ctrl.wpe_active());
        assert!(!ctrl.is_open());
        assert_eq!(ctrl.viewport(), CanvasViewport::landscape());

        // Rejects empty, NUL, bad base_url, and >128 KiB HTML.
        assert!(ctrl.open_html("   ", None).is_err());
        assert!(ctrl.open_html("<p>\0</p>", None).is_err());
        assert!(ctrl.open_html("<p>hi</p>", Some("https://evil.example/")).is_err());
        let over_cap = format!("<p>{}</p>", "a".repeat(MAX_CANVAS_HTML_BYTES));
        assert!(ctrl.open_html(&over_cap, None).is_err());

        // Opens inline HTML cleanly with wpe_active == false.
        ctrl.open_html("<main><h1>Solar System</h1></main>", None)
            .unwrap();
        assert!(ctrl.is_open());
        assert!(!ctrl.wpe_active());
        assert!(ctrl.staged_path().is_none());

        // Dynamic Landscape -> Portrait -> Landscape resize.
        let vp = ctrl.resize(800, 1280).unwrap();
        assert_eq!(vp, CanvasViewport::portrait());
        assert!(ctrl.resize(0, 800).is_err());
        assert!(ctrl.resize(800, 9999).is_err());

        // Commands & simulated events round-trip cleanly.
        ctrl.send_command(CanvasBridgeCommand {
            command: "highlight".into(),
            args: json!({"body": "mars"}),
            round_id: 2,
            viewport: vp,
        })
        .unwrap();
        assert_eq!(ctrl.command_history().len(), 1);

        ctrl.push_simulated_event(CanvasBridgeEvent::Health {
            ok: true,
            error: None,
        });
        assert_eq!(
            ctrl.poll_events(),
            vec![CanvasBridgeEvent::Health {
                ok: true,
                error: None
            }]
        );

        // Idle teardown cleans up cleanly.
        let future = Instant::now() + DEFAULT_IDLE_TEARDOWN + Duration::from_secs(1);
        assert!(ctrl.idle_teardown_if_due(future));
        assert!(!ctrl.is_open());
        assert!(!ctrl.wpe_active());
        assert!(ctrl
            .send_command(CanvasBridgeCommand {
                command: "noop".into(),
                args: Value::Null,
                round_id: 3,
                viewport: vp,
            })
            .is_err());
    }

    #[test]
    fn stages_large_html_0600_and_drives_real_seqpacket_wire_lifecycle() {
        let (_tmp, roots) = make_roots();
        let (body_sock, helper_sock) = proto::pair().unwrap();

        let mut ctrl = CanvasWebController::headless(roots);
        ctrl.attach_socket_for_test(body_sock);
        assert!(ctrl.wpe_active());

        // HTML > 48 KiB and <= 128 KiB stages into 0600 file and sends CANVAS_LOAD_FILE_PATH.
        let large_html = format!("<div>{}</div>", "x".repeat(MAX_INLINE_HTML_BYTES + 2048));
        ctrl.open_html(&large_html, None).unwrap();
        let staged = ctrl.staged_path().expect("staged file expected").to_path_buf();
        assert!(staged.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&staged).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "staged HTML file must be 0600");
        }

        // Helper receives Show + CanvasLoad(FILE_PATH).
        match proto::recv(helper_sock.as_fd()).unwrap() {
            Recv::Message(Message::Show, fds) => assert!(fds.is_empty()),
            other => panic!("expected Show, got {other:?}"),
        }
        match proto::recv(helper_sock.as_fd()).unwrap() {
            Recv::Message(Message::CanvasLoad(load), _) => {
                assert_eq!(load.flags, proto::CANVAS_LOAD_FILE_PATH);
                assert_eq!(load.base_url, DEFAULT_CANVAS_BASE_URL);
                assert_eq!(fs::read_to_string(&load.content).unwrap(), large_html);
            }
            other => panic!("expected CanvasLoad, got {other:?}"),
        }

        // Resize sends Message::Resize over the wire.
        let vp = ctrl.resize(800, 1280).unwrap();
        match proto::recv(helper_sock.as_fd()).unwrap() {
            Recv::Message(
                Message::Resize(Resize {
                    width: 800,
                    height: 1280,
                    scale_milli: 1000,
                }),
                fds,
            ) => assert!(fds.is_empty()),
            other => panic!("expected Resize(800x1280, 1000), got {other:?}"),
        }

        // Command issued before `LoadState::Ready` is buffered (never dispatched to unready/old doc),
        // then flushed automatically in FIFO order once `Message::State(Ready)` arrives.
        let _ = proto::set_nonblocking(helper_sock.as_fd(), true);
        ctrl.send_command(CanvasBridgeCommand {
            command: "next_round".into(),
            args: json!({"step": 2}),
            round_id: 7,
            viewport: vp,
        })
        .unwrap();
        assert!(
            matches!(
                proto::recv(helper_sock.as_fd()),
                Err(proto::Error::Io(ref e)) if e.kind() == std::io::ErrorKind::WouldBlock
            ),
            "CanvasCommand must wait for LoadState::Ready before wire dispatch"
        );
        let _ = proto::set_nonblocking(helper_sock.as_fd(), false);
        proto::send(
            helper_sock.as_fd(),
            &Message::State(proto::State {
                state: proto::LoadState::Ready,
                progress_milli: 1000,
                title: String::new(),
                message: String::new(),
            }),
            &[],
        )
        .unwrap();
        let _ = ctrl.poll_events();
        match proto::recv(helper_sock.as_fd()).unwrap() {
            Recv::Message(Message::CanvasCommand { json }, _) => {
                let parsed: Value = serde_json::from_str(&json).unwrap();
                assert_eq!(parsed["command"], "next_round");
                assert_eq!(parsed["round_id"], 7);
                assert_eq!(parsed["viewport"]["orientation"], "portrait");
            }
            other => panic!("expected CanvasCommand after LoadState::Ready, got {other:?}"),
        }

        // Helper sends CanvasEvent back; controller polls and parses it cleanly.
        proto::send(
            helper_sock.as_fd(),
            &Message::CanvasEvent {
                json: r#"{"kind":"prompt","round_id":7,"text":"Duck tapped","payload":{"id":"duck"}}"#.into(),
            },
            &[],
        )
        .unwrap();
        let events = ctrl.poll_events();
        assert_eq!(
            events,
            vec![CanvasBridgeEvent::Prompt {
                round_id: Some(7),
                text: Some("Duck tapped".into()),
                payload: json!({"id": "duck"}),
            }]
        );

        // Close sends Message::CanvasClose, tears down socket, removes staged file (0 MiB idle).
        ctrl.close();
        assert!(!ctrl.wpe_active());
        assert!(!ctrl.is_open());
        assert!(!staged.exists(), "staged HTML must be deleted on close");
        match proto::recv(helper_sock.as_fd()).unwrap() {
            Recv::Message(Message::CanvasClose, fds) => assert!(fds.is_empty()),
            other => panic!("expected CanvasClose, got {other:?}"),
        }
    }

    #[test]
    fn wpe_frame_shm_import_presented_release_and_touch_wire_roundtrip() {
        let (tmp, roots) = make_roots();
        let (body_sock, helper_sock) = proto::pair().unwrap();

        let mut ctrl = CanvasWebController::headless(roots);
        ctrl.attach_socket_for_test(body_sock);
        ctrl.open_html("<main>Live WPE</main>", None).unwrap();
        // Drain Show + CanvasLoad from helper end.
        let _ = proto::recv(helper_sock.as_fd()).unwrap();
        let _ = proto::recv(helper_sock.as_fd()).unwrap();

        // Create two linear 4x4 RGBA8 backing files (mimicking SHM/memfd buffers over SCM_RIGHTS).
        let buf1_path = tmp.path().join("frame1.raw");
        let buf2_path = tmp.path().join("frame2.raw");
        let rgba1: Vec<u8> = [20u8, 180, 120, 255].repeat(16);
        let rgba2: Vec<u8> = [240u8, 90, 40, 255].repeat(16);
        fs::write(&buf1_path, &rgba1).unwrap();
        fs::write(&buf2_path, &rgba2).unwrap();

        // Send buffer 1 (seq 10) over SEQPACKET with SCM_RIGHTS fd.
        let f1 = fs::File::open(&buf1_path).unwrap();
        let fd1: OwnedFd = f1.into();
        proto::send(
            helper_sock.as_fd(),
            &Message::Frame(proto::Frame {
                buffer: 1,
                width: 4,
                height: 4,
                fourcc: proto::FOURCC_ABGR8888,
                modifier: proto::MOD_LINEAR,
                has_fds: true,
                seq: 10,
                time_ns: 1000,
                planes: vec![proto::Plane { offset: 0, stride: 16 }],
            }),
            &[fd1.as_fd()],
        )
        .unwrap();

        let _ = ctrl.poll_events();
        let (seq, img) = ctrl.latest_frame().expect("expected decoded WPE frame");
        assert_eq!(seq, 10);
        assert_eq!(img.size().width, 4);
        assert_eq!(img.size().height, 4);
        // Presented is deferred until Slint installs the stage view (acknowledge_stage_rendered).
        ctrl.acknowledge_stage_rendered();

        // Helper receives Presented(buffer=1, skipped=false, seq=10).
        match proto::recv(helper_sock.as_fd()).unwrap() {
            Recv::Message(Message::Presented(p), _) => {
                assert_eq!(p.buffer, 1);
                assert!(!p.skipped);
                assert_eq!(p.seq, 10);
            }
            other => panic!("expected Presented(1), got {other:?}"),
        }

        // Send buffer 2 (seq 11); controller presents buffer 2 after stage swap and releases buffer 1 on next render tick!
        let f2 = fs::File::open(&buf2_path).unwrap();
        let fd2: OwnedFd = f2.into();
        proto::send(
            helper_sock.as_fd(),
            &Message::Frame(proto::Frame {
                buffer: 2,
                width: 4,
                height: 4,
                fourcc: proto::FOURCC_XRGB8888,
                modifier: proto::MOD_LINEAR,
                has_fds: true,
                seq: 11,
                time_ns: 2000,
                planes: vec![proto::Plane { offset: 0, stride: 16 }],
            }),
            &[fd2.as_fd()],
        )
        .unwrap();
        let _ = ctrl.poll_events();
        assert_eq!(ctrl.latest_frame().map(|(s, _)| s), Some(11));
        ctrl.acknowledge_stage_rendered();

        match proto::recv(helper_sock.as_fd()).unwrap() {
            Recv::Message(Message::Presented(p), _) => {
                assert_eq!(p.buffer, 2);
                assert!(!p.skipped);
                assert_eq!(p.seq, 11);
            }
            other => panic!("expected Presented(2), got {other:?}"),
        }
        // Next render tick confirms Slint has swapped off buffer 1 and emits Release(1).
        ctrl.acknowledge_stage_rendered();
        match proto::recv(helper_sock.as_fd()).unwrap() {
            Recv::Message(Message::Release { buffer }, _) => assert_eq!(buffer, 1),
            other => panic!("expected Release(1), got {other:?}"),
        }

        // SHM reuse (has_fds=false) re-reads updated pixel data from the retained fd instead of freezing!
        let rgba2_updated: Vec<u8> = [10u8, 250, 30, 255].repeat(16);
        fs::write(&buf2_path, &rgba2_updated).unwrap();
        proto::send(
            helper_sock.as_fd(),
            &Message::Frame(proto::Frame {
                buffer: 2,
                width: 4,
                height: 4,
                fourcc: proto::FOURCC_ABGR8888,
                modifier: proto::MOD_LINEAR,
                has_fds: false,
                seq: 12,
                time_ns: 2500,
                planes: vec![proto::Plane { offset: 0, stride: 16 }],
            }),
            &[],
        )
        .unwrap();
        let _ = ctrl.poll_events();
        let (seq12, img12) = ctrl.latest_frame().expect("expected refreshed SHM frame");
        assert_eq!(seq12, 12);
        let px = img12.to_rgba8().unwrap();
        assert_eq!(px.as_slice()[0], Rgba8Pixel::new(10, 250, 30, 255));
        ctrl.acknowledge_stage_rendered();
        let _ = proto::recv(helper_sock.as_fd()).unwrap(); // Presented(2, seq=12)

        // Touch input forwards cleanly as Message::Touch over the socket.
        ctrl.send_touch(proto::Touch {
            kind: proto::TouchKind::Down,
            id: 0,
            x: 320.5,
            y: 410.25,
            time_ns: 3000,
        })
        .unwrap();
        match proto::recv(helper_sock.as_fd()).unwrap() {
            Recv::Message(Message::Touch(t), _) => {
                assert_eq!(t.kind, proto::TouchKind::Down);
                assert!((t.x - 320.5).abs() < 0.01);
                assert!((t.y - 410.25).abs() < 0.01);
            }
            other => panic!("expected Touch, got {other:?}"),
        }

        // Pending frame + Drop(pending) must leave on-screen buffer 2 intact (zero stale texture leak).
        let f3 = fs::File::open(&buf1_path).unwrap();
        let fd3: OwnedFd = f3.into();
        proto::send(
            helper_sock.as_fd(),
            &Message::Frame(proto::Frame {
                buffer: 3,
                width: 4,
                height: 4,
                fourcc: proto::FOURCC_ABGR8888,
                modifier: proto::MOD_LINEAR,
                has_fds: true,
                seq: 13,
                time_ns: 3100,
                planes: vec![proto::Plane { offset: 0, stride: 16 }],
            }),
            &[fd3.as_fd()],
        )
        .unwrap();
        proto::send(helper_sock.as_fd(), &Message::Drop { buffer: 3 }, &[]).unwrap();
        let _ = ctrl.poll_events();
        assert_eq!(
            ctrl.latest_frame().map(|(s, _)| s),
            Some(12),
            "dropping pending buffer 3 must fall back to on-screen buffer 2 (seq 12)"
        );
        match proto::recv(helper_sock.as_fd()).unwrap() {
            Recv::Message(Message::Presented(p), _) => {
                assert_eq!(p.buffer, 3);
                assert!(p.skipped);
            }
            other => panic!("expected skipped Presented(3), got {other:?}"),
        }

        // Pending buffer 4 + malformed invalid-dimension frame for buffer 4 must NOT release buffer 4,
        // and dropping on-screen buffer 2 must leave newer pending buffer 4 intact!
        let f4 = fs::File::open(&buf1_path).unwrap();
        let fd4: OwnedFd = f4.into();
        proto::send(
            helper_sock.as_fd(),
            &Message::Frame(proto::Frame {
                buffer: 4,
                width: 4,
                height: 4,
                fourcc: proto::FOURCC_ABGR8888,
                modifier: proto::MOD_LINEAR,
                has_fds: true,
                seq: 14,
                time_ns: 3200,
                planes: vec![proto::Plane { offset: 0, stride: 16 }],
            }),
            &[fd4.as_fd()],
        )
        .unwrap();
        proto::send(
            helper_sock.as_fd(),
            &Message::Frame(proto::Frame {
                buffer: 4,
                width: 0,
                height: 0,
                fourcc: proto::FOURCC_ABGR8888,
                modifier: proto::MOD_LINEAR,
                has_fds: false,
                seq: 15,
                time_ns: 3300,
                planes: vec![proto::Plane { offset: 0, stride: 16 }],
            }),
            &[],
        )
        .unwrap();
        proto::send(helper_sock.as_fd(), &Message::Drop { buffer: 2 }, &[]).unwrap();
        let _ = ctrl.poll_events();
        assert_eq!(
            ctrl.latest_frame().map(|(s, _)| s),
            Some(14),
            "dropping on-screen buffer 2 must preserve newer pending buffer 4"
        );
        // Invalid frame seq=15 emits skipped Presented(4) and MUST NOT emit Release(4).
        let _ = proto::set_nonblocking(helper_sock.as_fd(), true);
        match proto::recv(helper_sock.as_fd()).unwrap() {
            Recv::Message(Message::Presented(p), _) => {
                assert_eq!(p.buffer, 4);
                assert!(p.skipped);
                assert_eq!(p.seq, 15);
            }
            other => panic!("expected skipped Presented(4, seq=15), got {other:?}"),
        }
        assert!(
            matches!(
                proto::recv(helper_sock.as_fd()),
                Err(proto::Error::Io(ref e)) if e.kind() == std::io::ErrorKind::WouldBlock
            ),
            "invalid frame sharing pending buffer ID must NOT send premature Release"
        );

        // Helper EOF sets `is_disconnected` + returns `latest_frame() == None` safely without deleting textures inside poll_events.
        drop(helper_sock);
        let _ = ctrl.poll_events();
        assert!(ctrl.is_disconnected());
        assert!(ctrl.latest_frame().is_none());
        ctrl.close();
        assert!(!ctrl.is_disconnected());
    }
}
