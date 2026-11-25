// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Feature-gated local appliance QA, using the same window and voice loop as the device.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use quack_agent::voice::{VoiceEvent, VoiceSession};
use serde_json::Value;
use slint::LogicalPosition;
use slint::platform::{PointerEventButton, WindowEvent};
use tokio::sync::{Mutex, mpsc, oneshot};

pub(crate) struct Request {
    pub name: String,
    pub args: Value,
    pub reply: oneshot::Sender<Result<Value, String>>,
}

/// Dispatch a tap or drag through Slint's normal pointer event handling.
pub fn touch(window: &slint::Window, points: &[[f32; 2]]) -> Result<(), String> {
    let logical = window.size().to_logical(window.scale_factor());
    let (max_w, max_h) = if logical.width > 0.0 && logical.height > 0.0 {
        (logical.width, logical.height)
    } else {
        (1280.0, 800.0)
    };
    if !(1..=64).contains(&points.len())
        || points.iter().flatten().any(|n| !n.is_finite())
        || points
            .iter()
            .any(|[x, y]| *x < 0.0 || *x >= max_w || *y < 0.0 || *y >= max_h)
    {
        return Err(format!(
            "expected 1–64 points within the {}×{} logical screen",
            max_w as u32, max_h as u32
        ));
    }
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

/// A deterministic transport for the real live voice loop.
pub struct ScriptedVoice {
    input: mpsc::UnboundedSender<VoiceEvent>,
    events: Mutex<mpsc::UnboundedReceiver<VoiceEvent>>,
    responses: std::sync::Mutex<Vec<(String, Value)>>,
    closed: AtomicBool,
}

impl Default for ScriptedVoice {
    fn default() -> Self {
        let (input, events) = mpsc::unbounded_channel();
        Self {
            input,
            events: Mutex::new(events),
            responses: std::sync::Mutex::default(),
            closed: AtomicBool::new(false),
        }
    }
}

impl ScriptedVoice {
    pub fn push(&self, event: VoiceEvent) {
        self.input.send(event).expect("script receiver");
    }

    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn responses(&self) -> Vec<(String, Value)> {
        self.responses.lock().unwrap().clone()
    }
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
        Ok(())
    }
    async fn interrupt(&self) -> Result<(), String> {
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
            .flatten())
    }

    async fn close(&self) -> Result<(), String> {
        self.closed.store(true, Ordering::Release);
        Ok(())
    }
}
