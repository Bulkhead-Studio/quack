// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Feature-gated appliance QA, screen control, Slint element-tree introspection,
//! frame-paced touch/evdev agitation, off-UI-thread screenshot/filmstrip encoding,
//! and silent voice/AudioTap verification.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

static MIRROR_FRAMES_DRAWN: AtomicU64 = AtomicU64::new(0);
static YOUTUBE_FRAMES_DRAWN: AtomicU64 = AtomicU64::new(0);

pub fn reset_mirror_frames() {
    MIRROR_FRAMES_DRAWN.store(0, Ordering::Release);
}

pub fn inc_mirror_frames() {
    MIRROR_FRAMES_DRAWN.fetch_add(1, Ordering::AcqRel);
}

pub fn mirror_frames_count() -> u64 {
    MIRROR_FRAMES_DRAWN.load(Ordering::Acquire)
}

pub fn reset_youtube_frames() {
    YOUTUBE_FRAMES_DRAWN.store(0, Ordering::Release);
}

pub fn inc_youtube_frames() {
    YOUTUBE_FRAMES_DRAWN.fetch_add(1, Ordering::AcqRel);
}

pub fn youtube_frames_count() -> u64 {
    YOUTUBE_FRAMES_DRAWN.load(Ordering::Acquire)
}

use quack_agent::state::{HomeAdapter, HomeEntity, SoundPackEntry};
use quack_agent::voice::{VoiceEvent, VoiceSession};
use serde_json::{Value, json};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Rgba8Pixel, SharedPixelBuffer};
use tokio::sync::{Mutex, mpsc, oneshot};

pub(crate) struct Request {
    pub name: String,
    pub args: Value,
    pub reply: oneshot::Sender<Result<Value, String>>,
}

/// Immediate synchronous tap/drag helper preserved for fast in-process unit tests.
pub fn touch(window: &slint::Window, points: &[[f32; 2]]) -> Result<(), String> {
    let (max_w, max_h) = logical_viewport(window);
    validate_points(points, max_w, max_h)?;
    let position = |p: &[f32; 2]| LogicalPosition::new(p[0], p[1]);
    let start = position(&points[0]);
    let button = PointerEventButton::Left;
    window.dispatch_event(WindowEvent::PointerMoved { position: start });
    window.dispatch_event(WindowEvent::PointerPressed {
        position: start,
        button,
    });
    for point in &points[1..] {
        window.dispatch_event(WindowEvent::PointerMoved {
            position: position(point),
        });
    }
    window.dispatch_event(WindowEvent::PointerReleased {
        position: position(points.last().unwrap()),
        button,
    });
    Ok(())
}

pub fn logical_viewport(window: &slint::Window) -> (f32, f32) {
    let logical = window.size().to_logical(window.scale_factor());
    if logical.width > 0.0 && logical.height > 0.0 {
        (logical.width, logical.height)
    } else {
        (1280.0, 800.0)
    }
}

fn validate_points(points: &[[f32; 2]], max_w: f32, max_h: f32) -> Result<(), String> {
    if !(1..=128).contains(&points.len())
        || points.iter().flatten().any(|n| !n.is_finite())
        || points
            .iter()
            .any(|[x, y]| *x < 0.0 || *x >= max_w || *y < 0.0 || *y >= max_h)
    {
        return Err(format!(
            "expected 1–128 points within the {}×{} logical screen",
            max_w as u32, max_h as u32
        ));
    }
    Ok(())
}

/// Collect a compact, high-signal Slint element tree (`@e1..@eN` refs) plus pragmatic bounds warnings.
pub fn collect_ui_tree<C>(component: &C) -> (Value, HashMap<String, [f32; 4]>)
where
    C: i_slint_backend_testing::ElementRoot + ComponentHandle,
{
    collect_ui_tree_with_options(component, 4096, false)
}

/// Collect a Slint element tree with explicit element cap and optional decorative container inclusion.
pub fn collect_ui_tree_with_options<C>(
    component: &C,
    max_elements: usize,
    include_decorative: bool,
) -> (Value, HashMap<String, [f32; 4]>)
where
    C: i_slint_backend_testing::ElementRoot + ComponentHandle,
{
    let window = component.window();
    let (vw, vh) = logical_viewport(window);
    let all = i_slint_backend_testing::ElementQuery::from_root(component)
        .match_descendants()
        .find_all();
    let total_nodes = all.len();
    let cap = max_elements.max(1);

    let mut elements = Vec::new();
    let mut refs = HashMap::new();
    let mut seen = HashSet::new();
    let mut warnings = Vec::new();
    let mut flick_subtrees: Vec<(usize, [f32; 4])> = Vec::new();
    let mut flip_tile_subtrees: Vec<usize> = Vec::new();
    let mut truncated = false;
    let mut next_ref = 1usize;

    for (paint_idx, elem) in all.into_iter().enumerate() {
        if !elem.is_valid() {
            continue;
        }
        // ElementQuery enumerates descendants in depth-first order. Count before filtering
        // decorative/offscreen items so the subtree ends before the next fixed sibling.
        while flick_subtrees.last().is_some_and(|(end, _)| paint_idx >= *end) {
            flick_subtrees.pop();
        }
        while flip_tile_subtrees.last().is_some_and(|end| paint_idx >= *end) {
            flip_tile_subtrees.pop();
        }
        let enclosing_flick = flick_subtrees.last().map(|(_, rect)| *rect);
        let in_flip_tile = !flip_tile_subtrees.is_empty();
        let opacity = elem.computed_opacity();
        if opacity <= 0.05 {
            continue;
        }
        let sz = elem.size();
        let is_thin_rule = (sz.height >= 0.5 && sz.height <= 3.0 && sz.width >= 40.0)
            || (sz.width >= 0.5 && sz.width <= 3.0 && sz.height >= 40.0);
        if (sz.width < 4.0 || sz.height < 4.0) && !is_thin_rule {
            continue;
        }
        let pos = elem.absolute_position();
        let id = elem.id().map(|s| s.to_string()).unwrap_or_default();
        let type_name = elem.type_name().map(|s| s.to_string()).unwrap_or_default();
        if !in_flip_tile && (id.starts_with("QuackFlipTile::") || type_name == "QuackFlipTile") {
            let mut descendants = 0;
            elem.visit_descendants(|_| {
                descendants += 1;
                std::ops::ControlFlow::<()>::Continue(())
            });
            flip_tile_subtrees.push(paint_idx + 1 + descendants);
        }
        let label = elem
            .accessible_label()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let value = elem
            .accessible_value()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let role = elem
            .accessible_role()
            .map(|r| format!("{r:?}"))
            .unwrap_or_default();

        let is_touch = type_name == "TouchArea" || type_name == "Flickable";
        let is_clickable_role = matches!(
            role.as_str(),
            "Button" | "Switch" | "Slider" | "Checkbox" | "CheckBox" | "Spinbox" | "Tab" | "ListItem"
        );
        let interactive = is_touch || is_clickable_role;
        let has_semantics = !label.is_empty()
            || !value.is_empty()
            || (!role.is_empty() && role != "None")
            || interactive;
        // Preserve thin separator Rectangle rules (0.5..=3px × >=40px) so audit_layout can catch
        // hairlines slicing through sibling text/controls, while excluding split-flap clock hinges.
        let is_divider = type_name == "Rectangle" && !has_semantics && is_thin_rule && !in_flip_tile;
        if (sz.width < 4.0 || sz.height < 4.0) && !is_divider {
            continue;
        }
        // Skip purely decorative unnamed layout containers unless requested.
        if !include_decorative
            && !has_semantics
            && !is_divider
            && (type_name == "Rectangle" || type_name == "Empty" || id.ends_with("::root"))
        {
            continue;
        }

        if type_name == "Flickable" {
            let mut descendants = 0;
            elem.visit_descendants(|_| {
                descendants += 1;
                std::ops::ControlFlow::<()>::Continue(())
            });
            flick_subtrees.push((paint_idx + 1 + descendants, [pos.x, pos.y, sz.width, sz.height]));
        }

        let in_scroll_list = enclosing_flick.is_some();

        let cx = pos.x + sz.width * 0.5;
        let cy = pos.y + sz.height * 0.5;
        let on_screen = pos.x + sz.width > 1.0
            && pos.x < vw - 1.0
            && pos.y + sz.height > 1.0
            && pos.y < vh - 1.0;
        let extends_outside = pos.x < -2.0
            || pos.y < -2.0
            || pos.x + sz.width > vw + 2.0
            || pos.y + sz.height > vh + 2.0;

        if !on_screen {
            // Scrollable lists legitimately keep off-screen children; warn only on partially clipped visible elements.
            if !in_scroll_list
                && pos.x > -sz.width
                && pos.x < vw
                && pos.y > -sz.height
                && pos.y < vh
            {
                warnings.push(format!(
                    "partially clipped {} {} '{}' at [{:.0},{:.0},{:.0},{:.0}] outside {}×{}",
                    type_name, id, label, pos.x, pos.y, sz.width, sz.height, vw as u32, vh as u32
                ));
            }
            continue;
        }

        if extends_outside && !in_scroll_list {
            warnings.push(format!(
                "overflowing {} {} '{}' at [{:.0},{:.0},{:.0},{:.0}] outside {}×{}",
                type_name, id, label, pos.x, pos.y, sz.width, sz.height, vw as u32, vh as u32
            ));
        }

        let handle = format!("@e{next_ref}");
        let dedupe_key = (
            id.clone(),
            type_name.clone(),
            role.clone(),
            label.clone(),
            value.clone(),
            (pos.x * 10.0).round() as i32,
            (pos.y * 10.0).round() as i32,
            (sz.width * 10.0).round() as i32,
            (sz.height * 10.0).round() as i32,
        );
        let is_modal_scrim = type_name == "TouchArea"
            && label.is_empty()
            && pos.x <= 1.0
            && pos.y <= 1.0
            && sz.width >= vw - 2.0
            && sz.height >= vh - 2.0;
        if !is_modal_scrim && !seen.insert(dedupe_key) {
            continue;
        }
        if elements.len() >= cap {
            truncated = true;
            break;
        }
        next_ref += 1;
        let rect = [pos.x, pos.y, sz.width, sz.height];
        refs.insert(handle.clone(), rect);

        let mut item = json!({
            "ref": handle,
            "bounds": [round1(pos.x), round1(pos.y), round1(sz.width), round1(sz.height)],
            "center": [round1(cx), round1(cy)],
            "z_index": paint_idx,
            "opacity": round2(opacity),
            "interactive": interactive,
        });
        if let Some(obj) = item.as_object_mut() {
            if let Some(bounds) = enclosing_flick {
                obj.insert("in_scroll_list".into(), json!(true));
                obj.insert("flick_bounds".into(), json!(bounds));
            }
            if !id.is_empty() {
                obj.insert("id".into(), json!(id));
            }
            if !type_name.is_empty() {
                obj.insert("type".into(), json!(type_name));
            }
            if is_divider {
                obj.insert("is_divider".into(), json!(true));
                obj.insert("role".into(), json!("divider"));
            } else if !role.is_empty() && role != "None" {
                obj.insert("role".into(), json!(role));
            }
            if !label.is_empty() {
                obj.insert("label".into(), json!(label));
            }
            if !value.is_empty() {
                obj.insert("value".into(), json!(value));
            }
            if let Some(checked) = elem.accessible_checked() {
                obj.insert("checked".into(), json!(checked));
            }
            if let Some(enabled) = elem.accessible_enabled() {
                obj.insert("enabled".into(), json!(enabled));
            }
        }
        elements.push(item);
    }

    let summary = json!({
        "viewport": [vw as u32, vh as u32],
        "count": elements.len(),
        "total_nodes": total_nodes,
        "truncated": truncated,
        "elements": elements,
        "warnings": warnings,
    });
    (summary, refs)
}

fn round1(v: f32) -> f32 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f32) -> f32 {
    (v * 100.0).round() / 100.0
}

/// MCP tool descriptors for `qa.*` loopback QA tools (`tools/list` discovery).
pub fn qa_tool_descriptors() -> Value {
    let ro = json!({ "readOnlyHint": true });
    let empty_obj = || json!({ "type": "object", "properties": {} });
    let tool = |name: &str, description: &str, input_schema: Value, read_only: bool| -> Value {
        let mut v = json!({
            "name": name,
            "description": description,
            "inputSchema": input_schema,
        });
        if read_only {
            v["annotations"] = ro.clone();
        }
        v
    };

    json!([
        tool(
            "qa.lease",
            "Acquire, renew, check, or release a silent 0 dB QA lease.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["acquire", "renew", "release", "status"] },
                    "audible": { "type": "boolean" },
                    "ttl_secs": { "type": "integer" }
                }
            }),
            false,
        ),
        tool(
            "qa.snapshot",
            "Read the current full QA state snapshot (page, state, orientation, audio tap, media, presence, weather).",
            empty_obj(),
            true,
        ),
        tool(
            "qa.ui_tree",
            "Collect the visible Slint UI element tree with @eN refs, bounds, z_index, opacity, interactive flags, and clipping warnings.",
            empty_obj(),
            true,
        ),
        tool(
            "qa.audit_layout",
            "Run deterministic layout oracle checks (overflow, overlap, small touch targets, empty artwork, static scrubbers, raw text leaks, black screen).",
            empty_obj(),
            true,
        ),
        tool(
            "qa.act",
            "Execute a frame-paced touch/drag/swipe/long-press/key gesture by ref, id, label, or coordinates.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["tap", "double_tap", "long_press", "swipe", "drag", "key"] },
                    "ref": { "type": "string" },
                    "id": { "type": "string" },
                    "label": { "type": "string" },
                    "key": { "type": "string" },
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "to_x": { "type": "number" },
                    "to_y": { "type": "number" },
                    "dispatch": { "type": "string", "enum": ["slint", "evdev", "auto"] },
                    "duration_ms": { "type": "integer" },
                    "hold_ms": { "type": "integer" },
                    "settle_ms": { "type": "integer" }
                }
            }),
            false,
        ),
        tool(
            "qa.touch",
            "Inject immediate synchronous Slint pointer touch points.",
            json!({
                "type": "object",
                "properties": {
                    "points": {
                        "type": "array",
                        "items": { "type": "array", "items": { "type": "number" } }
                    }
                }
            }),
            false,
        ),
        tool(
            "qa.wait_for",
            "Wait until snapshot fields match expected scalar values or predicate operators ($ne, $gte, $lte, $contains, $in) and optional settled state.",
            json!({
                "type": "object",
                "properties": {
                    "page": { "type": "string" },
                    "state": { "type": "string" },
                    "settled": { "type": "boolean" },
                    "timeout_ms": { "type": "integer" }
                }
            }),
            true,
        ),
        tool(
            "qa.screenshot",
            "Capture a PNG screenshot and pixel health stats (optional touch annotation, file save, base64).",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "annotate": { "type": "boolean" },
                    "include_base64": { "type": "boolean" }
                }
            }),
            true,
        ),
        tool(
            "qa.record",
            "Start or stop a thumbnail filmstrip recording.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["start", "stop"] },
                    "fps": { "type": "integer" },
                    "max_frames": { "type": "integer" },
                    "save_dir": { "type": "string" },
                    "include_base64": { "type": "boolean" },
                    "include_frames_base64": { "type": "boolean" },
                    "thumb_width": { "type": "integer" }
                }
            }),
            false,
        ),
        tool(
            "qa.record_av",
            "Start or stop a synchronized native-resolution video frames + AudioTap WAV + millisecond timeline recording.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["start", "stop"] },
                    "fps": { "type": "integer" },
                    "max_frames": { "type": "integer" },
                    "native_res": { "type": "boolean" },
                    "clear_tap": { "type": "boolean" },
                    "clear_timeline": { "type": "boolean" },
                    "save_dir": { "type": "string" }
                }
            }),
            false,
        ),
        tool(
            "qa.audio_tap",
            "Inspect, clear, or save the 0 dB MixBus AudioTap ring buffer as a WAV file.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["status", "clear", "save_wav"] },
                    "path": { "type": "string" },
                    "max_frames": { "type": "integer" },
                    "include_base64": { "type": "boolean" }
                }
            }),
            false,
        ),
        tool(
            "qa.timeline",
            "Read or clear the millisecond-resolution QA event timeline.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["read", "clear"] }
                }
            }),
            false,
        ),
        tool(
            "qa.speak_audio",
            "Stream a PCM16 WAV through optional acoustic room/noise simulation and real wake-word detection into Core.",
            json!({
                "type": "object",
                "properties": {
                    "wav_path": { "type": "string" },
                    "wav_base64": { "type": "string" },
                    "wake_word": { "type": "boolean" },
                    "wake_model": { "type": "string" },
                    "room_noise": { "type": "string", "enum": ["none", "kitchen", "airplay"] },
                    "snr_db": { "type": "number" },
                    "room_rt60_ms": { "type": "integer" },
                    "mode": { "type": "string", "enum": ["live", "barge_in"] },
                    "trailing_silence_ms": { "type": "integer" },
                    "wait_idle_ms": { "type": "integer" }
                }
            }),
            false,
        ),
        tool(
            "qa.play_external_media",
            "Start, inspect, or stop silent loopback AirPlay audio/video or YouTube media on AudioRail::Media.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["airplay_audio", "airplay_video", "youtube", "stop", "status"] },
                    "title": { "type": "string" },
                    "artist": { "type": "string" },
                    "album": { "type": "string" },
                    "open_fullscreen": { "type": "boolean" },
                    "browse": { "type": "boolean" },
                    "duration_ms": { "type": "integer" }
                }
            }),
            false,
        ),
        tool(
            "qa.voice",
            "Drive scripted step-by-step voice states (start, thinking, speaking, finish).",
            json!({
                "type": "object",
                "properties": {
                    "step": { "type": "string", "enum": ["start", "thinking", "speaking", "finish"] }
                }
            }),
            false,
        ),
        tool(
            "qa.voice_turn",
            "Run a deterministic scripted voice turn with optional tool call and barge-in stop.",
            json!({
                "type": "object",
                "properties": {
                    "utterance": { "type": "string" },
                    "reply": { "type": "string" },
                    "speech_ms": { "type": "integer" },
                    "end_conversation": { "type": "boolean" },
                    "barge_in_stop": { "type": "boolean" },
                    "clear_tap": { "type": "boolean" }
                }
            }),
            false,
        ),
        tool(
            "qa.presence",
            "Inject, reset, or inspect presence sensor state.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["inject", "reset", "status"] },
                    "zone": { "type": "string" },
                    "lux": { "type": "number" },
                    "distance_m": { "type": "number" },
                    "ringing": { "type": "boolean" }
                }
            }),
            false,
        ),
        tool(
            "qa.events",
            "Inspect, reset, or simulate ambient event bus transitions.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["status", "reset_daily", "simulate_presence", "engage", "dismiss"] },
                    "from": { "type": "string" },
                    "to": { "type": "string" },
                    "distance_m": { "type": "number" },
                    "local_hour": { "type": "integer" },
                    "local_minute": { "type": "integer" },
                    "local_date": { "type": "string" }
                }
            }),
            false,
        ),
        tool(
            "qa.weather",
            "Seed or inspect deterministic weather snapshot state.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["seed", "status"] },
                    "condition": { "type": "string" },
                    "is_day": { "type": "boolean" },
                    "location": { "type": "string" }
                }
            }),
            false,
        ),
        tool(
            "qa.mic",
            "Override microphone mute banner and optional date string for QA.",
            json!({
                "type": "object",
                "properties": {
                    "muted": { "type": "boolean" },
                    "line": { "type": "string" },
                    "date": { "type": "string" }
                }
            }),
            false,
        ),
        tool(
            "qa.music_sim",
            "Start, update, or stop simulated music playback with artwork and synced lyrics.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["play", "update", "stop"] },
                    "title": { "type": "string" },
                    "artist": { "type": "string" },
                    "album": { "type": "string" },
                    "position_ms": { "type": "integer" },
                    "paused": { "type": "boolean" },
                    "lyrics_open": { "type": "boolean" },
                    "lyrics_empty": { "type": "boolean" },
                    "remote_controls": { "type": "boolean" }
                }
            }),
            false,
        ),
        tool(
            "qa.youtube_sim",
            "Start or stop simulated YouTube receiver active state.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["start", "stop"] }
                }
            }),
            false,
        ),
        tool(
            "qa.mirror",
            "Connect, update video-state, or disconnect simulated AirPlay mirror.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["connect", "video-state", "disconnect"] },
                    "socket_path": { "type": "string" },
                    "source": { "type": "string" },
                    "state": { "type": "string" }
                }
            }),
            false,
        ),
        tool(
            "qa.cameras_seed",
            "Seed simulated camera descriptors into the camera catalog.",
            json!({
                "type": "object",
                "properties": {
                    "cameras": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "name": { "type": "string" },
                                "rtsp_url": { "type": "string" },
                                "hls_url": { "type": "string" },
                                "snapshot_url": { "type": "string" },
                                "room": { "type": "string" },
                                "source_badge": { "type": "string" }
                            }
                        }
                    }
                }
            }),
            false,
        ),
        tool(
            "qa.stage_fixture",
            "Toggle simulated household person presence fixture.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "home": { "type": "boolean" }
                }
            }),
            false,
        ),
        tool(
            "qa.open_control",
            "Open the top control shade via Slint callback.",
            empty_obj(),
            false,
        ),
        tool(
            "qa.frame_cpu",
            "Start or stop Linux KMS GPU frame-CPU profiling.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["start", "stop"] }
                }
            }),
            false,
        ),
    ])
}

#[derive(Clone)]
struct AuditElem<'a> {
    ref_id: &'a str,
    id: &'a str,
    type_name: &'a str,
    role: &'a str,
    label: &'a str,
    value: &'a str,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    interactive: bool,
    flick_bounds: Option<[f32; 4]>,
    is_text: bool,
    is_image: bool,
    is_qr: bool,
    is_artwork: bool,
    is_divider: bool,
    modal_layer: u32,
}

fn contains_ctrl_token(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i + 4 < bytes.len() {
        if &bytes[i..i + 4] == b"ctrl" && bytes[i + 4].is_ascii_digit() {
            return true;
        }
        i += 1;
    }
    false
}

fn find_forbidden_text(text: &str) -> Option<&'static str> {
    if text.contains("{\"") {
        return Some("raw JSON fragment ({\"...)");
    }
    if text.contains("482-910") {
        return Some("placeholder code 482-910");
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("take 1") || lower.contains("take-1") {
        return Some("raw take identifier");
    }
    if lower.contains("<speech") || lower.contains("</speech") {
        return Some("leaked <speech> token");
    }
    if contains_ctrl_token(&lower) {
        return Some("leaked ctrl<N> token");
    }
    None
}

/// Deterministically audit a UI tree, QA snapshot, and optional screenshot against 7 layout & content invariants.
pub fn audit_layout(
    tree: &Value,
    snapshot: &Value,
    screenshot: Option<&SharedPixelBuffer<Rgba8Pixel>>,
) -> Value {
    let vw = tree["viewport"][0]
        .as_f64()
        .or_else(|| snapshot["viewport_width"].as_f64())
        .unwrap_or(1280.0) as f32;
    let vh = tree["viewport"][1]
        .as_f64()
        .or_else(|| snapshot["viewport_height"].as_f64())
        .unwrap_or(800.0) as f32;

    let page = snapshot["page"]
        .as_str()
        .or_else(|| tree["page"].as_str())
        .unwrap_or("")
        .to_string();
    let orientation = if snapshot["portrait"].as_bool() == Some(true) || vh > vw {
        "portrait"
    } else {
        "landscape"
    };
    let language = snapshot["spoken_languages"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(Value::as_str)
        .or_else(|| snapshot["language"].as_str())
        .unwrap_or("en")
        .to_string();

    let mut findings: Vec<Value> = Vec::new();
    let mut blockers = 0usize;
    let mut majors = 0usize;
    let mut warnings = 0usize;

    let mut push_finding = |severity: &str, code: &str, message: String, extra: Value| {
        match severity {
            "blocker" => blockers += 1,
            "major" => majors += 1,
            _ => warnings += 1,
        }
        let mut entry = json!({
            "severity": severity,
            "code": code,
            "message": message,
        });
        if let (Some(dst), Some(src)) = (entry.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        findings.push(entry);
    };

    let raw_elements = tree["elements"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mut parsed: Vec<AuditElem<'_>> = Vec::with_capacity(raw_elements.len());
    let mut modal_layer: u32 = 0;
    let mut layer_has_visual = false;
    for el in raw_elements {
        if el["opacity"].as_f64().unwrap_or(1.0) <= 0.05 {
            continue;
        }
        let Some(b) = el["bounds"].as_array() else { continue };
        if b.len() != 4 {
            continue;
        }
        let (Some(x), Some(y), Some(w), Some(h)) =
            (b[0].as_f64(), b[1].as_f64(), b[2].as_f64(), b[3].as_f64())
        else {
            continue;
        };
        let (x, y, w, h) = (x as f32, y as f32, w as f32, h as f32);
        if w <= 0.0 || h <= 0.0 {
            continue;
        }
        let ref_id = el["ref"].as_str().unwrap_or("");
        let id = el["id"].as_str().unwrap_or("");
        let type_name = el["type"].as_str().unwrap_or("");
        let role = el["role"].as_str().unwrap_or("");
        let label = el["label"].as_str().unwrap_or("");
        let value = el["value"].as_str().unwrap_or("");

        // A full-viewport modal scrim/backdrop TouchArea painted after existing content
        // starts a new foreground z-layer so modal cards are not falsely compared against
        // dimmed background screens behind the scrim.
        let is_modal_scrim = type_name == "TouchArea"
            && label.is_empty()
            && x <= 1.0
            && y <= 1.0
            && w >= vw - 2.0
            && h >= vh - 2.0;
        if is_modal_scrim && layer_has_visual {
            modal_layer += 1;
            layer_has_visual = false;
        }

        let interactive = el["interactive"].as_bool().unwrap_or_else(|| {
            type_name == "TouchArea"
                || type_name == "Flickable"
                || matches!(
                    role,
                    "Button"
                        | "Switch"
                        | "Slider"
                        | "Checkbox"
                        | "CheckBox"
                        | "Spinbox"
                        | "Tab"
                        | "ListItem"
                )
        });
        let id_lower = id.to_ascii_lowercase();
        let label_lower = label.to_ascii_lowercase();
        let is_qr = id_lower.contains("qr") || label_lower.contains("qr");
        let is_text = type_name == "Text" || role == "Text";
        let is_image = type_name == "Image" || role == "Image";
        let is_artwork = is_image
            || is_qr
            || (!interactive
                && !is_text
                && (id_lower.contains("thumb")
                    || id_lower.contains("cover")
                    || id_lower.contains("artwork")
                    || id_lower.contains("album-art")
                    || id_lower.contains("album_art")));
        let is_divider = el["is_divider"].as_bool().unwrap_or(false)
            || role.eq_ignore_ascii_case("divider")
            || (type_name == "Rectangle"
                && !interactive
                && !is_text
                && !is_image
                && !is_qr
                && ((h >= 0.5 && h <= 3.0 && w >= 40.0) || (w >= 0.5 && w <= 3.0 && h >= 40.0)));
        let flick_bounds = el.get("flick_bounds")
            .and_then(|bounds| serde_json::from_value::<[f32; 4]>(bounds.clone()).ok());

        if is_text || is_image || is_qr {
            layer_has_visual = true;
        }

        parsed.push(AuditElem {
            ref_id,
            id,
            type_name,
            role,
            label,
            value,
            x,
            y,
            w,
            h,
            interactive,
            flick_bounds,
            is_text,
            is_image,
            is_qr,
            is_artwork,
            is_divider,
            modal_layer,
        });
    }

    // 1. viewport_overflow
    for el in &parsed {
        let clipped_along_flick_axis = el.flick_bounds.is_some_and(|[fx, fy, fw, fh]| {
            if fx < -2.0 || fy < -2.0 || fx + fw > vw + 2.0 || fy + fh > vh + 2.0 {
                return false;
            }
            if fh <= 160.0 && fw >= fh * 2.0 {
                el.y >= fy - 2.0 && el.y + el.h <= fy + fh + 2.0
            } else {
                el.x >= fx - 2.0 && el.x + el.w <= fx + fw + 2.0
            }
        });
        if clipped_along_flick_axis {
            continue;
        }
        // Intentional full-bleed background/Ken Burns zoom (e.g. Photo Screensaver 1.12x pan)
        // completely covers all four viewport edges without clipping text, QR, or controls.
        let full_bleed_cover = !el.interactive
            && !el.is_text
            && !el.is_qr
            && el.x <= 0.5
            && el.y <= 0.5
            && el.x + el.w >= vw - 0.5
            && el.y + el.h >= vh - 0.5;
        if full_bleed_cover {
            continue;
        }
        if el.x < -2.0 || el.y < -2.0 || el.x + el.w > vw + 2.0 || el.y + el.h > vh + 2.0 {
            let critical = el.is_text || el.is_image || el.is_qr || el.interactive;
            let sev = if critical { "blocker" } else { "major" };
            push_finding(
                sev,
                "viewport_overflow",
                format!(
                    "{} '{}' ({}) overflows {}×{} viewport at [{:.1}, {:.1}, {:.1}, {:.1}]",
                    el.type_name, el.id, el.ref_id, vw as u32, vh as u32, el.x, el.y, el.w, el.h
                ),
                json!({
                    "ref": el.ref_id,
                    "id": el.id,
                    "bounds": [el.x, el.y, el.w, el.h],
                }),
            );
        }
    }

    // 2. sibling_overlap
    for i in 0..parsed.len() {
        let a = &parsed[i];
        if !(a.is_text || a.is_image || a.is_qr) {
            continue;
        }
        for b in &parsed[i + 1..] {
            if a.modal_layer != b.modal_layer {
                continue;
            }
            let eligible = (a.is_text && b.is_text)
                || (a.is_text && (b.is_image || b.is_qr))
                || ((a.is_image || a.is_qr) && b.is_text);
            if !eligible {
                continue;
            }
            let ix0 = a.x.max(b.x);
            let iy0 = a.y.max(b.y);
            let ix1 = (a.x + a.w).min(b.x + b.w);
            let iy1 = (a.y + a.h).min(b.y + b.h);
            let iw = ix1 - ix0;
            let ih = iy1 - iy0;
            if iw < 6.0 || ih < 6.0 {
                continue;
            }
            let inter_area = iw * ih;
            let min_area = (a.w * a.h).min(b.w * b.h).max(1.0);
            let ratio = inter_area / min_area;
            if ratio <= 0.18 {
                continue;
            }
            if ratio >= 0.90 {
                if a.is_text && b.is_text {
                    if a.label == b.label && a.value == b.value {
                        continue;
                    }
                } else if !a.is_qr && !b.is_qr {
                    // Text overlaid inside a full-bleed Image/artwork container is valid parent/child containment.
                    continue;
                }
            }
            let sev = if a.is_qr || b.is_qr || (a.is_text && b.is_text && ratio > 0.40) {
                "blocker"
            } else {
                "major"
            };
            push_finding(
                sev,
                "sibling_overlap",
                format!(
                    "{} ({}) overlaps {} ({}) by {:.0}% ({:.0}×{:.0}px)",
                    if a.id.is_empty() { a.type_name } else { a.id },
                    a.ref_id,
                    if b.id.is_empty() { b.type_name } else { b.id },
                    b.ref_id,
                    ratio * 100.0,
                    iw,
                    ih
                ),
                json!({
                    "refs": [a.ref_id, b.ref_id],
                    "ids": [a.id, b.id],
                    "overlap_ratio": (ratio * 1000.0).round() / 1000.0,
                }),
            );
        }
    }

    // 2b. divider_overlap — thin separator rules must not slice across sibling text or interactive controls.
    for (i, div) in parsed.iter().enumerate() {
        if !div.is_divider {
            continue;
        }
        let horizontal = div.w >= div.h;
        for (j, other) in parsed.iter().enumerate() {
            if i == j || other.is_divider || div.modal_layer != other.modal_layer {
                continue;
            }
            let other_id_lower = other.id.to_ascii_lowercase();
            let other_label_lower = other.label.to_ascii_lowercase();
            let other_role_lower = other.role.to_ascii_lowercase();
            let is_progress_or_slider = [
                other_id_lower.as_str(),
                other_label_lower.as_str(),
                other_role_lower.as_str(),
            ]
            .into_iter()
            .any(|s| {
                s.contains("scrub")
                    || s.contains("seek")
                    || s.contains("progress")
                    || s.contains("slider")
            });
            if !(other.is_text || other.interactive || is_progress_or_slider) {
                continue;
            }
            // Skip full-viewport / backdrop TouchArea layers (scrims, root gesture capture)
            // and invisible screen-edge back/forward swipe gesture strips.
            let edge_strip_exempt = other.type_name == "TouchArea"
                && other.id.is_empty()
                && other.label.is_empty()
                && other.w >= 24.0
                && other.h >= vh * 0.5
                && (other.x <= 1.0 || other.x + other.w >= vw - 1.0);
            if edge_strip_exempt
                || (other.type_name == "TouchArea" && other.w >= vw * 0.75 && other.h >= vh * 0.5)
            {
                continue;
            }
            // A divider nested inside a Flickable legitimately sits inside its enclosing Flickable viewport.
            if other.type_name == "Flickable"
                && div.flick_bounds.is_some_and(|[fx, fy, fw, fh]| {
                    (fx - other.x).abs() < 1.5
                        && (fy - other.y).abs() < 1.5
                        && (fw - other.w).abs() < 1.5
                        && (fh - other.h).abs() < 1.5
                })
            {
                continue;
            }
            let ix0 = div.x.max(other.x);
            let iy0 = div.y.max(other.y);
            let ix1 = (div.x + div.w).min(other.x + other.w);
            let iy1 = (div.y + div.h).min(other.y + other.h);
            let iw = ix1 - ix0;
            let ih = iy1 - iy0;
            let (thickness, span) = if horizontal { (ih, iw) } else { (iw, ih) };
            if thickness < 0.5 || span < 12.0 {
                continue;
            }
            // Skip legitimate border edges where the divider only touches the outer rim of a container.
            let touches_outer_edge = if horizontal {
                (div.y + div.h <= other.y + 2.0) || (div.y >= other.y + other.h - 2.0)
            } else {
                (div.x + div.w <= other.x + 2.0) || (div.x >= other.x + other.w - 2.0)
            };
            if touches_outer_edge {
                continue;
            }
            // Skip internal section hairlines strictly inset inside a tall card-backdrop TouchArea
            // when they do not intersect any text or slider control.
            let inset_in_card_backdrop = !other.is_text
                && !is_progress_or_slider
                && other.type_name == "TouchArea"
                && (if horizontal {
                    other.h > 64.0
                        && div.x >= other.x + 4.0
                        && div.x + div.w <= other.x + other.w - 4.0
                } else {
                    other.w > 64.0
                        && div.y >= other.y + 4.0
                        && div.y + div.h <= other.y + other.h - 4.0
                });
            if inset_in_card_backdrop {
                continue;
            }
            push_finding(
                "major",
                "divider_overlap",
                format!(
                    "divider '{}' ({}) slices across {} '{}' ({}) ({:.1}×{:.1}px)",
                    div.id,
                    div.ref_id,
                    other.type_name,
                    if other.id.is_empty() { other.label } else { other.id },
                    other.ref_id,
                    iw,
                    ih
                ),
                json!({
                    "refs": [div.ref_id, other.ref_id],
                    "ids": [div.id, other.id],
                    "divider_bounds": [div.x, div.y, div.w, div.h],
                    "target_bounds": [other.x, other.y, other.w, other.h],
                    "overlap": [round1(iw), round1(ih)],
                }),
            );
        }
    }

    // 3. small_touch_target
    for el in &parsed {
        if !el.interactive {
            continue;
        }
        let wide_slider_exempt = el.w >= 120.0 && el.h >= 24.0;
        let edge_strip_exempt = el.type_name == "TouchArea"
            && el.id.is_empty()
            && el.label.is_empty()
            && el.w >= 24.0
            && el.h >= vh * 0.5
            && (el.x <= 1.0 || el.x + el.w >= vw - 1.0);
        if (el.w < 40.0 || el.h < 40.0) && !wide_slider_exempt && !edge_strip_exempt {
            push_finding(
                "major",
                "small_touch_target",
                format!(
                    "interactive {} '{}' ({}) is {:.1}×{:.1} (< 40×40)",
                    el.type_name, el.id, el.ref_id, el.w, el.h
                ),
                json!({
                    "ref": el.ref_id,
                    "id": el.id,
                    "bounds": [el.x, el.y, el.w, el.h],
                }),
            );
        }
    }

    // 4. empty_artwork_placeholder
    if let Some(buf) = screenshot {
        let img_w = buf.width();
        let img_h = buf.height();
        if img_w > 0 && img_h > 0 {
            let sx = img_w as f32 / vw.max(1.0);
            let sy = img_h as f32 / vh.max(1.0);
            let pixels = buf.as_slice();
            for el in &parsed {
                if !el.is_artwork || el.w < 48.0 || el.h < 48.0 {
                    continue;
                }
                let px0 = (el.x * sx).floor().clamp(0.0, img_w as f32) as u32;
                let py0 = (el.y * sy).floor().clamp(0.0, img_h as f32) as u32;
                let px1 = ((el.x + el.w) * sx).ceil().clamp(0.0, img_w as f32) as u32;
                let py1 = ((el.y + el.h) * sy).ceil().clamp(0.0, img_h as f32) as u32;
                if px1 <= px0 + 3 || py1 <= py0 + 3 {
                    continue;
                }
                let mut count = 0.0f64;
                let (mut sr, mut sg, mut sb) = (0.0f64, 0.0f64, 0.0f64);
                let (mut sr2, mut sg2, mut sb2) = (0.0f64, 0.0f64, 0.0f64);
                for py in py0..py1 {
                    let row_off = (py * img_w) as usize;
                    for px in px0..px1 {
                        let p = pixels[row_off + px as usize];
                        let (r, g, b) = (p.r as f64, p.g as f64, p.b as f64);
                        sr += r;
                        sg += g;
                        sb += b;
                        sr2 += r * r;
                        sg2 += g * g;
                        sb2 += b * b;
                        count += 1.0;
                    }
                }
                if count > 0.0 {
                    let var = |sum: f64, sum2: f64| -> f64 {
                        let mean = sum / count;
                        (sum2 / count - mean * mean).max(0.0).sqrt()
                    };
                    let max_stddev = var(sr, sr2).max(var(sg, sg2)).max(var(sb, sb2));
                    if max_stddev < 1.5 {
                        push_finding(
                            "blocker",
                            "empty_artwork_placeholder",
                            format!(
                                "artwork/image {} '{}' ({}) has uniform flat fill (stddev={:.2} < 1.5)",
                                el.type_name, el.id, el.ref_id, max_stddev
                            ),
                            json!({
                                "ref": el.ref_id,
                                "id": el.id,
                                "max_stddev": (max_stddev * 100.0).round() / 100.0,
                                "bounds": [el.x, el.y, el.w, el.h],
                            }),
                        );
                    }
                }
            }
        }
    }

    // 5. non_interactive_scrubber
    let page_lower = page.to_ascii_lowercase();
    if matches!(page_lower.as_str(), "youtube" | "music" | "airplay") {
        for el in &parsed {
            if el.w < 120.0 {
                continue;
            }
            let id_lower = el.id.to_ascii_lowercase();
            let label_lower = el.label.to_ascii_lowercase();
            let role_lower = el.role.to_ascii_lowercase();
            let is_scrubber = [id_lower.as_str(), label_lower.as_str(), role_lower.as_str()]
                .into_iter()
                .any(|s| {
                    s.contains("scrub")
                        || s.contains("seek")
                        || s.contains("progress")
                        || s.contains("slider")
                });
            if !is_scrubber {
                continue;
            }
            let has_interactive = parsed.iter().any(|other| {
                other.interactive
                    && el.x.max(other.x) < (el.x + el.w).min(other.x + other.w)
                    && el.y.max(other.y) < (el.y + el.h).min(other.y + other.h)
            });
            if !has_interactive {
                push_finding(
                    "blocker",
                    "non_interactive_scrubber",
                    format!(
                        "media scrubber '{}' ({}) on '{}' has no overlapping interactive control",
                        el.id, el.ref_id, page
                    ),
                    json!({
                        "ref": el.ref_id,
                        "id": el.id,
                        "bounds": [el.x, el.y, el.w, el.h],
                    }),
                );
            }
        }
    }

    // 6. forbidden_or_raw_text
    for el in &parsed {
        for (field, txt) in [("label", el.label), ("value", el.value)] {
            if !txt.is_empty()
                && let Some(reason) = find_forbidden_text(txt)
            {
                push_finding(
                    "blocker",
                    "forbidden_or_raw_text",
                    format!("element {} ({}) {field} contains {reason}", el.id, el.ref_id),
                    json!({
                        "ref": el.ref_id,
                        "id": el.id,
                        "field": field,
                    }),
                );
            }
        }
    }
    for key in ["voice_answer", "sounds_title", "sounds_subtitle"] {
        if let Some(txt) = snapshot[key].as_str()
            && !txt.is_empty()
            && let Some(reason) = find_forbidden_text(txt)
        {
            push_finding(
                "blocker",
                "forbidden_or_raw_text",
                format!("snapshot.{key} contains {reason}"),
                json!({ "field": key }),
            );
        }
    }

    // 7. near_black_screen
    if let Some(buf) = screenshot {
        let sleep_idle = matches!(page_lower.as_str(), "clock" | "home")
            && (snapshot["focus_mode"].as_str() == Some("sleep")
                || snapshot["night"].as_bool() == Some(true));
        let screen_off = snapshot["screen_off"].as_bool() == Some(true);
        if !sleep_idle && !screen_off {
            let pixels = buf.as_slice();
            let total = pixels.len().max(1);
            let lit = pixels
                .iter()
                .filter(|px| px.r.max(px.g).max(px.b) > 20)
                .count();
            let non_black_ratio = lit as f64 / total as f64;
            if non_black_ratio < 0.005 {
                push_finding(
                    "blocker",
                    "near_black_screen",
                    format!(
                        "non_black_ratio={non_black_ratio:.4} < 0.005 on active page '{page}'"
                    ),
                    json!({
                        "non_black_ratio": (non_black_ratio * 10000.0).round() / 10000.0,
                    }),
                );
            }
        }
    }

    json!({
        "ok": true,
        "pass": blockers == 0 && majors == 0,
        "viewport": [vw as u32, vh as u32],
        "orientation": orientation,
        "page": page,
        "language": language,
        "summary": {
            "blockers": blockers,
            "majors": majors,
            "warnings": warnings,
        },
        "findings": findings,
    })
}

// ---- Non-blocking frame-paced Slint gesture state machine -----------------------------------

#[derive(Debug, Clone)]
pub enum GestureOp {
    Move([f32; 2]),
    Press([f32; 2]),
    Release([f32; 2]),
    Wait,
}

pub struct PacedGesture {
    pub ops: VecDeque<GestureOp>,
    pub start: [f32; 2],
    pub end: [f32; 2],
    pub action: String,
    pub reply: Option<oneshot::Sender<Result<Value, String>>>,
    pub last_step: Option<std::time::Instant>,
    pub step_interval: Duration,
}

impl PacedGesture {
    /// Build a realistic 20 ms tick-paced gesture (`tap`, `double_tap`, `long_press`, `swipe`, `drag`).
    /// On validation error, returns `(error, reply)` so the caller never drops the response channel.
    pub fn build(
        action: &str,
        points: &[[f32; 2]],
        duration_ms: u64,
        hold_ms: u64,
        settle_ms: u64,
        max_w: f32,
        max_h: f32,
        reply: oneshot::Sender<Result<Value, String>>,
    ) -> Result<Self, (String, oneshot::Sender<Result<Value, String>>)> {
        if let Err(err) = validate_points(points, max_w, max_h) {
            return Err((err, reply));
        }
        let start = points[0];
        let end = *points.last().unwrap();
        let mut ops = VecDeque::new();
        let settle_ticks = (settle_ms / 20).clamp(0, 50) as usize;

        match action {
            "tap" => {
                ops.push_back(GestureOp::Move(start));
                ops.push_back(GestureOp::Press(start));
                ops.push_back(GestureOp::Wait);
                ops.push_back(GestureOp::Release(start));
            }
            "double_tap" => {
                for i in 0..2 {
                    ops.push_back(GestureOp::Move(start));
                    ops.push_back(GestureOp::Press(start));
                    ops.push_back(GestureOp::Release(start));
                    if i == 0 {
                        ops.push_back(GestureOp::Wait);
                        ops.push_back(GestureOp::Wait);
                    }
                }
            }
            "long_press" => {
                let hold_ticks = (hold_ms.max(450) / 20).clamp(10, 150) as usize;
                ops.push_back(GestureOp::Move(start));
                ops.push_back(GestureOp::Press(start));
                for _ in 0..hold_ticks {
                    ops.push_back(GestureOp::Wait);
                }
                ops.push_back(GestureOp::Release(start));
            }
            "swipe" | "drag" => {
                let interpolated =
                    interpolate_path(points, (duration_ms.max(120) / 20).clamp(6, 60) as usize);
                ops.push_back(GestureOp::Move(interpolated[0]));
                ops.push_back(GestureOp::Press(interpolated[0]));
                for pt in &interpolated[1..] {
                    ops.push_back(GestureOp::Move(*pt));
                }
                if action == "drag" {
                    // Brief pause before release prevents flick inertia overshoot on sliders.
                    ops.push_back(GestureOp::Wait);
                }
                ops.push_back(GestureOp::Release(*interpolated.last().unwrap()));
            }
            other => return Err((format!("unsupported gesture action '{other}'"), reply)),
        }

        for _ in 0..settle_ticks {
            ops.push_back(GestureOp::Wait);
        }

        Ok(Self {
            ops,
            start,
            end,
            action: action.to_string(),
            reply: Some(reply),
            last_step: None,
            step_interval: Duration::from_millis(20),
        })
    }

    /// True if enough time has elapsed since the previous step (or no step has run yet).
    pub fn step_due(&self) -> bool {
        self.last_step
            .is_none_or(|t| t.elapsed() >= self.step_interval)
    }

    /// Execute one non-blocking 20 ms tick step if `step_interval` has elapsed; returns `true` when finished.
    pub fn step_if_due(&mut self, window: &slint::Window) -> bool {
        self.step_if_due_with(|op| Self::dispatch_op(window, op))
    }

    pub(crate) fn step_if_due_with(&mut self, mut dispatch: impl FnMut(&GestureOp)) -> bool {
        if !self.step_due() {
            return false;
        }
        self.last_step = Some(std::time::Instant::now());
        self.step_with(&mut dispatch)
    }

    fn dispatch_op(window: &slint::Window, op: &GestureOp) {
        let button = PointerEventButton::Left;
        match *op {
            GestureOp::Move([x, y]) => {
                window.dispatch_event(WindowEvent::PointerMoved {
                    position: LogicalPosition::new(x, y),
                });
            }
            GestureOp::Press([x, y]) => {
                let position = LogicalPosition::new(x, y);
                window.dispatch_event(WindowEvent::PointerMoved { position });
                window.dispatch_event(WindowEvent::PointerPressed { position, button });
            }
            GestureOp::Release([x, y]) => {
                window.dispatch_event(WindowEvent::PointerReleased {
                    position: LogicalPosition::new(x, y),
                    button,
                });
            }
            GestureOp::Wait => {}
        }
    }

    fn step_with(&mut self, mut dispatch: impl FnMut(&GestureOp)) -> bool {
        match self.ops.pop_front() {
            Some(op) => dispatch(&op),
            None => return true,
        }
        self.ops.is_empty()
    }

    /// Execute one non-blocking 20 ms tick step; returns `true` when finished.
    pub fn step(&mut self, window: &slint::Window) -> bool {
        self.step_with(|op| Self::dispatch_op(window, op))
    }
}

/// Interpolate a 2D polyline into `steps` cubic-eased samples for realistic finger motion.
pub fn interpolate_path(points: &[[f32; 2]], steps: usize) -> Vec<[f32; 2]> {
    if points.len() <= 1 || steps <= 1 {
        return points.to_vec();
    }
    if points.len() > 2 {
        // Respect caller-provided multi-waypoint paths while ensuring enough density.
        let mut dense = Vec::with_capacity(points.len() * 2);
        for seg in points.windows(2) {
            let sub = (steps / (points.len() - 1).max(1)).max(2);
            for i in 0..sub {
                let t = i as f32 / sub as f32;
                dense.push([
                    seg[0][0] + (seg[1][0] - seg[0][0]) * t,
                    seg[0][1] + (seg[1][1] - seg[0][1]) * t,
                ]);
            }
        }
        dense.push(*points.last().unwrap());
        return dense;
    }
    let [x0, y0] = points[0];
    let [x1, y1] = points[1];
    (0..=steps)
        .map(|i| {
            let u = i as f32 / steps as f32;
            // Smoothstep blended with linear cruise: natural finger ramp without front-loaded snap or tail stall.
            let smooth = u * u * (3.0 - 2.0 * u);
            let ease = 0.35 * u + 0.65 * smooth;
            [x0 + (x1 - x0) * ease, y0 + (y1 - y0) * ease]
        })
        .collect()
}

// ---- Linux kernel evdev touch & key injection (Layer 2 Live Hardware) -----------------------

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const SYN_REPORT: u16 = 0;
const BTN_TOUCH: u16 = 0x14a;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawInputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    kind: u16,
    code: u16,
    value: i32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct RawAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

const fn ioc_read(nr: u64, size: u64) -> u64 {
    (2 << 30) | (size << 16) | ((b'E' as u64) << 8) | nr
}

fn read_abs_info(fd: i32, code: u16) -> Option<RawAbsInfo> {
    let mut info = RawAbsInfo::default();
    let req = ioc_read(0x40 + code as u64, std::mem::size_of::<RawAbsInfo>() as u64);
    // SAFETY: EVIOCGABS writes one input_absinfo into `info`.
    let r = unsafe { libc::ioctl(fd, req as _, &mut info) };
    (r == 0 && info.maximum > info.minimum).then_some(info)
}

fn has_abs_axis(fd: i32, code: u16) -> bool {
    let mut bits = [0u8; 8];
    let req = ioc_read(0x20 + EV_ABS as u64, bits.len() as u64);
    // SAFETY: EVIOCGBIT writes at most `bits.len()` bytes.
    let r = unsafe { libc::ioctl(fd, req as _, bits.as_mut_ptr()) };
    r >= 0 && bits[(code / 8) as usize] & (1 << (code % 8)) != 0
}

fn write_ev(file: &mut std::fs::File, events: &[(u16, u16, i32)]) -> Result<(), String> {
    let mut bytes = Vec::with_capacity(events.len() * std::mem::size_of::<RawInputEvent>());
    for &(kind, code, value) in events {
        let ev = RawInputEvent {
            tv_sec: 0,
            tv_usec: 0,
            kind,
            code,
            value,
        };
        // SAFETY: RawInputEvent is repr(C) POD.
        let slice = unsafe {
            std::slice::from_raw_parts(
                (&ev as *const RawInputEvent).cast::<u8>(),
                std::mem::size_of::<RawInputEvent>(),
            )
        };
        bytes.extend_from_slice(slice);
    }
    file.write_all(&bytes).map_err(|e| format!("evdev write: {e}"))
}

/// Inject a real kernel multi-touch gesture into `/dev/input/event*` at 120 Hz, testing
/// `touch.rs`, hardware rotation (`0°`/`90°`/`180°`/`270°`), backlight wake, and WebView passthrough.
pub fn inject_evdev_gesture(
    action: &str,
    points: &[[f32; 2]],
    duration_ms: u64,
    hold_ms: u64,
    rotation_deg: u32,
    vw: f32,
    vh: f32,
) -> Result<PathBuf, String> {
    validate_points(points, vw, vh)?;
    let dev = crate::ui::touch::find_device()
        .ok_or_else(|| "no multi-touch /dev/input/event* device found".to_string())?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&dev)
        .map_err(|e| format!("open {} for evdev injection: {e}", dev.display()))?;
    let fd = file.as_raw_fd();
    let mt = has_abs_axis(fd, ABS_MT_POSITION_X);
    let (cx, cy) = if mt {
        (ABS_MT_POSITION_X, ABS_MT_POSITION_Y)
    } else {
        (ABS_X, ABS_Y)
    };
    let (ix, iy) = match (read_abs_info(fd, cx), read_abs_info(fd, cy)) {
        (Some(x), Some(y)) => (x, y),
        _ => return Err(format!("{}: missing ABS axes", dev.display())),
    };

    let to_raw = |[lx, ly]: [f32; 2]| -> (i32, i32) {
        let (u, v) = crate::ui::touch::unmap(lx, ly, rotation_deg, vw, vh);
        let rx = ix.minimum + ((ix.maximum - ix.minimum) as f32 * u).round() as i32;
        let ry = iy.minimum + ((iy.maximum - iy.minimum) as f32 * v).round() as i32;
        (rx.clamp(ix.minimum, ix.maximum), ry.clamp(iy.minimum, iy.maximum))
    };

    let press_at = |f: &mut std::fs::File, pt: [f32; 2], tracking_id: i32| -> Result<(), String> {
        let (rx, ry) = to_raw(pt);
        if mt {
            write_ev(
                f,
                &[
                    (EV_ABS, ABS_MT_SLOT, 0),
                    (EV_ABS, ABS_MT_TRACKING_ID, tracking_id),
                    (EV_ABS, cx, rx),
                    (EV_ABS, cy, ry),
                    (EV_KEY, BTN_TOUCH, 1),
                    (EV_SYN, SYN_REPORT, 0),
                ],
            )
        } else {
            write_ev(
                f,
                &[
                    (EV_ABS, cx, rx),
                    (EV_ABS, cy, ry),
                    (EV_KEY, BTN_TOUCH, 1),
                    (EV_SYN, SYN_REPORT, 0),
                ],
            )
        }
    };

    let move_to = |f: &mut std::fs::File, pt: [f32; 2]| -> Result<(), String> {
        let (rx, ry) = to_raw(pt);
        if mt {
            write_ev(
                f,
                &[
                    (EV_ABS, ABS_MT_SLOT, 0),
                    (EV_ABS, cx, rx),
                    (EV_ABS, cy, ry),
                    (EV_SYN, SYN_REPORT, 0),
                ],
            )
        } else {
            write_ev(f, &[(EV_ABS, cx, rx), (EV_ABS, cy, ry), (EV_SYN, SYN_REPORT, 0)])
        }
    };

    let release = |f: &mut std::fs::File| -> Result<(), String> {
        if mt {
            write_ev(
                f,
                &[
                    (EV_ABS, ABS_MT_SLOT, 0),
                    (EV_ABS, ABS_MT_TRACKING_ID, -1),
                    (EV_KEY, BTN_TOUCH, 0),
                    (EV_SYN, SYN_REPORT, 0),
                ],
            )
        } else {
            write_ev(f, &[(EV_KEY, BTN_TOUCH, 0), (EV_SYN, SYN_REPORT, 0)])
        }
    };

    match action {
        "tap" => {
            press_at(&mut file, points[0], 41)?;
            std::thread::sleep(Duration::from_millis(35));
            release(&mut file)?;
        }
        "double_tap" => {
            for id in [41, 42] {
                press_at(&mut file, points[0], id)?;
                std::thread::sleep(Duration::from_millis(30));
                release(&mut file)?;
                if id == 41 {
                    std::thread::sleep(Duration::from_millis(70));
                }
            }
        }
        "long_press" => {
            press_at(&mut file, points[0], 43)?;
            std::thread::sleep(Duration::from_millis(hold_ms.max(500)));
            release(&mut file)?;
        }
        "swipe" | "drag" => {
            let steps = (duration_ms.max(140) / 10).clamp(10, 80) as usize;
            let path = interpolate_path(points, steps);
            let step_wait = Duration::from_millis((duration_ms.max(140) / steps as u64).max(8));
            press_at(&mut file, path[0], 44)?;
            for pt in &path[1..] {
                std::thread::sleep(step_wait);
                move_to(&mut file, *pt)?;
            }
            if action == "drag" {
                std::thread::sleep(Duration::from_millis(30));
            }
            release(&mut file)?;
        }
        other => return Err(format!("unsupported evdev action '{other}'")),
    }
    Ok(dev)
}

/// Inject hardware volume or combo keys (`volume_up`, `volume_down`, `home_combo`) via `/dev/input/event*`.
pub fn inject_evdev_key(key: &str) -> Result<(), String> {
    let devices = crate::ui::sensors::find_key_devices();
    if devices.is_empty() {
        return Err("no volume key /dev/input/event* devices found".into());
    }
    let send_code = |code: u16, value: i32| -> Result<(), String> {
        let mut sent = false;
        for path in &devices {
            if let Ok(mut f) = std::fs::OpenOptions::new().read(true).write(true).open(path) {
                let fd = f.as_raw_fd();
                let mut bits = [0u8; 96];
                let req = ioc_read(0x20 + EV_KEY as u64, bits.len() as u64);
                let ok = unsafe { libc::ioctl(fd, req as _, bits.as_mut_ptr()) } >= 0
                    && bits[(code / 8) as usize] & (1 << (code % 8)) != 0;
                if ok {
                    write_ev(&mut f, &[(EV_KEY, code, value), (EV_SYN, SYN_REPORT, 0)])?;
                    sent = true;
                    break;
                }
            }
        }
        if sent {
            Ok(())
        } else {
            Err(format!("no input device handles key code {code}"))
        }
    };

    match key {
        "volume_up" => {
            send_code(crate::ui::sensors::KEY_VOLUMEUP, 1)?;
            std::thread::sleep(Duration::from_millis(45));
            send_code(crate::ui::sensors::KEY_VOLUMEUP, 0)?;
        }
        "volume_down" => {
            send_code(crate::ui::sensors::KEY_VOLUMEDOWN, 1)?;
            std::thread::sleep(Duration::from_millis(45));
            send_code(crate::ui::sensors::KEY_VOLUMEDOWN, 0)?;
        }
        "home_combo" => {
            send_code(crate::ui::sensors::KEY_VOLUMEUP, 1)?;
            send_code(crate::ui::sensors::KEY_VOLUMEDOWN, 1)?;
            std::thread::sleep(Duration::from_millis(60));
            send_code(crate::ui::sensors::KEY_VOLUMEUP, 0)?;
            send_code(crate::ui::sensors::KEY_VOLUMEDOWN, 0)?;
        }
        other => return Err(format!("unknown hardware key '{other}'")),
    }
    Ok(())
}

// ---- Off-UI-thread PNG, annotations, filmstrip & base64 helpers -----------------------------

const RECORDING_MAX_EDGE: u32 = 640;

/// Keep only the resolution used by motion-proof clips. Full-resolution stills
/// use the separate screenshot command.
pub fn recording_thumbnail(
    buffer: SharedPixelBuffer<Rgba8Pixel>,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let width = buffer.width();
    let height = buffer.height();
    let edge = width.max(height);
    if edge <= RECORDING_MAX_EDGE {
        return buffer;
    }
    let scaled_dimension = |n: u32| ((n * RECORDING_MAX_EDGE + edge / 2) / edge).max(1);
    let dst_width = scaled_dimension(width);
    let dst_height = scaled_dimension(height);
    let mut result = SharedPixelBuffer::new(dst_width, dst_height);
    let input = buffer.as_slice();
    let columns: Vec<_> = (0..dst_width as usize)
        .map(|x| x * width as usize / dst_width as usize)
        .collect();
    for (y, row) in result
        .make_mut_slice()
        .chunks_exact_mut(dst_width as usize)
        .enumerate()
    {
        let source_row = y * height as usize / dst_height as usize * width as usize;
        for (pixel, &x) in row.iter_mut().zip(&columns) {
            *pixel = input[source_row + x];
        }
    }
    result
}

#[derive(Clone)]
pub struct RecordedFrame {
    pub elapsed_ms: u64,
    pub ui_tick_ms: f64,
    pub page: String,
    pub state: String,
    pub rms_dbfs: f32,
    pub sounds_fullbleed: bool,
    pub home_on_states: Vec<(String, bool)>,
    pub buffer: SharedPixelBuffer<Rgba8Pixel>,
}

#[derive(Clone, Copy)]
pub struct TouchMark {
    pub start: [f32; 2],
    pub end: [f32; 2],
}

pub fn encode_png_with_stats(
    buf: &SharedPixelBuffer<Rgba8Pixel>,
    mark: Option<TouchMark>,
    save_path: Option<&Path>,
) -> Result<(Vec<u8>, Value), String> {
    encode_owned_png_with_stats(buf.clone(), mark, save_path)
}

pub(crate) fn encode_owned_png_with_stats(
    mut buf: SharedPixelBuffer<Rgba8Pixel>,
    mark: Option<TouchMark>,
    save_path: Option<&Path>,
) -> Result<(Vec<u8>, Value), String> {
    let w = buf.width();
    let h = buf.height();
    let rgba = buf.as_bytes();

    // Compute fast visual health stats before drawing any QA overlay annotations.
    let mut lit_pixels = 0u64;
    let mut luma_sum = 0u64;
    for px in rgba.chunks_exact(4) {
        let r = px[0] as u64;
        let g = px[1] as u64;
        let b = px[2] as u64;
        if r.max(g).max(b) > 20 {
            lit_pixels += 1;
        }
        luma_sum += (r * 299 + g * 587 + b * 114) / 1000;
    }
    let total = (w as u64 * h as u64).max(1);
    let non_black_ratio = lit_pixels as f64 / total as f64;
    let mean_luma = luma_sum as f64 / total as f64;

    if let Some(m) = mark {
        draw_touch_mark(buf.make_mut_bytes(), w, h, m);
    }
    let png_bytes = encode_rgba_png(buf.as_bytes(), w, h)?;
    if let Some(path) = save_path {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        std::fs::write(path, &png_bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let stats = json!({
        "width": w,
        "height": h,
        "non_black_ratio": (non_black_ratio * 10000.0).round() / 10000.0,
        "mean_luma": (mean_luma * 10.0).round() / 10.0,
    });
    Ok((png_bytes, stats))
}

pub fn encode_filmstrip_png(
    frames: &[RecordedFrame],
    save_dir: Option<&Path>,
) -> Result<(Vec<u8>, Value), String> {
    encode_filmstrip_with_frames(frames, save_dir, false, 320)
}

pub fn encode_filmstrip_with_frames(
    frames: &[RecordedFrame],
    save_dir: Option<&Path>,
    include_frames: bool,
    thumb_width: u32,
) -> Result<(Vec<u8>, Value), String> {
    if frames.is_empty() {
        return Err("no frames recorded".into());
    }
    if let Some(dir) = save_dir {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }

    let cols = 4usize.min(frames.len().max(1));
    let rows = frames.len().div_ceil(cols);
    let src_w = frames[0].buffer.width().max(1);
    let src_h = frames[0].buffer.height().max(1);
    let thumb_w = thumb_width.clamp(160, 640);
    let thumb_h = ((src_h as f32 / src_w as f32) * thumb_w as f32).round().max(120.0) as u32;
    let pad = 10u32;
    let header = 8u32;
    let sheet_w = pad + cols as u32 * (thumb_w + pad);
    let sheet_h = pad + rows as u32 * (thumb_h + header + pad);
    let mut sheet = vec![18u8; (sheet_w * sheet_h * 4) as usize];
    for px in sheet.chunks_exact_mut(4) {
        px[0] = 16;
        px[1] = 20;
        px[2] = 24;
        px[3] = 255;
    }

    let mut max_tick_ms = 0.0f64;
    let mut black_frames = 0usize;
    let mut pages = Vec::<String>::new();
    let mut states = Vec::<String>::new();
    let mut sounds_fullbleed_drops = 0usize;
    let mut entity_last_on: HashMap<&str, bool> = HashMap::new();
    let mut entity_changes: HashMap<&str, usize> = HashMap::new();
    let mut frames_png_base64 = Vec::with_capacity(if include_frames { frames.len() } else { 0 });
    let mut frame_rms_dbfs = Vec::with_capacity(if include_frames { frames.len() } else { 0 });
    let mut frame_pages = Vec::with_capacity(if include_frames { frames.len() } else { 0 });
    let mut frame_elapsed_ms = Vec::with_capacity(if include_frames { frames.len() } else { 0 });

    for (idx, frame) in frames.iter().enumerate() {
        max_tick_ms = max_tick_ms.max(frame.ui_tick_ms);
        if pages.last() != Some(&frame.page) {
            pages.push(frame.page.clone());
        }
        if states.last() != Some(&frame.state) {
            states.push(frame.state.clone());
        }
        if idx > 0 && frames[idx - 1].sounds_fullbleed && !frame.sounds_fullbleed {
            sounds_fullbleed_drops += 1;
        }
        for (id, on) in &frame.home_on_states {
            if let Some(prev) = entity_last_on.insert(id.as_str(), *on)
                && prev != *on
            {
                *entity_changes.entry(id.as_str()).or_insert(0) += 1;
            }
        }
        let fw = frame.buffer.width();
        let fh = frame.buffer.height();
        let bytes = frame.buffer.as_bytes();
        let lit = bytes
            .chunks_exact(4)
            .filter(|px| px[0].max(px[1]).max(px[2]) > 20)
            .count();
        if lit * 500 < (fw as usize * fh as usize).max(1) {
            black_frames += 1;
        }

        if include_frames && fw > 0 && fh > 0 {
            let frame_png = encode_rgba_png(bytes, fw, fh)?;
            frames_png_base64.push(base64_encode(&frame_png));
            frame_rms_dbfs.push(frame.rms_dbfs);
            frame_pages.push(frame.page.clone());
            frame_elapsed_ms.push(frame.elapsed_ms);
        }

        let col = (idx % cols) as u32;
        let row = (idx / cols) as u32;
        let ox = pad + col * (thumb_w + pad);
        let oy = pad + row * (thumb_h + header + pad) + header;

        // Audio activity bar along the 4px header above each thumbnail (gold when active).
        let level = ((frame.rms_dbfs + 60.0) / 58.0).clamp(0.0, 1.0);
        let bar_w = (thumb_w as f32 * level).round() as u32;
        for by in (oy - 6)..(oy - 2) {
            for bx in ox..(ox + thumb_w) {
                let off = ((by * sheet_w + bx) * 4) as usize;
                if bx - ox < bar_w {
                    sheet[off..off + 4].copy_from_slice(&[230, 195, 92, 255]);
                } else {
                    sheet[off..off + 4].copy_from_slice(&[38, 44, 52, 255]);
                }
            }
        }

        for ty in 0..thumb_h {
            let sy = ((ty as u64 * fh as u64) / thumb_h as u64).min(fh.saturating_sub(1) as u64) as u32;
            for tx in 0..thumb_w {
                let sx = ((tx as u64 * fw as u64) / thumb_w as u64).min(fw.saturating_sub(1) as u64) as u32;
                let src_off = ((sy * fw + sx) * 4) as usize;
                let dst_off = (((oy + ty) * sheet_w + (ox + tx)) * 4) as usize;
                if src_off + 4 <= bytes.len() && dst_off + 4 <= sheet.len() {
                    sheet[dst_off..dst_off + 4].copy_from_slice(&bytes[src_off..src_off + 4]);
                }
            }
        }
    }

    let home_blink_count = entity_changes.values().filter(|&&c| c >= 2).count();
    let png = encode_rgba_png(&sheet, sheet_w, sheet_h)?;
    let mut saved_filmstrip = None;
    if let Some(dir) = save_dir {
        let out = dir.join("filmstrip.png");
        std::fs::write(&out, &png).map_err(|e| format!("{}: {e}", out.display()))?;
        saved_filmstrip = Some(out.display().to_string());
    }
    let mut meta = json!({
        "frame_count": frames.len(),
        "duration_ms": frames.last().map_or(0, |f| f.elapsed_ms),
        "max_ui_tick_ms": (max_tick_ms * 100.0).round() / 100.0,
        "black_frames": black_frames,
        "sounds_fullbleed_drops": sounds_fullbleed_drops,
        "home_blink_count": home_blink_count,
        "pages_seen": pages,
        "states_seen": states,
        "filmstrip_path": saved_filmstrip,
    });
    if include_frames {
        meta["frames_png_base64"] = json!(frames_png_base64);
        meta["frame_rms_dbfs"] = json!(frame_rms_dbfs);
        meta["frame_pages"] = json!(frame_pages);
        meta["frame_elapsed_ms"] = json!(frame_elapsed_ms);
    }
    Ok((png, meta))
}

fn draw_touch_mark(rgba: &mut [u8], w: u32, h: u32, mark: TouchMark) {
    let mut put = |x: i32, y: i32, color: [u8; 4]| {
        if x >= 0 && y >= 0 && (x as u32) < w && (y as u32) < h {
            let idx = ((y as u32 * w + x as u32) * 4) as usize;
            rgba[idx..idx + 4].copy_from_slice(&color);
        }
    };
    let (x0, y0) = (mark.start[0].round() as i32, mark.start[1].round() as i32);
    let (x1, y1) = (mark.end[0].round() as i32, mark.end[1].round() as i32);

    // Draw trajectory line if swipe/drag moved > 4 px.
    let dx = (x1 - x0) as f32;
    let dy = (y1 - y0) as f32;
    let dist = (dx * dx + dy * dy).sqrt();
    if dist > 4.0 {
        let steps = (dist as usize).max(1);
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let lx = (x0 as f32 + dx * t).round() as i32;
            let ly = (y0 as f32 + dy * t).round() as i32;
            for ox in -1..=1 {
                for oy in -1..=1 {
                    put(lx + ox, ly + oy, [255, 92, 92, 255]);
                }
            }
        }
    }
    // Draw start ring (amber) and end crosshair (crimson).
    for deg in 0..72 {
        let rad = (deg as f32) * 5.0 * std::f32::consts::PI / 180.0;
        let rx = x0 + (12.0 * rad.cos()).round() as i32;
        let ry = y0 + (12.0 * rad.sin()).round() as i32;
        put(rx, ry, [255, 196, 64, 255]);
    }
    for d in -14..=14 {
        put(x1 + d, y1, [255, 64, 80, 255]);
        put(x1, y1 + d, [255, 64, 80, 255]);
    }
}

fn encode_rgba_png(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity((w * h / 2) as usize);
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| format!("png header: {e}"))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| format!("png data: {e}"))?;
    }
    Ok(out)
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let val = |b: u8| -> Result<u8, String> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(format!("invalid base64 byte 0x{b:02x}")),
        }
    };
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if clean.len() % 4 != 0 {
        return Err("invalid base64 length".into());
    }
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for (idx, chunk) in clean.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == clean.len();
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return Err("invalid base64 padding".into());
            }
            out.push((a << 2) | (b >> 4));
        } else if chunk[3] == b'=' {
            if !is_last {
                return Err("invalid base64 padding".into());
            }
            let c = val(chunk[2])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = val(chunk[2])?;
            let d = val(chunk[3])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }
    Ok(out)
}

/// Save native-resolution recorded frames as `frames/frame_XXXX.png` + `frames_manifest.json` off the UI thread.
pub fn encode_av_frames(frames: &[RecordedFrame], save_dir: &Path) -> Result<Value, String> {
    if frames.is_empty() {
        return Err("no frames recorded".into());
    }
    std::fs::create_dir_all(save_dir).map_err(|e| format!("{}: {e}", save_dir.display()))?;
    let frames_dir = save_dir.join("frames");
    std::fs::create_dir_all(&frames_dir).map_err(|e| format!("{}: {e}", frames_dir.display()))?;

    let mut manifest = Vec::with_capacity(frames.len());
    let mut black_frames = 0usize;
    let mut max_tick_ms = 0.0f64;

    for (idx, frame) in frames.iter().enumerate() {
        let fw = frame.buffer.width();
        let fh = frame.buffer.height();
        let bytes = frame.buffer.as_bytes();
        let lit = bytes
            .chunks_exact(4)
            .filter(|px| px[0].max(px[1]).max(px[2]) > 20)
            .count();
        if lit * 500 < (fw as usize * fh as usize).max(1) {
            black_frames += 1;
        }
        max_tick_ms = max_tick_ms.max(frame.ui_tick_ms);

        let fname = format!("frame_{idx:04}.png");
        let fpath = frames_dir.join(&fname);
        let png = encode_rgba_png(bytes, fw, fh)?;
        std::fs::write(&fpath, &png).map_err(|e| format!("{}: {e}", fpath.display()))?;

        manifest.push(json!({
            "index": idx,
            "file": format!("frames/{fname}"),
            "elapsed_ms": frame.elapsed_ms,
            "width": fw,
            "height": fh,
            "page": frame.page,
            "state": frame.state,
            "rms_dbfs": frame.rms_dbfs,
            "ui_tick_ms": (frame.ui_tick_ms * 100.0).round() / 100.0,
        }));
    }

    let manifest_path = save_dir.join("frames_manifest.json");
    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|e| format!("manifest json: {e}"))?;
    std::fs::write(&manifest_path, manifest_bytes)
        .map_err(|e| format!("{}: {e}", manifest_path.display()))?;

    Ok(json!({
        "frames_manifest": manifest_path.display().to_string(),
        "frame_count": frames.len(),
        "duration_ms": frames.last().map_or(0, |f| f.elapsed_ms),
        "black_frames": black_frames,
        "max_ui_tick_ms": (max_tick_ms * 100.0).round() / 100.0,
    }))
}

/// Parse a 16-bit integer PCM RIFF/WAVE payload into 16 kHz mono `i16` samples.
pub fn parse_pcm16_wav_to_16k_mono(bytes: &[u8]) -> Result<Vec<i16>, String> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("expected RIFF/WAVE PCM16 audio".into());
    }
    let mut pos = 12usize;
    let mut channels: Option<u16> = None;
    let mut sample_rate: Option<u32> = None;
    let mut bits_per_sample: Option<u16> = None;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_len = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let payload_start = pos + 8;
        let payload_end = payload_start
            .checked_add(chunk_len)
            .ok_or_else(|| "WAV chunk length overflow".to_string())?;
        if payload_end > bytes.len() {
            return Err("truncated WAV chunk".into());
        }
        let chunk = &bytes[payload_start..payload_end];
        if chunk_id == b"fmt " {
            if chunk.len() < 16 {
                return Err("truncated WAV fmt chunk".into());
            }
            let format_tag = u16::from_le_bytes([chunk[0], chunk[1]]);
            if format_tag != 1 {
                return Err(format!("unsupported WAV format tag {format_tag} (only PCM16 supported)"));
            }
            let ch = u16::from_le_bytes([chunk[2], chunk[3]]);
            let sr = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            let bps = u16::from_le_bytes([chunk[14], chunk[15]]);
            if ch == 0 || ch > 8 {
                return Err(format!("unsupported WAV channel count {ch}"));
            }
            if !(8_000..=192_000).contains(&sr) {
                return Err(format!("unsupported WAV sample rate {sr}"));
            }
            if bps != 16 {
                return Err(format!("unsupported WAV bit depth {bps} (only 16-bit PCM supported)"));
            }
            channels = Some(ch);
            sample_rate = Some(sr);
            bits_per_sample = Some(bps);
        } else if chunk_id == b"data" {
            data_slice = Some(chunk);
        }
        let padded = chunk_len.saturating_add(chunk_len & 1);
        pos = payload_start
            .checked_add(padded)
            .ok_or_else(|| "WAV offset overflow".to_string())?;
    }

    let ch = channels.ok_or_else(|| "missing WAV fmt chunk".to_string())? as usize;
    let sr = sample_rate.ok_or_else(|| "missing WAV sample rate".to_string())?;
    let _bps = bits_per_sample.ok_or_else(|| "missing WAV bit depth".to_string())?;
    let data = data_slice.ok_or_else(|| "missing WAV data chunk".to_string())?;
    if data.len() < ch * 2 {
        return Err("empty WAV data chunk".into());
    }

    let frame_bytes = ch * 2;
    let mono: Vec<i16> = data
        .chunks_exact(frame_bytes)
        .map(|frame| {
            let mut acc = 0i32;
            for c in 0..ch {
                acc += i16::from_le_bytes([frame[c * 2], frame[c * 2 + 1]]) as i32;
            }
            (acc / ch as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16
        })
        .collect();

    if sr == audio::CAPTURE_RATE {
        return Ok(mono);
    }
    if mono.len() < 2 {
        return Ok(mono);
    }
    let out_len = ((mono.len() as u64 * audio::CAPTURE_RATE as u64) / sr as u64).max(1) as usize;
    let mut resampled = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_pos = (i as f64) * (sr as f64) / (audio::CAPTURE_RATE as f64);
        let idx = (src_pos.floor() as usize).min(mono.len() - 1);
        let next = (idx + 1).min(mono.len() - 1);
        let frac = src_pos - (idx as f64);
        let s = (mono[idx] as f64) * (1.0 - frac) + (mono[next] as f64) * frac;
        resampled.push(s.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16);
    }
    Ok(resampled)
}

/// Mix optional deterministic kitchen/airplay acoustic interference and process through `VirtualAcousticRoom`.
pub fn apply_qa_room_and_noise(
    speech_16k: &[i16],
    room_noise: &str,
    snr_db: f32,
    room_rt60_ms: Option<u32>,
) -> Vec<i16> {
    let mut profile = audio::VirtualRoomProfile::thinksmart_75pct();
    if let Some(rt60) = room_rt60_ms {
        profile.rt60_ms = rt60.min(2000);
    }
    if room_noise == "none" && room_rt60_ms.is_none() {
        // Preserve clean near-end speech levels while still traversing VirtualAcousticRoom.
        profile.noise_dbfs = -120.0;
    }

    let active_rms = {
        let mut sum = 0.0f64;
        let mut count = 0usize;
        for &s in speech_16k {
            if s.abs() > 100 {
                sum += (s as f64) * (s as f64);
                count += 1;
            }
        }
        if count > 0 {
            (sum / count as f64).sqrt() as f32
        } else {
            2_500.0
        }
    };
    let snr = snr_db.clamp(-10.0, 40.0);
    let target_noise_rms = active_rms * 10f32.powf(-snr / 20.0);

    let mut near_end = speech_16k.to_vec();
    let mut far_end = Vec::new();
    match room_noise {
        "kitchen" => {
            let kitchen = wakeword::synthetic_kitchen_negative_pcm();
            let k_rms = {
                let sum: f64 = kitchen.iter().map(|&s| (s as f64) * (s as f64)).sum();
                (sum / kitchen.len().max(1) as f64).sqrt().max(1.0) as f32
            };
            let gain = target_noise_rms / k_rms;
            for (i, dst) in near_end.iter_mut().enumerate() {
                let n = kitchen[i % kitchen.len()] as f32 * gain;
                *dst = (*dst as f32 + n).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            }
        }
        "airplay" => {
            far_end.reserve(near_end.len());
            let amp = (target_noise_rms * 1.414).clamp(64.0, 16_000.0);
            for i in 0..near_end.len() {
                let t = i as f32 / audio::CAPTURE_RATE as f32;
                let s = 0.6 * (2.0 * std::f32::consts::PI * 220.0 * t).sin()
                    + 0.4 * (2.0 * std::f32::consts::PI * 330.0 * t).sin();
                far_end.push((s * amp).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16);
            }
        }
        _ => {}
    }

    let mut room = audio::VirtualAcousticRoom::new(profile);
    room.process_frame(&far_end, &near_end)
}

// ---- Scripted voice session & synthetic speech PCM24k ---------------------------------------

/// A deterministic transport for the real live voice loop.
pub struct ScriptedVoice {
    input: mpsc::UnboundedSender<Option<VoiceEvent>>,
    events: Mutex<mpsc::UnboundedReceiver<Option<VoiceEvent>>>,
    interrupted: AtomicBool,
    responses: std::sync::Mutex<Vec<(String, Value)>>,
    prompt_count: AtomicUsize,
    closed: AtomicBool,
}

impl Default for ScriptedVoice {
    fn default() -> Self {
        let (input, events) = mpsc::unbounded_channel();
        Self {
            input,
            events: Mutex::new(events),
            interrupted: AtomicBool::new(false),
            responses: std::sync::Mutex::default(),
            prompt_count: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        }
    }
}

impl ScriptedVoice {
    pub fn push(&self, event: VoiceEvent) {
        let _ = self.input.send(Some(event));
    }

    /// A retired reply may no longer send tools, including conversation_end.
    /// End the scripted transport itself after all queued events instead.
    pub fn finish_if_interrupted(&self) -> bool {
        if !self.interrupted.load(Ordering::Acquire) {
            return false;
        }
        let _ = self.input.send(None);
        true
    }

    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn prompt_count(&self) -> usize {
        self.prompt_count.load(Ordering::Relaxed)
    }

    pub fn responses(&self) -> Vec<(String, Value)> {
        self.responses.lock().unwrap().clone()
    }
}

/// Generate a realistic 24 kHz mono speech-envelope PCM16 buffer (`duration_ms`) so `MixBus`
/// resamples, drives the Slint speaking wave, sequences Sound Packs, and fills `AudioTap`
/// while physical hardware output stays locked at `0 dB`.
pub fn synthesize_speech_pcm24k(duration_ms: u64) -> Vec<u8> {
    let samples = ((24_000 * duration_ms.clamp(120, 4_000)) / 1000) as usize;
    let mut bytes = Vec::with_capacity(samples * 2);
    for i in 0..samples {
        let t = i as f32 / 24_000.0;
        // Syllabic 4.5 Hz envelope modulating a warm 190 Hz + 380 Hz voice-like harmonic.
        let syllable = (std::f32::consts::PI * 4.5 * t).sin().abs();
        let carrier = 0.7 * (2.0 * std::f32::consts::PI * 190.0 * t).sin()
            + 0.3 * (2.0 * std::f32::consts::PI * 380.0 * t).sin();
        let s = (syllable * carrier * 9_500.0).round() as i16;
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    bytes
}

#[async_trait::async_trait]
impl VoiceSession for ScriptedVoice {
    fn backend_name(&self) -> &'static str {
        "scripted-qa"
    }
    async fn send_pcm16_16k(&self, _: &[u8]) -> Result<(), String> {
        Ok(())
    }
    async fn commit_audio(&self) -> Result<(), String> {
        Ok(())
    }
    async fn send_text(&self, _: &str) -> Result<(), String> {
        self.prompt_count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    async fn interrupt(&self) -> Result<(), String> {
        self.interrupted.store(true, Ordering::Release);
        Ok(())
    }

    async fn send_tool_response(&self, _: &str, name: &str, response: Value) -> Result<(), String> {
        self.responses
            .lock()
            .unwrap()
            .push((name.to_owned(), response));
        Ok(())
    }

    async fn next_event(&self, timeout: Duration) -> Result<Option<VoiceEvent>, String> {
        let mut events = self.events.lock().await;
        Ok(tokio::time::timeout(timeout, events.recv())
            .await
            .ok()
            .flatten()
            .flatten())
    }

    async fn close(&self) -> Result<(), String> {
        self.closed.store(true, Ordering::Release);
        Ok(())
    }
}

#[tokio::test]
async fn interrupted_script_drains_then_ends_without_another_tool() {
    let session = ScriptedVoice::default();
    assert!(!session.finish_if_interrupted());
    session.push(VoiceEvent::TurnComplete);
    session.interrupt().await.unwrap();
    assert!(session.finish_if_interrupted());
    let timeout = Duration::from_secs(2);
    assert!(matches!(
        session.next_event(timeout).await,
        Ok(Some(VoiceEvent::TurnComplete))
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), session.next_event(timeout))
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    assert!(session.responses().is_empty());
}

// ---- Standalone Simulator Demo Fixtures (`HOME_COMPANION_QA_FIXTURES=1`) --------------------

pub struct QaDemoHomeAdapter {
    entities: std::sync::Mutex<Vec<HomeEntity>>,
}

impl Default for QaDemoHomeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl QaDemoHomeAdapter {
    pub fn new() -> Self {
        let mk = |id: &str, name: &str, state: &str, room: &str, class: &str, mut attrs: Value| {
            if !room.is_empty() {
                attrs["area_id"] = json!(room.to_ascii_lowercase().replace(' ', "_"));
                attrs["area_name"] = json!(room);
            }
            HomeEntity {
                entity_id: id.into(),
                domain: id.split_once('.').map_or("sensor", |(d, _)| d).into(),
                friendly_name: name.into(),
                device_class: class.into(),
                state: state.into(),
                attributes: attrs,
            }
        };
        let rows = vec![
            mk("person.alex", "Alex", "home", "", "", json!({})),
            mk("person.sam", "Sam", "home", "", "", json!({})),
            mk("person.atlas", "Atlas", "not_home", "", "", json!({})),
            mk("input_boolean.nova_home", "Nova", "off", "", "", json!({})),
            mk(
                "light.kitchen_island",
                "Kitchen Island",
                "on",
                "Kitchen",
                "",
                json!({
                    "brightness": 200,
                    "supported_color_modes": ["color_temp", "rgb"],
                    "color_mode": "color_temp",
                    "color_temp_kelvin": 3200,
                    "min_color_temp_kelvin": 2200,
                    "max_color_temp_kelvin": 5500,
                    "rgb_color": [255, 214, 170],
                }),
            ),
            mk("light.kitchen_cabinet", "Under Cabinet", "off", "Kitchen", "", json!({"brightness": 0})),
            mk("light.living_chandelier", "Living Room Ceiling Chandelier", "on", "Living Room", "", json!({"brightness": 210})),
            mk("light.bedroom_sconce", "Master Bedroom Accent Sconce", "off", "Bedroom", "", json!({"brightness": 0})),
            mk("switch.espresso_machine", "Espresso Machine", "off", "Kitchen", "outlet", json!({})),
            mk("light.living_floor_lamp", "Floor Lamp", "on", "Living Room", "", json!({"brightness": 160})),
            mk(
                "cover.living_blinds",
                "Window Blinds",
                "open",
                "Living Room",
                "shade",
                json!({"current_position": 80, "supported_features": 15}),
            ),
            mk(
                "fan.bedroom_ceiling",
                "Bedroom Ceiling Fan",
                "on",
                "Bedroom",
                "",
                json!({
                    "percentage": 66,
                    "percentage_step": 25,
                    "preset_modes": ["normal", "breeze", "sleep"],
                    "preset_mode": "normal",
                }),
            ),
            mk(
                "climate.hall_thermostat",
                "Thermostat",
                "heat",
                "Living Room",
                "",
                json!({
                    "current_temperature": 21.5,
                    "temperature": 22.0,
                    "min_temp": 16.0,
                    "max_temp": 30.0,
                    "target_temp_step": 0.5,
                    "hvac_modes": ["off", "cool", "heat", "auto"],
                    "fan_modes": ["auto", "low", "high"],
                    "swing_modes": ["off", "vertical"],
                }),
            ),
            mk("light.bedroom_lamp", "Bedside Lamp", "off", "Bedroom", "", json!({"brightness": 0})),
            mk("light.studio_key", "Key Light", "on", "Studio", "", json!({"brightness": 180})),
            mk("scene.movie_night", "Movie Night", "scening", "", "", json!({})),
            mk("scene.good_morning", "Good Morning", "scening", "", "", json!({})),
        ];
        Self {
            entities: std::sync::Mutex::new(rows),
        }
    }
    pub fn set_stage_presence(&self, id: &str, home: bool) -> Result<(), String> {
        let (entity_id, present, away) = match id {
            "atlas" => ("person.atlas", "home", "not_home"),
            "nova" => ("input_boolean.nova_home", "on", "off"),
            _ => return Err("unknown stage fixture".into()),
        };
        let mut entities = self.entities.lock().unwrap();
        let entity = entities.iter_mut().find(|entity| entity.entity_id == entity_id)
            .ok_or("missing stage presence fixture")?;
        entity.state = if home { present } else { away }.into();
        Ok(())
    }

}

impl HomeAdapter for QaDemoHomeAdapter {
    fn list_entities(&self) -> Vec<HomeEntity> {
        self.entities.lock().unwrap().clone()
    }

    fn get_entity(&self, id: &str) -> Option<HomeEntity> {
        self.entities
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.entity_id == id)
            .cloned()
    }

    fn set_entity(&self, id: &str, action: &str, params: &Value) -> Result<HomeEntity, String> {
        let mut guard = self.entities.lock().unwrap();
        let entry = guard
            .iter_mut()
            .find(|e| e.entity_id == id)
            .ok_or_else(|| format!("unknown entity {id}"))?;
        match action {
            "on" | "turn_on" => {
                entry.state = if entry.domain == "cover" { "open" } else { "on" }.into();
                if let Some(pct) = params.get("brightness_pct").and_then(Value::as_u64) {
                    let b = ((pct.min(100) * 255) + 50) / 100;
                    entry.attributes["brightness_pct"] = json!(pct.min(100));
                    entry.attributes["brightness"] = json!(b);
                } else if let Some(b) = params.get("brightness") {
                    entry.attributes["brightness"] = b.clone();
                }
                if let Some(k) = params.get("color_temp_kelvin").and_then(Value::as_u64) {
                    entry.attributes["color_mode"] = json!("color_temp");
                    entry.attributes["color_temp_kelvin"] = json!(k.clamp(1500, 10000));
                }
                if let Some(rgb) = params.get("rgb_color").and_then(Value::as_array) {
                    if rgb.len() == 3 {
                        let channels: Vec<u64> = rgb
                            .iter()
                            .filter_map(Value::as_u64)
                            .filter(|&v| v <= 255)
                            .collect();
                        if channels.len() == 3 {
                            entry.attributes["color_mode"] = json!("rgb");
                            entry.attributes["rgb_color"] =
                                json!([channels[0], channels[1], channels[2]]);
                        }
                    }
                }
            }
            "off" | "turn_off" => {
                entry.state = if entry.domain == "cover" { "closed" } else { "off" }.into();
            }
            "open" => {
                entry.state = "open".into();
                entry.attributes["current_position"] = json!(100);
            }
            "close" => {
                entry.state = "closed".into();
                entry.attributes["current_position"] = json!(0);
            }
            "stop" => {}
            "toggle" => {
                entry.state = if matches!(
                    entry.state.to_ascii_lowercase().as_str(),
                    "on" | "open" | "heat" | "cool" | "heat_cool" | "auto" | "dry" | "fan_only"
                ) {
                    if entry.domain == "cover" { "closed" } else { "off" }.into()
                } else if entry.domain == "cover" {
                    "open".into()
                } else if entry.domain == "climate" {
                    "heat".into()
                } else {
                    "on".into()
                };
            }
            "set_temperature" => {
                if let Some(t) = params.get("temperature").and_then(Value::as_f64) {
                    entry.attributes["temperature"] = json!(t);
                }
            }
            "set_hvac_mode" => {
                if let Some(m) = params.get("hvac_mode").and_then(Value::as_str) {
                    entry.state = m.into();
                }
            }
            "set_fan_mode" => {
                if let Some(m) = params.get("fan_mode").and_then(Value::as_str) {
                    let key = if entry.domain == "fan" {
                        "preset_mode"
                    } else {
                        "fan_mode"
                    };
                    entry.attributes[key] = json!(m);
                }
            }
            "set_swing_mode" => {
                if let Some(m) = params.get("swing_mode").and_then(Value::as_str) {
                    entry.attributes["swing_mode"] = json!(m);
                }
            }
            "set_percentage" => {
                if let Some(pct) = params.get("percentage").and_then(Value::as_u64) {
                    let p = pct.min(100);
                    entry.attributes["percentage"] = json!(p);
                    entry.state = if p == 0 { "off" } else { "on" }.into();
                }
            }
            "set_position" => {
                if let Some(pos) = params.get("position").and_then(Value::as_u64) {
                    let p = pos.min(100);
                    entry.attributes["current_position"] = json!(p);
                    entry.state = if p == 0 { "closed" } else { "open" }.into();
                }
            }
            _ => {}
        }
        let mut observed = entry.clone();
        // The service's single-entity readback omits area enrichment from the listing.
        if let Some(attributes) = observed.attributes.as_object_mut() {
            attributes.remove("area_id");
            attributes.remove("area_name");
        }
        Ok(observed)
    }

    fn activate_scene(&self, id: &str) -> Result<HomeEntity, String> {
        let friendly_name = self
            .entities
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.entity_id == id)
            .map(|e| e.friendly_name.clone())
            .unwrap_or_else(|| id.into());
        Ok(HomeEntity {
            entity_id: id.into(),
            domain: "scene".into(),
            friendly_name,
            device_class: String::new(),
            state: "scening".into(),
            attributes: json!({}),
        })
    }
}

fn write_demo_gradient_png(path: &Path, palette: u8) {
    let (w, h) = (640u32, 400u32);
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let off = ((y * w + x) * 4) as usize;
            let px = match palette {
                0 => [
                    24 + (x * 48 / w) as u8,
                    128 + (y * 84 / h) as u8,
                    118 + (x * 72 / w) as u8,
                    255,
                ], // teal/emerald
                1 => [
                    195 + (x * 50 / w) as u8,
                    120 + (y * 75 / h) as u8,
                    28 + (x * 36 / w) as u8,
                    255,
                ], // warm amber/gold
                _ => [
                    140 + (x * 80 / w) as u8,
                    95 + (y * 70 / h) as u8,
                    64,
                    255,
                ],
            };
            rgba[off..off + 4].copy_from_slice(&px);
        }
    }
    if let Ok(png) = encode_rgba_png(&rgba, w, h) {
        let _ = std::fs::write(path, png);
    }
}

/// Seed two deterministic Sound Packs (`duck`, `dump-truck`) in `packs_dir` for standalone headless runs.
pub fn seed_demo_sound_packs(packs_dir: &Path, repo_hint: Option<&Path>) -> Vec<SoundPackEntry> {
    let mut seeded = Vec::new();
    for (id, freq_a, freq_b) in [("duck", 520.0f32, 390.0f32), ("dump-truck", 140.0f32, 195.0f32)] {
        let dir = packs_dir.join(id);
        if std::fs::create_dir_all(&dir).is_err() {
            continue;
        }
        if id == "duck" {
            let img1 = dir.join("duck-1.png");
            let img2 = dir.join("duck-2.png");
            if !img1.exists() {
                write_demo_gradient_png(&img1, 0);
            }
            if !img2.exists() {
                write_demo_gradient_png(&img2, 1);
            }
        } else {
            let visual = dir.join("visual.png");
            if !visual.exists() {
                let copied = repo_hint.is_some_and(|root| {
                    let fixture = root.join("crates/spike-ui/fixtures/sounds/dump-truck.png");
                    std::fs::copy(fixture, &visual).is_ok()
                });
                if !copied {
                    write_demo_gradient_png(&visual, 2);
                }
            }
        }
        for (take, freq) in [("primary", freq_a), ("alt", freq_b)] {
            let wav = dir.join(format!("{take}.wav"));
            if !wav.exists() {
                let clip = audio::Clip::tones(&[(freq, 260), (freq * 1.15, 220)], 40, 0.45);
                let mut bytes = Vec::with_capacity(44 + clip.samples.len() * 2);
                let data_len = (clip.samples.len() * 2) as u32;
                bytes.extend_from_slice(b"RIFF");
                bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
                bytes.extend_from_slice(b"WAVEfmt ");
                bytes.extend_from_slice(&16u32.to_le_bytes());
                bytes.extend_from_slice(&1u16.to_le_bytes());
                bytes.extend_from_slice(&1u16.to_le_bytes());
                bytes.extend_from_slice(&48_000u32.to_le_bytes());
                bytes.extend_from_slice(&96_000u32.to_le_bytes());
                bytes.extend_from_slice(&2u16.to_le_bytes());
                bytes.extend_from_slice(&16u16.to_le_bytes());
                bytes.extend_from_slice(b"data");
                bytes.extend_from_slice(&data_len.to_le_bytes());
                for &s in &clip.samples {
                    bytes.extend_from_slice(&s.to_le_bytes());
                }
                let _ = std::fs::write(&wav, bytes);
            }
        }
        let pack_toml = dir.join("pack.toml");
        if !pack_toml.exists() {
            let toml_body = if id == "duck" {
                concat!(
                    "schema_version = 2\n",
                    "id = \"duck\"\n",
                    "subject = \"duck\"\n",
                    "title = \"Duck\"\n",
                    "pinned = true\n",
                    "\n",
                    "[titles]\n",
                    "en = \"Duck\"\n",
                    "he = \"ברווז\"\n",
                    "ru = \"Утка\"\n",
                    "\n",
                    "[[images]]\n",
                    "id = \"img-1\"\n",
                    "path = \"duck-1.png\"\n",
                    "\n",
                    "[[images]]\n",
                    "id = \"img-2\"\n",
                    "path = \"duck-2.png\"\n",
                    "\n",
                    "[[takes]]\n",
                    "id = \"take-1\"\n",
                    "path = \"primary.wav\"\n",
                    "image_id = \"img-1\"\n",
                    "\n",
                    "[[takes]]\n",
                    "id = \"take-2\"\n",
                    "path = \"alt.wav\"\n",
                    "image_id = \"img-2\"\n",
                )
            } else {
                concat!(
                    "schema_version = 2\n",
                    "id = \"dump-truck\"\n",
                    "subject = \"dump-truck\"\n",
                    "title = \"Dump Truck\"\n",
                    "pinned = false\n",
                    "\n",
                    "[titles]\n",
                    "en = \"Dump Truck\"\n",
                    "he = \"משאית עפר\"\n",
                    "ru = \"Самосвал\"\n",
                    "\n",
                    "[[images]]\n",
                    "id = \"img-1\"\n",
                    "path = \"visual.png\"\n",
                    "\n",
                    "[[takes]]\n",
                    "id = \"take-1\"\n",
                    "path = \"primary.wav\"\n",
                    "image_id = \"img-1\"\n",
                    "\n",
                    "[[takes]]\n",
                    "id = \"take-2\"\n",
                    "path = \"alt.wav\"\n",
                    "image_id = \"img-1\"\n",
                )
            };
            let _ = std::fs::write(&pack_toml, toml_body);
        }
        if let Ok(entry) = SoundPackEntry::from_pack_dir(&dir) {
            seeded.push(entry);
        }
    }
    seeded
}

/// Check whether explicit audible speaker output is permitted right now.
pub fn check_audible_permission() -> Result<(), String> {
    if std::env::var_os("QUACK_QA_ALLOW_SPEAKER").is_none()
        && std::env::var_os("HOME_COMPANION_QA_ALLOW_SPEAKER").is_none()
    {
        return Err(
            "speaker audio is locked to 0 dB by default; set QUACK_QA_ALLOW_SPEAKER=1 \
             (--allow-speaker-audio) to test physical speaker output"
                .into(),
        );
    }
    let (_, _, _, hour, _) = crate::ui::screen::local_now();
    if !(9..20).contains(&hour)
        && std::env::var_os("QUACK_QA_FORCE_NIGHT_AUDIO").is_none()
        && std::env::var_os("HOME_COMPANION_QA_FORCE_NIGHT_AUDIO").is_none()
    {
        return Err(format!(
            "quiet-hours interlock active (local hour {hour:02}:00 is outside 09:00–20:00); \
             refusing audible speaker output without QUACK_QA_FORCE_NIGHT_AUDIO=1"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_annotations_preserve_source_pixels_and_unmarked_stats() {
        let input = SharedPixelBuffer::new(48, 32);
        let mark = Some(TouchMark { start: [12.0, 12.0], end: [32.0, 20.0] });
        let (plain, stats) = encode_png_with_stats(&input, None, None).unwrap();
        let (annotated, marked_stats) = encode_png_with_stats(&input, mark, None).unwrap();
        assert_ne!(plain, annotated);
        assert_eq!(stats, marked_stats);
        assert!(input.as_bytes().iter().all(|&value| value == 0));
        assert_eq!(encode_owned_png_with_stats(input, mark, None).unwrap(), (annotated, stats));
    }

    #[test]
    fn recording_frames_store_only_motion_proof_resolution() {
        for (width, height, dst_width, dst_height) in [
            (1280, 800, 640, 400),
            (800, 1280, 400, 640),
            (320, 200, 320, 200),
        ] {
            let mut input = SharedPixelBuffer::new(width, height);
            let mark = Rgba8Pixel { r: 80, g: 160, b: 240, a: 255 };
            input.make_mut_slice()[0] = mark;
            let output = recording_thumbnail(input);
            assert_eq!((output.width(), output.height()), (dst_width, dst_height));
            assert_eq!(output.as_slice()[0], mark);
            assert!(output.as_bytes().len() <= 640 * 400 * 4);
        }
    }

    #[test]
    fn base64_roundtrip_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"quack"), "cXVhY2s=");
    }

    #[test]
    fn interpolate_path_preserves_endpoints_and_monotonic_progress() {
        let path = interpolate_path(&[[640.0, 20.0], [640.0, 260.0]], 12);
        assert_eq!(path.len(), 13);
        assert_eq!(path[0], [640.0, 20.0]);
        assert_eq!(*path.last().unwrap(), [640.0, 260.0]);
        for w in path.windows(2) {
            assert!(w[1][1] >= w[0][1]);
        }
    }

    #[test]
    fn synthesize_speech_produces_non_silent_24k_pcm() {
        let pcm = synthesize_speech_pcm24k(400);
        assert_eq!(pcm.len(), 9_600 * 2);
        let peak = pcm
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
            .max()
            .unwrap();
        assert!(peak > 4_000);
    }

    #[test]
    fn qa_demo_home_adapter_domain_controls() {
        let adapter = QaDemoHomeAdapter::new();

        // Light color temperature clamping and RGB updates
        let light = adapter
            .set_entity(
                "light.kitchen_island",
                "turn_on",
                &json!({"color_temp_kelvin": 12000, "rgb_color": [12, 34, 56]}),
            )
            .unwrap();
        assert_eq!(light.state, "on");
        assert_eq!(light.attributes["color_temp_kelvin"], 10000);
        assert_eq!(light.attributes["rgb_color"], json!([12, 34, 56]));

        let light_low = adapter
            .set_entity(
                "light.kitchen_island",
                "on",
                &json!({"color_temp_kelvin": 500, "rgb_color": [300, 10, 20]}),
            )
            .unwrap();
        assert_eq!(light_low.attributes["color_temp_kelvin"], 1500);
        // Invalid out-of-range rgb_color leaves previous value untouched
        assert_eq!(light_low.attributes["rgb_color"], json!([12, 34, 56]));

        // Cover open, set_position, stop, close
        let cover_pos = adapter
            .set_entity("cover.living_blinds", "set_position", &json!({"position": 45}))
            .unwrap();
        assert_eq!(cover_pos.state, "open");
        assert_eq!(cover_pos.attributes["current_position"], 45);

        let cover_stopped = adapter
            .set_entity("cover.living_blinds", "stop", &json!({}))
            .unwrap();
        assert_eq!(cover_stopped.state, "open");
        assert_eq!(cover_stopped.attributes["current_position"], 45);

        let cover_closed = adapter
            .set_entity("cover.living_blinds", "close", &json!({}))
            .unwrap();
        assert_eq!(cover_closed.state, "closed");
        assert_eq!(cover_closed.attributes["current_position"], 0);

        let cover_opened = adapter
            .set_entity("cover.living_blinds", "open", &json!({}))
            .unwrap();
        assert_eq!(cover_opened.state, "open");
        assert_eq!(cover_opened.attributes["current_position"], 100);

        // Fan preset mode via set_fan_mode
        let fan = adapter
            .set_entity(
                "fan.bedroom_ceiling",
                "set_fan_mode",
                &json!({"fan_mode": "breeze"}),
            )
            .unwrap();
        assert_eq!(fan.attributes["preset_mode"], "breeze");
    }

    #[test]
    fn qa_tool_descriptors_are_complete_and_gemini_safe() {
        let list = qa_tool_descriptors();
        let arr = list.as_array().expect("qa_tool_descriptors returns array");
        let names: HashSet<&str> = arr.iter().filter_map(|t| t["name"].as_str()).collect();
        for expected in [
            "qa.lease",
            "qa.snapshot",
            "qa.ui_tree",
            "qa.audit_layout",
            "qa.act",
            "qa.touch",
            "qa.wait_for",
            "qa.screenshot",
            "qa.record",
            "qa.record_av",
            "qa.audio_tap",
            "qa.timeline",
            "qa.speak_audio",
            "qa.play_external_media",
            "qa.voice",
            "qa.voice_turn",
            "qa.presence",
            "qa.events",
            "qa.weather",
            "qa.mic",
            "qa.music_sim",
            "qa.youtube_sim",
            "qa.mirror",
            "qa.cameras_seed",
            "qa.stage_fixture",
            "qa.open_control",
            "qa.frame_cpu",
        ] {
            assert!(names.contains(expected), "missing descriptor for {expected}");
        }
        for item in arr {
            let name = item["name"].as_str().unwrap();
            assert!(!item["description"].as_str().unwrap_or("").is_empty());
            quack_agent::mcp_server::assert_gemini_safe_schema(&item["inputSchema"], name, true)
                .unwrap_or_else(|e| panic!("Gemini schema error for {name}: {e}"));
        }
    }

    fn non_black_buf(w: u32, h: u32) -> SharedPixelBuffer<Rgba8Pixel> {
        let mut buf = SharedPixelBuffer::new(w, h);
        for (y, row) in buf.make_mut_slice().chunks_exact_mut(w as usize).enumerate() {
            for (x, px) in row.iter_mut().enumerate() {
                *px = Rgba8Pixel {
                    r: (30 + (x as u32 * 180 / w.max(1))) as u8,
                    g: (40 + (y as u32 * 160 / h.max(1))) as u8,
                    b: 90,
                    a: 255,
                };
            }
        }
        buf
    }

    #[test]
    fn audit_layout_catches_all_defects_and_passes_clean_layout() {
        let snap_portrait = json!({
            "page": "settings",
            "portrait": true,
            "focus_mode": "off",
            "screen_off": false,
            "spoken_languages": ["en"],
        });

        // (a) Portrait QR overflow (x=360, w=872 on 800x1280)
        let qr_overflow_tree = json!({
            "viewport": [800, 1280],
            "elements": [
                {
                    "ref": "@e1",
                    "id": "companion-qr-image",
                    "type": "Image",
                    "bounds": [360.0, 200.0, 872.0, 280.0],
                    "opacity": 1.0,
                    "interactive": false
                }
            ]
        });
        let report_a = audit_layout(&qr_overflow_tree, &snap_portrait, Some(&non_black_buf(800, 1280)));
        assert_eq!(report_a["pass"], false);
        assert!(
            report_a["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["code"] == "viewport_overflow" && f["severity"] == "blocker"),
            "expected blocker viewport_overflow: {report_a}"
        );

        // (b) Static YouTube scrubber with zero interactive overlap
        let yt_snap = json!({
            "page": "youtube",
            "portrait": false,
            "focus_mode": "off",
            "screen_off": false,
        });
        let yt_tree = json!({
            "viewport": [1280, 800],
            "elements": [
                {
                    "ref": "@e1",
                    "id": "youtube-progress-bar",
                    "type": "Rectangle",
                    "label": "Playback progress",
                    "bounds": [120.0, 700.0, 1040.0, 24.0],
                    "opacity": 1.0,
                    "interactive": false
                }
            ]
        });
        let report_b = audit_layout(&yt_tree, &yt_snap, Some(&non_black_buf(1280, 800)));
        assert_eq!(report_b["pass"], false);
        assert!(
            report_b["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["code"] == "non_interactive_scrubber" && f["severity"] == "blocker"),
            "expected blocker non_interactive_scrubber: {report_b}"
        );

        // (c) Flat uniform Image::default() thumbnail box on a real SharedPixelBuffer
        let mut flat_thumb_buf = non_black_buf(1280, 800);
        {
            let w = flat_thumb_buf.width() as usize;
            let px = flat_thumb_buf.make_mut_slice();
            for y in 100..260 {
                for x in 100..260 {
                    px[y * w + x] = Rgba8Pixel { r: 24, g: 28, b: 34, a: 255 };
                }
            }
        }
        let thumb_tree = json!({
            "viewport": [1280, 800],
            "elements": [
                {
                    "ref": "@e1",
                    "id": "sound-pack-thumb",
                    "type": "Image",
                    "bounds": [100.0, 100.0, 160.0, 160.0],
                    "opacity": 1.0,
                    "interactive": false
                }
            ]
        });
        let report_c = audit_layout(&thumb_tree, &json!({ "page": "sounds-library" }), Some(&flat_thumb_buf));
        assert_eq!(report_c["pass"], false);
        assert!(
            report_c["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["code"] == "empty_artwork_placeholder" && f["severity"] == "blocker"),
            "expected blocker empty_artwork_placeholder: {report_c}"
        );
        // A TouchArea whose id happens to contain substring "art" (e.g. "restart-touch")
        // over a flat tonal button surface must NOT be misclassified as empty artwork.
        let restart_btn_tree = json!({
            "viewport": [1280, 800],
            "elements": [
                {
                    "ref": "@e1",
                    "id": "QuackSettingsPage::restart-touch",
                    "type": "TouchArea",
                    "bounds": [100.0, 100.0, 160.0, 160.0],
                    "opacity": 1.0,
                    "interactive": true
                }
            ]
        });
        let report_restart =
            audit_layout(&restart_btn_tree, &json!({ "page": "quack-settings" }), Some(&flat_thumb_buf));
        assert_eq!(
            report_restart["pass"], true,
            "restart-touch must not trigger empty_artwork_placeholder via 'art' substring: {report_restart}"
        );

        // (d) Overlapping text siblings
        let overlap_tree = json!({
            "viewport": [1280, 800],
            "elements": [
                {
                    "ref": "@e1",
                    "id": "title-a",
                    "type": "Text",
                    "label": "Kitchen Light",
                    "bounds": [100.0, 100.0, 200.0, 40.0],
                    "opacity": 1.0,
                    "interactive": false
                },
                {
                    "ref": "@e2",
                    "id": "title-b",
                    "type": "Text",
                    "label": "Living Room",
                    "bounds": [130.0, 108.0, 200.0, 40.0],
                    "opacity": 1.0,
                    "interactive": false
                }
            ]
        });
        let report_d = audit_layout(&overlap_tree, &json!({ "page": "home-app" }), None);
        assert_eq!(report_d["pass"], false);
        assert!(
            report_d["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["code"] == "sibling_overlap" && f["severity"] == "blocker"),
            "expected blocker sibling_overlap: {report_d}"
        );

        // (e) Raw JSON / <speech> leak
        let leak_tree = json!({
            "viewport": [1280, 800],
            "elements": [
                {
                    "ref": "@e1",
                    "id": "voice-answer",
                    "type": "Text",
                    "label": "<speech>{\"ok\":true}</speech>",
                    "bounds": [100.0, 100.0, 400.0, 40.0],
                    "opacity": 1.0,
                    "interactive": false
                }
            ]
        });
        let report_e = audit_layout(&leak_tree, &json!({ "page": "home", "voice_answer": "ctrl42" }), None);
        assert_eq!(report_e["pass"], false);
        assert!(
            report_e["findings"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|f| f["code"] == "forbidden_or_raw_text" && f["severity"] == "blocker")
                .count()
                >= 2,
            "expected forbidden_or_raw_text findings: {report_e}"
        );

        // (f) Clean valid layout passes
        let clean_tree = json!({
            "viewport": [1280, 800],
            "elements": [
                {
                    "ref": "@e1",
                    "id": "album-cover",
                    "type": "Image",
                    "bounds": [64.0, 120.0, 260.0, 260.0],
                    "opacity": 1.0,
                    "interactive": false
                },
                {
                    "ref": "@e2",
                    "id": "track-title",
                    "type": "Text",
                    "label": "Golden Hour",
                    "bounds": [360.0, 140.0, 500.0, 48.0],
                    "opacity": 1.0,
                    "interactive": false
                },
                {
                    "ref": "@e3",
                    "id": "music-scrubber-touch",
                    "type": "TouchArea",
                    "label": "Playback scrubber",
                    "bounds": [360.0, 620.0, 760.0, 44.0],
                    "opacity": 1.0,
                    "interactive": true
                },
                {
                    "ref": "@e4",
                    "id": "QuackSettingsPage::restart-touch",
                    "type": "TouchArea",
                    "label": "Restart Quack",
                    "bounds": [64.0, 620.0, 220.0, 48.0],
                    "opacity": 1.0,
                    "interactive": true
                }
            ]
        });
        let clean_snap = json!({
            "page": "music",
            "portrait": false,
            "focus_mode": "off",
            "screen_off": false,
            "spoken_languages": ["en"],
        });
        let report_clean = audit_layout(&clean_tree, &clean_snap, Some(&non_black_buf(1280, 800)));
        assert_eq!(report_clean["pass"], true, "expected clean pass: {report_clean}");
        assert_eq!(report_clean["summary"]["blockers"], 0);
        assert_eq!(report_clean["summary"]["majors"], 0);

        // (g) Intentional full-bleed Ken Burns photo zoom on 800x1280 portrait passes cleanly,
        // while a partially clipped bottom music bar on 1280x800 still fails viewport_overflow.
        let ken_burns_tree = json!({
            "viewport": [800, 1280],
            "elements": [
                {
                    "ref": "@e1",
                    "id": "PhotoScreensaver::img-a",
                    "type": "Image",
                    "bounds": [-48.2, -79.2, 896.0, 1433.6],
                    "opacity": 1.0,
                    "interactive": false
                }
            ]
        });
        let report_kb = audit_layout(
            &ken_burns_tree,
            &json!({ "page": "photos", "portrait": true }),
            Some(&non_black_buf(800, 1280)),
        );
        assert_eq!(report_kb["pass"], true, "full-bleed Ken Burns zoom must not false-flag: {report_kb}");
        assert_eq!(report_kb["summary"]["blockers"], 0);
        assert_eq!(report_kb["summary"]["majors"], 0);

        let clipped_bar_tree = json!({
            "viewport": [1280, 800],
            "elements": [
                {
                    "ref": "@e1",
                    "id": "CompanionWindow::music-bar",
                    "type": "Rectangle",
                    "bounds": [448.0, 726.0, 760.0, 88.0],
                    "opacity": 1.0,
                    "interactive": false
                },
                {
                    "ref": "@e2",
                    "id": "MusicBar::play-touch",
                    "type": "TouchArea",
                    "bounds": [1080.0, 734.0, 72.0, 72.0],
                    "opacity": 1.0,
                    "interactive": true
                }
            ]
        });
        let report_bar = audit_layout(
            &clipped_bar_tree,
            &json!({ "page": "music", "portrait": false }),
            Some(&non_black_buf(1280, 800)),
        );
        assert_eq!(report_bar["pass"], false, "partially clipped bottom MusicBar must still fail: {report_bar}");
        assert!(
            report_bar["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["code"] == "viewport_overflow" && f["severity"] == "blocker"),
            "expected blocker viewport_overflow on MusicBar::play-touch: {report_bar}"
        );

        // (h) Partially clipped vertical Flickable viewport + rows on 800x1280 pass cleanly,
        // while cross-axis horizontal overflow inside the Flickable still fails blocker viewport_overflow.
        let flick_tree = json!({
            "viewport": [800, 1280],
            "elements": [
                {
                    "ref": "@e1",
                    "id": "Flickable",
                    "type": "Flickable",
                    "bounds": [28.0, 750.0, 744.0, 506.0],
                    "opacity": 1.0,
                    "interactive": true
                },
                {
                    "ref": "@e2",
                    "id": "",
                    "type": "Rectangle",
                    "flick_bounds": [28.0, 750.0, 744.0, 506.0],
                    "bounds": [28.0, 750.0, 744.0, 1308.0],
                    "opacity": 1.0,
                    "interactive": false
                },
                {
                    "ref": "@e3",
                    "id": "YouTubeUpNextRow::row-touch",
                    "type": "TouchArea",
                    "flick_bounds": [28.0, 750.0, 744.0, 506.0],
                    "bounds": [28.0, 1230.0, 744.0, 108.0],
                    "opacity": 1.0,
                    "interactive": true
                },
                {
                    "ref": "@e4",
                    "id": "",
                    "type": "Text",
                    "label": "Next clipped row title",
                    "flick_bounds": [28.0, 750.0, 744.0, 506.0],
                    "bounds": [212.0, 1246.0, 544.0, 48.0],
                    "opacity": 1.0,
                    "interactive": false
                }
            ]
        });
        let report_flick = audit_layout(
            &flick_tree,
            &json!({ "page": "youtube", "portrait": true }),
            Some(&non_black_buf(800, 1280)),
        );
        assert!(
            !report_flick["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["code"] == "viewport_overflow"),
            "clipped Flickable rows must not trigger viewport_overflow: {report_flick}"
        );

        // A fixed sibling shares the row's geometry, but has no Flickable ancestor.
        let mut fixed_tree = flick_tree.clone();
        let fixed = &mut fixed_tree["elements"][2];
        fixed.as_object_mut().unwrap().remove("flick_bounds");
        fixed["id"] = json!("fixed-button");
        let fixed_report = audit_layout(&fixed_tree, &json!({"page": "youtube"}), None);
        assert!(fixed_report["findings"].as_array().unwrap().iter().any(|finding|
            finding["id"] == "fixed-button" && finding["code"] == "viewport_overflow"
        ), "{fixed_report}");

        let flick_x_overflow_tree = json!({
            "viewport": [800, 1280],
            "elements": [
                {
                    "ref": "@e1",
                    "id": "Flickable",
                    "type": "Flickable",
                    "bounds": [28.0, 750.0, 744.0, 506.0],
                    "opacity": 1.0,
                    "interactive": true
                },
                {
                    "ref": "@e2",
                    "id": "",
                    "type": "Text",
                    "label": "Too wide label",
                    "flick_bounds": [28.0, 750.0, 744.0, 506.0],
                    "bounds": [700.0, 800.0, 150.0, 48.0],
                    "opacity": 1.0,
                    "interactive": false
                }
            ]
        });
        let report_flick_x = audit_layout(
            &flick_x_overflow_tree,
            &json!({ "page": "youtube", "portrait": true }),
            Some(&non_black_buf(800, 1280)),
        );
        assert!(
            report_flick_x["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["code"] == "viewport_overflow" && f["severity"] == "blocker"),
            "cross-axis overflow inside Flickable must still fail blocker viewport_overflow: {report_flick_x}"
        );

        // (i) Full-height unnamed side edge-swipe TouchArea strips (>=24px wide, anchored to viewport
        // edges) are exempt from small_touch_target, whereas interior narrow buttons or labeled edge
        // controls still fail as major.
        let edge_strip_tree = json!({
            "viewport": [1280, 800],
            "elements": [
                {
                    "ref": "@e1",
                    "id": "",
                    "type": "TouchArea",
                    "label": "",
                    "bounds": [0.0, 28.0, 28.0, 720.0],
                    "opacity": 1.0,
                    "interactive": true
                },
                {
                    "ref": "@e2",
                    "id": "",
                    "type": "TouchArea",
                    "label": "",
                    "bounds": [1252.0, 88.0, 28.0, 660.0],
                    "opacity": 1.0,
                    "interactive": true
                }
            ]
        });
        let report_edge = audit_layout(
            &edge_strip_tree,
            &json!({ "page": "youtube", "portrait": false }),
            Some(&non_black_buf(1280, 800)),
        );
        assert_eq!(
            report_edge["summary"]["majors"], 0,
            "unnamed full-height screen-edge gesture strips must not fail small_touch_target: {report_edge}"
        );

        let narrow_interior_tree = json!({
            "viewport": [1280, 800],
            "elements": [
                {
                    "ref": "@e1",
                    "id": "",
                    "type": "TouchArea",
                    "label": "",
                    "bounds": [400.0, 28.0, 28.0, 720.0],
                    "opacity": 1.0,
                    "interactive": true
                },
                {
                    "ref": "@e2",
                    "id": "back-btn",
                    "type": "TouchArea",
                    "label": "Back",
                    "bounds": [0.0, 28.0, 28.0, 720.0],
                    "opacity": 1.0,
                    "interactive": true
                }
            ]
        });
        let report_narrow = audit_layout(
            &narrow_interior_tree,
            &json!({ "page": "youtube", "portrait": false }),
            Some(&non_black_buf(1280, 800)),
        );
        assert_eq!(
            report_narrow["summary"]["majors"], 2,
            "interior narrow touch targets and labeled edge controls must still fail small_touch_target: {report_narrow}"
        );

        // (j) A foreground modal separated by a full-viewport scrim TouchArea must not false-flag
        // sibling_overlap against background text behind the scrim, while overlapping text inside
        // the same modal still fails as blocker.
        let modal_tree = json!({
            "viewport": [800, 1280],
            "elements": [
                { "ref": "@e1", "id": "", "type": "Text", "label": "Background setting", "bounds": [120.0, 400.0, 320.0, 28.0], "opacity": 1.0, "interactive": false },
                { "ref": "@e2", "id": "", "type": "TouchArea", "label": "", "bounds": [0.0, 0.0, 800.0, 1280.0], "opacity": 1.0, "interactive": true },
                { "ref": "@e3", "id": "", "type": "Text", "label": "Link Photo Album", "bounds": [120.0, 400.0, 320.0, 28.0], "opacity": 1.0, "interactive": false }
            ]
        });
        let report_modal = audit_layout(&modal_tree, &json!({ "page": "quack-settings", "portrait": true }), Some(&non_black_buf(800, 1280)));
        assert_eq!(report_modal["summary"]["blockers"], 0, "modal over scrim must not overlap background: {report_modal}");

        let modal_collision_tree = json!({
            "viewport": [800, 1280],
            "elements": [
                { "ref": "@e1", "id": "", "type": "Text", "label": "Background setting", "bounds": [120.0, 400.0, 320.0, 28.0], "opacity": 1.0, "interactive": false },
                { "ref": "@e2", "id": "", "type": "TouchArea", "label": "", "bounds": [0.0, 0.0, 800.0, 1280.0], "opacity": 1.0, "interactive": true },
                { "ref": "@e3", "id": "", "type": "Text", "label": "Link Photo Album", "bounds": [120.0, 400.0, 320.0, 28.0], "opacity": 1.0, "interactive": false },
                { "ref": "@e4", "id": "", "type": "Text", "label": "Colliding subtitle", "bounds": [120.0, 402.0, 320.0, 28.0], "opacity": 1.0, "interactive": false }
            ]
        });
        let report_modal_collision = audit_layout(&modal_collision_tree, &json!({ "page": "quack-settings", "portrait": true }), Some(&non_black_buf(800, 1280)));
        assert!(
            report_modal_collision["findings"].as_array().unwrap().iter().any(|f| f["code"] == "sibling_overlap" && f["severity"] == "blocker"),
            "overlapping elements inside the same foreground modal must still fail blocker: {report_modal_collision}"
        );
    }

    #[test]
    fn audit_layout_divider_overlap_catches_slicing_rule_and_allows_clean_spacing() {
        let non_black_buf = |w: u32, h: u32| {
            let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
            for (idx, px) in buf.make_mut_slice().iter_mut().enumerate() {
                let v = ((idx * 37) % 180 + 40) as u8;
                *px = Rgba8Pixel::new(v, v.wrapping_add(20), v.wrapping_add(40), 255);
            }
            buf
        };

        // (a) A 1px horizontal divider slicing through both a text timestamp and an interactive
        // slider sibling at y+7px must fail with major `divider_overlap` findings.
        let slicing_tree = json!({
            "viewport": [1280, 800],
            "elements": [
                {
                    "ref": "@e1",
                    "id": "",
                    "type": "Text",
                    "label": "1:24",
                    "bounds": [24.0, 629.0, 54.0, 30.0],
                    "opacity": 1.0,
                    "interactive": false
                },
                {
                    "ref": "@e2",
                    "id": "QuackAirPlayApp::scrub-touch",
                    "type": "TouchArea",
                    "role": "Slider",
                    "label": "Seek track position",
                    "bounds": [80.0, 629.0, 1120.0, 30.0],
                    "opacity": 1.0,
                    "interactive": true
                },
                {
                    "ref": "@e3",
                    "id": "",
                    "type": "Rectangle",
                    "role": "divider",
                    "is_divider": true,
                    "bounds": [24.0, 636.0, 1232.0, 1.0],
                    "opacity": 1.0,
                    "interactive": false
                }
            ]
        });
        let report_slicing = audit_layout(
            &slicing_tree,
            &json!({ "page": "airplay", "portrait": false }),
            Some(&non_black_buf(1280, 800)),
        );
        let slicing_findings: Vec<&Value> = report_slicing["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["code"] == "divider_overlap" && f["severity"] == "major")
            .collect();
        assert_eq!(
            slicing_findings.len(),
            2,
            "1px divider slicing text and slider at y+7px must flag both as major divider_overlap: {report_slicing}"
        );
        assert_eq!(report_slicing["pass"], false);

        // (b) A clean 1px divider placed strictly below both siblings (gap >= 4px) plus a header
        // bottom border touching only the outer 1px edge of a container must pass with 0 findings.
        let clean_tree = json!({
            "viewport": [1280, 800],
            "elements": [
                {
                    "ref": "@e1",
                    "id": "AppHeader::back-touch",
                    "type": "TouchArea",
                    "role": "Button",
                    "label": "Back",
                    "bounds": [24.0, 0.0, 120.0, 64.0],
                    "opacity": 1.0,
                    "interactive": true
                },
                {
                    "ref": "@e2",
                    "id": "",
                    "type": "Rectangle",
                    "role": "divider",
                    "is_divider": true,
                    "bounds": [24.0, 63.0, 1232.0, 1.0],
                    "opacity": 1.0,
                    "interactive": false
                },
                {
                    "ref": "@e3",
                    "id": "",
                    "type": "Text",
                    "label": "1:24",
                    "bounds": [24.0, 626.0, 54.0, 36.0],
                    "opacity": 1.0,
                    "interactive": false
                },
                {
                    "ref": "@e4",
                    "id": "QuackAirPlayApp::scrub-touch",
                    "type": "TouchArea",
                    "role": "Slider",
                    "label": "Seek track position",
                    "bounds": [80.0, 626.0, 1120.0, 36.0],
                    "opacity": 1.0,
                    "interactive": true
                },
                {
                    "ref": "@e5",
                    "id": "",
                    "type": "Rectangle",
                    "role": "divider",
                    "is_divider": true,
                    "bounds": [24.0, 670.0, 1232.0, 1.0],
                    "opacity": 1.0,
                    "interactive": false
                }
            ]
        });
        let report_clean = audit_layout(
            &clean_tree,
            &json!({ "page": "airplay", "portrait": false }),
            Some(&non_black_buf(1280, 800)),
        );
        assert_eq!(
            report_clean["summary"]["blockers"], 0,
            "clean divider layout must have 0 blockers: {report_clean}"
        );
        assert_eq!(
            report_clean["summary"]["majors"], 0,
            "clean divider layout (gap >= 4px + outer border edge) must have 0 majors: {report_clean}"
        );
        assert_eq!(report_clean["pass"], true);
    }

    #[test]
    fn paced_gesture_paces_at_20ms_and_returns_reply_on_error() {
        let (tx_bad, mut rx_bad) = oneshot::channel();
        let err = PacedGesture::build("bogus_action", &[[100.0, 100.0]], 200, 500, 100, 1280.0, 800.0, tx_bad);
        let Err((msg, reply_back)) = err else {
            panic!("invalid action must fail");
        };
        assert!(msg.contains("unsupported gesture action"));
        reply_back.send(Err(msg.clone())).unwrap();
        assert_eq!(rx_bad.try_recv().unwrap().unwrap_err(), msg);

        let (tx_oob, mut rx_oob) = oneshot::channel();
        let err_oob = PacedGesture::build("tap", &[[5000.0, 100.0]], 200, 500, 100, 1280.0, 800.0, tx_oob);
        let Err((msg_oob, reply_oob)) = err_oob else {
            panic!("out-of-bounds point must fail");
        };
        reply_oob.send(Err(msg_oob.clone())).unwrap();
        assert_eq!(rx_oob.try_recv().unwrap().unwrap_err(), msg_oob);

        let (tx_ok, _rx_ok) = oneshot::channel();
        let mut g = PacedGesture::build("tap", &[[100.0, 100.0]], 200, 500, 20, 1280.0, 800.0, tx_ok)
            .ok()
            .unwrap();
        let mut dispatched = Vec::new();
        assert!(g.step_due());
        assert!(!g.step_if_due_with(|op| dispatched.push(op.clone())));
        assert_eq!(dispatched.len(), 1);
        assert!(matches!(dispatched[0], GestureOp::Move([x, y]) if (x - 100.0).abs() < 0.1 && (y - 100.0).abs() < 0.1));
        assert!(!g.step_due(), "second immediate call inside 20 ms must be deferred");
        assert!(!g.step_if_due_with(|op| dispatched.push(op.clone())), "must not advance step before 20 ms");
        assert_eq!(dispatched.len(), 1, "off-cadence call must not dispatch a second op");
        std::thread::sleep(Duration::from_millis(22));
        assert!(g.step_due(), "step must become due after 20 ms");
        assert!(!g.step_if_due_with(|op| dispatched.push(op.clone())));
        assert_eq!(dispatched.len(), 2);
        assert!(matches!(dispatched[1], GestureOp::Press(_)));
    }

    #[test]
    fn base64_decode_and_wav_16k_mono_roundtrip() {
        for raw in [b"".as_slice(), b"f", b"fo", b"foo", b"quack-audio-qa"] {
            let enc = base64_encode(raw);
            assert_eq!(base64_decode(&enc).unwrap(), raw);
        }
        assert!(base64_decode("abc").is_err());

        // Synthesize a 48 kHz stereo PCM16 WAV (20 ms = 960 stereo frames) and parse to 16 kHz mono.
        let sr = 48_000u32;
        let frames = 960usize;
        let data_len = (frames * 4) as u32;
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&sr.to_le_bytes());
        wav.extend_from_slice(&(sr * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..frames {
            let s = (i as i16).wrapping_mul(12);
            wav.extend_from_slice(&s.to_le_bytes());
            wav.extend_from_slice(&s.to_le_bytes());
        }
        let pcm16k = parse_pcm16_wav_to_16k_mono(&wav).unwrap();
        assert_eq!(pcm16k.len(), 320);
    }
}
