// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Unified thread-safe background task progress & cancellation registry (`jobs.list`, `jobs.cancel`).
//!
//! Shared across `sounds.create`, `character.create`, and future async System 2 tasks so voice,
//! touchscreen UI, `quackctl`, and inbound MCP observe identical progress, stages, and cancellation.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

const JOB_EVENT_CHANNEL_CAPACITY: usize = 64;

/// Lifecycle state of a unified background job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Ready,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }

    pub fn is_terminal(self) -> bool {
        !self.is_active()
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "ready" => Some(Self::Ready),
            "failed" => Some(Self::Failed),
            "cancelled" | "canceled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// Snapshot of one background job exposed via `jobs.list`, `jobs.cancel`, and diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    pub job_id: String,
    pub kind: String,
    pub label: String,
    pub status: JobStatus,
    pub stage: String,
    pub progress: f32,
    pub result_ref: Option<String>,
    pub error: Option<String>,
    pub turn_id: u64,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Creator pack work is visible to its maintainer and stays off household surfaces.
pub fn household_job(kind: &str) -> bool {
    kind != "character.create"
}

/// Broadcast lifecycle event emitted whenever a job transitions state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum JobEvent {
    Registered(JobRecord),
    StageUpdated(JobRecord),
    Ready(JobRecord),
    Failed(JobRecord),
    Cancelled(JobRecord),
}

impl JobEvent {
    pub fn record(&self) -> &JobRecord {
        match self {
            Self::Registered(r)
            | Self::StageUpdated(r)
            | Self::Ready(r)
            | Self::Failed(r)
            | Self::Cancelled(r) => r,
        }
    }
}

/// Payload returned by `jobs.list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobListResponse {
    pub jobs: Vec<JobRecord>,
    pub active_count: usize,
    pub ready_count: usize,
}

struct JobEntry {
    record: JobRecord,
    cancel_flag: Arc<AtomicBool>,
    /// True once the worker has crossed the irreversible publication commit boundary;
    /// `cancel()` and `dismiss()` must fail closed while committing so a job can never
    /// report `Cancelled` after mutating disk/archive/stock state.
    committing: bool,
}

/// Unified thread-safe registry for all async background tasks.
pub struct JobRegistry {
    entries: Mutex<HashMap<String, JobEntry>>,
    events: broadcast::Sender<JobEvent>,
}

impl Default for JobRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl JobRegistry {
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(JOB_EVENT_CHANNEL_CAPACITY);
        Self {
            entries: Mutex::new(HashMap::new()),
            events,
        }
    }

    /// Subscribe to broadcast job lifecycle events.
    pub fn subscribe(&self) -> broadcast::Receiver<JobEvent> {
        self.events.subscribe()
    }

    /// Register a new background job and return its shared cancellation flag.
    pub fn register(
        &self,
        job_id: impl Into<String>,
        kind: impl Into<String>,
        label: impl Into<String>,
        stage: impl Into<String>,
        progress: f32,
        turn_id: u64,
    ) -> Arc<AtomicBool> {
        let job_id = job_id.into();
        let now = now_ms();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let record = JobRecord {
            job_id: job_id.clone(),
            kind: kind.into(),
            label: label.into(),
            status: JobStatus::Queued,
            stage: stage.into(),
            progress: progress.clamp(0.0, 1.0),
            result_ref: None,
            error: None,
            turn_id,
            created_at_ms: now,
            updated_at_ms: now,
        };
        {
            let mut map = self.entries.lock().unwrap();
            map.insert(
                job_id,
                JobEntry {
                    record: record.clone(),
                    cancel_flag: cancel_flag.clone(),
                    committing: false,
                },
            );
        }
        let _ = self.events.send(JobEvent::Registered(record));
        cancel_flag
    }

    /// Update a job's status, stage label, and clamped `0.0..=1.0` progress.
    /// Does not overwrite an already-terminal (e.g. `Cancelled`) job.
    pub fn update_stage(
        &self,
        job_id: &str,
        status: JobStatus,
        stage: impl Into<String>,
        progress: f32,
    ) {
        let emitted = {
            let mut map = self.entries.lock().unwrap();
            map.get_mut(job_id).and_then(|entry| {
                if entry.record.status.is_terminal() || entry.cancel_flag.load(Ordering::SeqCst) {
                    return None;
                }
                entry.record.status = status;
                entry.record.stage = stage.into();
                entry.record.progress = progress.clamp(0.0, 1.0);
                entry.record.updated_at_ms = now_ms();
                Some(entry.record.clone())
            })
        };
        if let Some(record) = emitted {
            let _ = self.events.send(JobEvent::StageUpdated(record));
        }
    }

    /// Linearize publication commit against concurrent `cancel()` / `dismiss()` calls.
    /// Returns `true` and fences further cancellation until `mark_ready` or `mark_failed`
    /// atomically transitions the job to a terminal state; returns `false` if the job was
    /// already cancelled, dismissed, or terminal.
    pub fn try_begin_commit(&self, job_id: &str) -> bool {
        let mut map = self.entries.lock().unwrap();
        let Some(entry) = map.get_mut(job_id) else {
            return false;
        };
        if entry.record.status.is_terminal() || entry.cancel_flag.load(Ordering::SeqCst) {
            return false;
        }
        entry.committing = true;
        true
    }

    /// True if the job has crossed `try_begin_commit` and has not yet finalized.
    pub fn is_committing(&self, job_id: &str) -> bool {
        self.entries
            .lock()
            .unwrap()
            .get(job_id)
            .is_some_and(|e| e.committing)
    }

    /// Transition an active job to `Ready` with its `result_ref`.
    /// Also prunes any older `Ready` entry with the exact same `(kind, result_ref)` so
    /// duplicate Ready cards for the same pack never accumulate.
    pub fn mark_ready(&self, job_id: &str, result_ref: impl Into<String>) {
        let result_ref = result_ref.into();
        let emitted = {
            let mut map = self.entries.lock().unwrap();
            let target_kind = map.get(job_id).map(|e| e.record.kind.clone());
            let record = map.get_mut(job_id).and_then(|entry| {
                if entry.record.status.is_terminal() || entry.cancel_flag.load(Ordering::SeqCst) {
                    return None;
                }
                entry.committing = false;
                entry.record.status = JobStatus::Ready;
                entry.record.stage = "Ready".to_string();
                entry.record.progress = 1.0;
                entry.record.result_ref = Some(result_ref.clone());
                entry.record.error = None;
                entry.record.updated_at_ms = now_ms();
                Some(entry.record.clone())
            });
            if let (Some(_), Some(kind)) = (&record, target_kind)
                && !result_ref.trim().is_empty()
            {
                map.retain(|id, entry| {
                    id == job_id
                        || !(entry.record.status == JobStatus::Ready
                            && entry.record.kind == kind
                            && entry.record.result_ref.as_deref() == Some(result_ref.as_str()))
                });
            }
            record
        };
        if let Some(record) = emitted {
            let _ = self.events.send(JobEvent::Ready(record));
        }
    }

    /// Transition an active job to `Failed` with error detail.
    /// Returns `true` if `Failed` won the terminal transition, or `false` if the job was
    /// already terminal (e.g. cancelled) or removed so callers never disagree with the registry.
    pub fn mark_failed(&self, job_id: &str, error: impl Into<String>) -> bool {
        let emitted = {
            let mut map = self.entries.lock().unwrap();
            map.get_mut(job_id).and_then(|entry| {
                if entry.record.status.is_terminal() || entry.cancel_flag.load(Ordering::SeqCst) {
                    return None;
                }
                entry.committing = false;
                entry.record.status = JobStatus::Failed;
                entry.record.stage = "Failed".to_string();
                entry.record.error = Some(error.into());
                entry.record.updated_at_ms = now_ms();
                Some(entry.record.clone())
            })
        };
        if let Some(record) = emitted {
            let _ = self.events.send(JobEvent::Failed(record));
            true
        } else {
            false
        }
    }

    /// Signal cancellation for a queued or running job. Refuses already-terminal jobs cleanly.
    pub fn cancel(&self, job_id: &str) -> Result<JobRecord, String> {
        self.cancel_visible(job_id, true)
    }

    pub fn cancel_visible(&self, job_id: &str, include_creator: bool) -> Result<JobRecord, String> {
        let record = {
            let mut map = self.entries.lock().unwrap();
            let Some(entry) = map.get_mut(job_id).filter(|e| include_creator || household_job(&e.record.kind)) else {
                return Err(format!("job '{job_id}' not found"));
            };
            if entry.record.status.is_terminal() {
                return Err(format!(
                    "job '{job_id}' is already terminal ({:?}) and cannot be cancelled",
                    entry.record.status
                ));
            }
            if entry.committing {
                return Err(format!(
                    "job '{job_id}' is committing installation and cannot be cancelled"
                ));
            }
            entry.cancel_flag.store(true, Ordering::SeqCst);
            entry.record.status = JobStatus::Cancelled;
            entry.record.stage = "Cancelled".to_string();
            entry.record.error = Some("cancelled".to_string());
            entry.record.updated_at_ms = now_ms();
            entry.record.clone()
        };
        let _ = self.events.send(JobEvent::Cancelled(record.clone()));
        Ok(record)
    }

    /// Dismiss (remove) a job from the registry. Works cleanly on terminal jobs
    /// (`Ready`, `Failed`, `Cancelled`), and if called on an active job signals cancellation
    /// before removing it so no task card can ever get stuck.
    pub fn dismiss(&self, job_id: &str) -> Result<JobRecord, String> {
        self.dismiss_visible(job_id, true)
    }

    pub fn dismiss_visible(&self, job_id: &str, include_creator: bool) -> Result<JobRecord, String> {
        let (record, was_active) = {
            let mut map = self.entries.lock().unwrap();
            let Some(existing) = map
                .get(job_id)
                .filter(|e| include_creator || household_job(&e.record.kind))
            else {
                return Err(format!("job '{job_id}' not found"));
            };
            if existing.committing {
                return Err(format!(
                    "job '{job_id}' is committing installation and cannot be dismissed"
                ));
            }
            let mut entry = map.remove(job_id).unwrap();
            let was_active = entry.record.status.is_active();
            if was_active {
                entry.cancel_flag.store(true, Ordering::SeqCst);
                entry.record.status = JobStatus::Cancelled;
                entry.record.stage = "Cancelled".to_string();
                entry.record.error = Some("cancelled".to_string());
                entry.record.updated_at_ms = now_ms();
            }
            (entry.record, was_active)
        };
        if was_active {
            let _ = self.events.send(JobEvent::Cancelled(record.clone()));
        }
        Ok(record)
    }

    /// Remove all terminal (`Ready`, `Failed`, `Cancelled`) jobs from the registry and return how many were cleared.
    pub fn clear_finished(&self) -> usize {
        self.clear_finished_visible(true)
    }

    pub fn clear_finished_visible(&self, include_creator: bool) -> usize {
        let mut map = self.entries.lock().unwrap();
        let before = map.len();
        map.retain(|_, entry| {
            !(entry.record.status.is_terminal()
                && (include_creator || household_job(&entry.record.kind)))
        });
        before - map.len()
    }

    pub fn is_cancelled(&self, job_id: &str) -> bool {
        // Treat a dismissed/missing job entry as cancelled so background workers halt cleanly
        // instead of continuing paid generation or installing artifacts after user dismissal.
        self.entries
            .lock()
            .unwrap()
            .get(job_id)
            .map_or(true, |e| e.cancel_flag.load(Ordering::SeqCst))
    }

    pub fn get(&self, job_id: &str) -> Option<JobRecord> {
        self.entries
            .lock()
            .unwrap()
            .get(job_id)
            .map(|e| e.record.clone())
    }

    /// List jobs ordered newest-active first, then newest-terminal, with optional filters.
    pub fn list(
        &self,
        status_filter: Option<JobStatus>,
        kind_filter: Option<&str>,
    ) -> JobListResponse {
        self.list_visible(status_filter, kind_filter, true)
    }

    pub fn list_visible(
        &self,
        status_filter: Option<JobStatus>,
        kind_filter: Option<&str>,
        include_creator: bool,
    ) -> JobListResponse {
        let map = self.entries.lock().unwrap();
        let mut active_count = 0usize;
        let mut ready_count = 0usize;
        let mut all: Vec<JobRecord> = Vec::with_capacity(map.len());

        for entry in map.values() {
            let rec = &entry.record;
            if !include_creator && !household_job(&rec.kind) {
                continue;
            }
            if rec.status.is_active() {
                active_count += 1;
            } else if rec.status == JobStatus::Ready {
                ready_count += 1;
            }
            if let Some(sf) = status_filter
                && rec.status != sf
            {
                continue;
            }
            if let Some(kf) = kind_filter
                && !kf.trim().is_empty()
                && rec.kind != kf.trim()
            {
                continue;
            }
            all.push(rec.clone());
        }

        // Newest active first (`is_active` desc), then newest `updated_at_ms` desc, then `created_at_ms` desc.
        all.sort_by(|a, b| {
            b.status
                .is_active()
                .cmp(&a.status.is_active())
                .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
                .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
                .then_with(|| a.job_id.cmp(&b.job_id))
        });

        JobListResponse {
            jobs: all,
            active_count,
            ready_count,
        }
    }

    /// Compact summary lines for injecting into the live device prompt.
    pub fn prompt_summaries(&self, limit: usize) -> Vec<String> {
        let resp = self.list_visible(None, None, false);
        resp.jobs
            .into_iter()
            .take(limit)
            .map(|j| {
                format!(
                    "{} [{}] {} ({:.0}%)",
                    j.label,
                    j.kind,
                    j.stage,
                    j.progress * 100.0
                )
            })
            .collect()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_tracks_stages_cancels_active_and_rejects_terminal_cancel() {
        let reg = JobRegistry::new();
        let flag1 = reg.register(
            "job-1",
            "sounds.create",
            "Creating \"Duck in a cave\"",
            "Queued…",
            0.05,
            1,
        );
        reg.update_stage("job-1", JobStatus::Running, "Generating visual & sound…", 1.5);
        let j1 = reg.get("job-1").unwrap();
        assert_eq!(j1.progress, 1.0, "progress must clamp to 1.0");
        assert!(!flag1.load(Ordering::SeqCst));

        let cancelled = reg.cancel("job-1").unwrap();
        assert_eq!(cancelled.status, JobStatus::Cancelled);
        assert_eq!(cancelled.stage, "Cancelled");
        assert!(flag1.load(Ordering::SeqCst));

        // Cancelling an already-terminal job fails cleanly.
        assert!(reg.cancel("job-1").is_err());

        // Active job sorts ahead of terminal job.
        reg.register(
            "job-2",
            "character.create",
            "Creating \"Grandma\"",
            "Pose 4/8",
            0.5,
            2,
        );
        reg.update_stage("job-2", JobStatus::Running, "Pose 4/8", 0.5);
        let list = reg.list(None, None);
        assert_eq!(list.active_count, 1);
        assert_eq!(list.jobs[0].job_id, "job-2");
        assert_eq!(list.jobs[1].job_id, "job-1");
    }

    #[test]
    fn subscriber_receives_lifecycle_events_and_no_spurious_post_terminal_events() {
        let reg = JobRegistry::new();
        let mut rx = reg.subscribe();

        reg.register(
            "job-a",
            "sounds.create",
            "Creating rain",
            "Queued",
            0.0,
            10,
        );
        reg.update_stage("job-a", JobStatus::Running, "Synthesizing", 0.5);
        reg.mark_ready("job-a", "sounds/rain-1");

        // Post-terminal mutations must be no-ops with zero emitted events.
        reg.update_stage("job-a", JobStatus::Running, "Late update", 0.8);
        reg.mark_failed("job-a", "late error");
        reg.mark_ready("job-a", "late-ref");

        reg.register(
            "job-b",
            "character.create",
            "Creating owl",
            "Queued",
            0.0,
            11,
        );
        reg.cancel("job-b").unwrap();

        // Post-cancel mutations must also emit zero events.
        reg.update_stage("job-b", JobStatus::Running, "After cancel", 0.3);
        reg.mark_ready("job-b", "should-not-emit");
        reg.mark_failed("job-b", "should-not-emit");

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }

        assert_eq!(events.len(), 5);
        assert!(matches!(
            &events[0],
            JobEvent::Registered(r) if r.job_id == "job-a" && r.status == JobStatus::Queued
        ));
        assert!(matches!(
            &events[1],
            JobEvent::StageUpdated(r) if r.job_id == "job-a" && r.status == JobStatus::Running && r.stage == "Synthesizing"
        ));
        assert!(matches!(
            &events[2],
            JobEvent::Ready(r) if r.job_id == "job-a" && r.status == JobStatus::Ready && r.result_ref.as_deref() == Some("sounds/rain-1")
        ));
        assert!(matches!(
            &events[3],
            JobEvent::Registered(r) if r.job_id == "job-b" && r.status == JobStatus::Queued
        ));
        assert!(matches!(
            &events[4],
            JobEvent::Cancelled(r) if r.job_id == "job-b" && r.status == JobStatus::Cancelled
        ));
        assert_eq!(events[2].record().turn_id, 10);
        assert_eq!(events[4].record().turn_id, 11);
    }

    #[test]
    fn dismiss_clear_finished_and_ready_dedupe_work_cleanly() {
        let reg = JobRegistry::new();
        reg.register("j-ready-1", "sounds.create", "Creating Rooster", "Queued", 0.1, 1);
        reg.mark_ready("j-ready-1", "rooster");
        // A second Ready job for the exact same (kind, result_ref) replaces the duplicate card.
        reg.register("j-ready-2", "sounds.create", "Creating Rooster", "Queued", 0.1, 2);
        reg.mark_ready("j-ready-2", "rooster");
        assert!(reg.get("j-ready-1").is_none());
        assert!(reg.get("j-ready-2").is_some());

        reg.register("j-fail", "sounds.create", "Creating Dragon", "Queued", 0.1, 3);
        reg.mark_failed("j-fail", "timeout");
        reg.register("j-cancel", "sounds.create", "Creating Whale", "Queued", 0.1, 4);
        reg.cancel("j-cancel").unwrap();
        reg.register("j-active", "sounds.create", "Creating Owl", "Running", 0.5, 5);
        reg.update_stage("j-active", JobStatus::Running, "Generating…", 0.5);

        // Dismissing a Ready job removes it cleanly.
        let d = reg.dismiss("j-ready-2").unwrap();
        assert_eq!(d.status, JobStatus::Ready);
        assert!(reg.get("j-ready-2").is_none());

        // clear_finished removes Failed + Cancelled while keeping active Running job.
        let cleared = reg.clear_finished();
        assert_eq!(cleared, 2);
        assert!(reg.get("j-fail").is_none());
        assert!(reg.get("j-cancel").is_none());
        assert!(reg.get("j-active").is_some());
    }
}
