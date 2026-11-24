// SPDX-License-Identifier: GPL-3.0-or-later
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
}

/// Unified thread-safe registry for all async background tasks.
#[derive(Default)]
pub struct JobRegistry {
    entries: Mutex<HashMap<String, JobEntry>>,
}

impl JobRegistry {
    pub fn new() -> Self {
        Self::default()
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
        self.entries.lock().unwrap().insert(
            job_id,
            JobEntry {
                record,
                cancel_flag: cancel_flag.clone(),
            },
        );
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
        let mut map = self.entries.lock().unwrap();
        if let Some(entry) = map.get_mut(job_id) {
            if entry.record.status.is_terminal() || entry.cancel_flag.load(Ordering::SeqCst) {
                return;
            }
            entry.record.status = status;
            entry.record.stage = stage.into();
            entry.record.progress = progress.clamp(0.0, 1.0);
            entry.record.updated_at_ms = now_ms();
        }
    }

    /// Transition an active job to `Ready` with its `result_ref`.
    pub fn mark_ready(&self, job_id: &str, result_ref: impl Into<String>) {
        let mut map = self.entries.lock().unwrap();
        if let Some(entry) = map.get_mut(job_id) {
            if entry.record.status.is_terminal() || entry.cancel_flag.load(Ordering::SeqCst) {
                return;
            }
            entry.record.status = JobStatus::Ready;
            entry.record.stage = "Ready".to_string();
            entry.record.progress = 1.0;
            entry.record.result_ref = Some(result_ref.into());
            entry.record.error = None;
            entry.record.updated_at_ms = now_ms();
        }
    }

    /// Transition an active job to `Failed` with error detail.
    pub fn mark_failed(&self, job_id: &str, error: impl Into<String>) {
        let mut map = self.entries.lock().unwrap();
        if let Some(entry) = map.get_mut(job_id) {
            if entry.record.status.is_terminal() || entry.cancel_flag.load(Ordering::SeqCst) {
                return;
            }
            entry.record.status = JobStatus::Failed;
            entry.record.stage = "Failed".to_string();
            entry.record.error = Some(error.into());
            entry.record.updated_at_ms = now_ms();
        }
    }

    /// Signal cancellation for a queued or running job. Refuses already-terminal jobs cleanly.
    pub fn cancel(&self, job_id: &str) -> Result<JobRecord, String> {
        let mut map = self.entries.lock().unwrap();
        let Some(entry) = map.get_mut(job_id) else {
            return Err(format!("job '{job_id}' not found"));
        };
        if entry.record.status.is_terminal() {
            return Err(format!(
                "job '{job_id}' is already terminal ({:?}) and cannot be cancelled",
                entry.record.status
            ));
        }
        entry.cancel_flag.store(true, Ordering::SeqCst);
        entry.record.status = JobStatus::Cancelled;
        entry.record.stage = "Cancelled".to_string();
        entry.record.error = Some("cancelled".to_string());
        entry.record.updated_at_ms = now_ms();
        Ok(entry.record.clone())
    }

    pub fn is_cancelled(&self, job_id: &str) -> bool {
        self.entries
            .lock()
            .unwrap()
            .get(job_id)
            .is_some_and(|e| e.cancel_flag.load(Ordering::SeqCst))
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
        let map = self.entries.lock().unwrap();
        let mut active_count = 0usize;
        let mut ready_count = 0usize;
        let mut all: Vec<JobRecord> = Vec::with_capacity(map.len());

        for entry in map.values() {
            let rec = &entry.record;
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
        let resp = self.list(None, None);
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
}
