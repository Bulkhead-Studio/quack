// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Non-blocking telemetry persistence offload and shutdown flush lifecycle for
//! [`QuackApplianceController`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::QuackApplianceController;

/// Condvar-backed completion signal for a spawned live-voice worker so shutdown waits work
/// uniformly both outside and inside an active Tokio runtime without `block_on` panics.
#[derive(Default)]
pub(super) struct VoiceTaskCompletion {
    done: Mutex<bool>,
    cvar: Condvar,
}

impl VoiceTaskCompletion {
    pub(super) fn is_done(&self) -> bool {
        *self.done.lock().unwrap()
    }

    fn mark_done(&self) {
        let mut done = self.done.lock().unwrap();
        *done = true;
        self.cvar.notify_all();
    }

    fn wait_until(&self, deadline: Instant) -> bool {
        let mut done = self.done.lock().unwrap();
        while !*done {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            let (guard, timeout) = self.cvar.wait_timeout(done, rem).unwrap();
            done = guard;
            if timeout.timed_out() {
                return *done;
            }
        }
        true
    }
}

/// Drop guard held by the live-voice worker task until its terminal `TurnTrace` has been pushed.
pub(super) struct VoiceTaskDoneGuard(Arc<VoiceTaskCompletion>);

impl Drop for VoiceTaskDoneGuard {
    fn drop(&mut self) {
        self.0.mark_done();
    }
}

pub(super) struct ActiveVoiceTask {
    cancel: Arc<AtomicBool>,
    cancel_wake: Arc<tokio::sync::Notify>,
    completion: Arc<VoiceTaskCompletion>,
}

impl QuackApplianceController {
    pub(super) fn register_active_voice_task(
        &self,
        cancel: Arc<AtomicBool>,
        cancel_wake: Arc<tokio::sync::Notify>,
    ) -> VoiceTaskDoneGuard {
        let completion = Arc::new(VoiceTaskCompletion::default());
        let mut tasks = self.active_voice_tasks.lock().unwrap();
        tasks.retain(|t| !t.completion.is_done());
        tasks.push(ActiveVoiceTask {
            cancel,
            cancel_wake,
            completion: Arc::clone(&completion),
        });
        VoiceTaskDoneGuard(completion)
    }

    /// Tags the newest applied Sound Pack turn with local VAD barge-in while entering the shared
    /// Tokio runtime so `TraceStore` offloads disk persistence via `spawn_blocking` instead of
    /// synchronously `fsync`ing on the `Core` event-loop thread.
    pub(crate) fn record_sound_pack_local_vad_barge_in_async(&self) -> bool {
        let _rt = self.tokio_rt.enter();
        self.runtime.ctx.traces.record_sound_pack_local_vad_barge_in()
    }

    /// Records a zero-PII wake telemetry event while entering the shared Tokio runtime so
    /// `WakeTelemetryStore` offloads disk persistence via `spawn_blocking` instead of
    /// synchronously `fsync`ing on the `Core` event-loop thread.
    pub(crate) fn push_wake_telemetry_async(
        &self,
        event: quack_agent::trace::WakeTelemetryEvent,
    ) {
        let _rt = self.tokio_rt.enter();
        self.runtime.ctx.wake_telemetry.push(event);
    }

    /// Waits (bounded) for cancelled live-voice tasks to push their terminal trace, then
    /// synchronously flushes trace and wake telemetry stores to disk.
    pub(crate) fn flush_telemetry_sync(&self) {
        self.drain_voice_tasks_and_flush(false);
    }

    fn drain_voice_tasks_and_flush(&self, cancel_remaining: bool) {
        let to_wait: Vec<Arc<VoiceTaskCompletion>> = {
            let mut tasks = self.active_voice_tasks.lock().unwrap();
            tasks.retain(|t| !t.completion.is_done());
            let mut waiting = Vec::new();
            for task in tasks.iter() {
                if cancel_remaining {
                    task.cancel.store(true, Ordering::Release);
                    task.cancel_wake.notify_one();
                }
                if task.cancel.load(Ordering::Acquire) {
                    waiting.push(Arc::clone(&task.completion));
                }
            }
            waiting
        };
        if !to_wait.is_empty() {
            let deadline = Instant::now() + Duration::from_secs(2);
            for completion in &to_wait {
                let _ = completion.wait_until(deadline);
            }
            self.active_voice_tasks
                .lock()
                .unwrap()
                .retain(|t| !t.completion.is_done());
        }
        self.runtime.ctx.traces.flush_sync();
        self.runtime.ctx.wake_telemetry.flush_sync();
    }
}

impl Drop for QuackApplianceController {
    fn drop(&mut self) {
        self.detach_home_state_ws();
        self.stop_mcp_http();
        if let Some(lounge) = self.youtube_lounge.lock().unwrap().take() {
            lounge.shutdown();
        }
        if let Some(player) = self.youtube_player.lock().unwrap().take() {
            player.shutdown();
        }
        if let Some(handle) = self.family_link_sync_task.lock().unwrap().take() {
            handle.abort();
        }
        self.spotify.lock().unwrap().take();
        self.drain_voice_tasks_and_flush(true);
    }
}
