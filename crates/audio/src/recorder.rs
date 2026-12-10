// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Dev-only debug utterance & wake-sample recorder, off by default and strictly local.
//!
//! Each file is 16 kHz mono PCM16 (post channel-pick/spatial front-end). For dev wake
//! capture (`/run/quack/dev-wake` on tmpfs), audio is buffered in RAM until the session
//! resolves so confirmed family conversations never touch disk when `false_wake_only = true`,
//! bounded by `max_post_wake_ms`, `keep`, `max_total_bytes`, and optional `enabled_until_unix`
//! TTL. Directory mode is `0700`.

use crate::{CAPTURE_RATE, RecorderConfig, lock};
use std::collections::VecDeque;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

type Writer = hound::WavWriter<BufWriter<std::fs::File>>;

struct PendingWake {
    label: String,
    metadata_json: Option<String>,
    samples: Vec<i16>,
    post_remaining: usize,
}

struct State {
    /// The last `pre_roll_ms` of capture while idle.
    ring: VecDeque<i16>,
    ring_cap: usize,
    /// The last `wake_context_ms` while idle, for `<name>-wake.wav` or RAM-buffered wake capture.
    context: VecDeque<i16>,
    context_cap: usize,
    writer: Option<(PathBuf, Writer)>,
    /// RAM-buffered wake clip awaiting session outcome (`commit_wake_capture` / `discard_wake_capture`).
    pending_wake: Option<PendingWake>,
    /// Latch so `dev_wake_capture_expired` is logged once per expired session.
    ttl_expired_logged: bool,
}

struct Shared {
    cfg: RecorderConfig,
    state: Mutex<State>,
}

/// Records utterances and bounded dev wake clips to local WAV files ([`crate::Audio::recorder`]).
#[derive(Clone)]
pub struct Recorder(Arc<Shared>);

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Recorder {
    pub(crate) fn new(cfg: RecorderConfig) -> Self {
        let ring_cap = (CAPTURE_RATE as u64 * cfg.pre_roll_ms as u64 / 1000) as usize;
        let context_cap = (CAPTURE_RATE as u64 * cfg.wake_context_ms as u64 / 1000) as usize;
        Self(Arc::new(Shared {
            cfg,
            state: Mutex::new(State {
                ring: VecDeque::with_capacity(ring_cap),
                ring_cap,
                context: VecDeque::with_capacity(context_cap),
                context_cap,
                writer: None,
                pending_wake: None,
                ttl_expired_logged: false,
            }),
        }))
    }

    /// True if no TTL is set or `now_unix < enabled_until_unix`.
    pub fn is_within_ttl_at(&self, now_unix: u64) -> bool {
        self.0
            .cfg
            .enabled_until_unix
            .is_none_or(|until| now_unix < until)
    }

    pub fn is_within_ttl(&self) -> bool {
        self.is_within_ttl_at(now_unix_secs())
    }

    fn check_ttl_and_clear(&self, st: &mut State, now_unix: u64) -> bool {
        if self.is_within_ttl_at(now_unix) {
            return true;
        }
        st.ring.clear();
        st.context.clear();
        st.pending_wake = None;
        if let Some((path, w)) = st.writer.take() {
            let _ = w.finalize();
            let _ = std::fs::remove_file(&path);
        }
        if !st.ttl_expired_logged {
            st.ttl_expired_logged = true;
            log::info!(
                event = "dev_wake_capture_expired",
                enabled_until_unix = self.0.cfg.enabled_until_unix.unwrap_or(0);
                "dev wake capture TTL expired; RAM ring cleared and recording disabled"
            );
        }
        false
    }

    /// Snapshots `wake_context_ms` into a bounded RAM buffer and records up to `max_post_wake_ms`
    /// of post-wake audio without touching disk until [`Self::commit_wake_capture`] decides
    /// whether to persist or drop it.
    pub fn begin_wake_capture(&self, label: &str, metadata_json: Option<String>) {
        let now_unix = now_unix_secs();
        let mut st = lock(&self.0.state);
        if !self.check_ttl_and_clear(&mut st, now_unix) {
            return;
        }
        let post_cap =
            (CAPTURE_RATE as u64 * self.0.cfg.max_post_wake_ms as u64 / 1000) as usize;
        let mut samples = Vec::with_capacity(st.context.len() + post_cap);
        samples.extend(st.context.iter().copied());
        st.pending_wake = Some(PendingWake {
            label: sanitize(label),
            metadata_json,
            samples,
            post_remaining: post_cap,
        });
    }

    /// Finalizes a RAM-buffered wake clip once the session outcome is known.
    ///
    /// When `false_wake_only` is true and `is_false_wake` is false, the RAM buffer is dropped
    /// without writing any file to disk/tmpfs.
    pub fn commit_wake_capture(&self, is_false_wake: bool, outcome: &str) -> Option<PathBuf> {
        let now_unix = now_unix_secs();
        let pending = {
            let mut st = lock(&self.0.state);
            if !self.check_ttl_and_clear(&mut st, now_unix) {
                return None;
            }
            st.pending_wake.take()
        }?;

        if self.0.cfg.false_wake_only && !is_false_wake {
            log::info!(
                event = "dev_wake_capture_dropped",
                reason = "confirmed_conversation",
                outcome = outcome;
                "dev wake capture dropped in RAM (false_wake_only=true, outcome={outcome})"
            );
            return None;
        }

        if pending.samples.is_empty() {
            return None;
        }

        let dir = &self.0.cfg.dir;
        if let Err(e) = create_private_dir(dir) {
            log::warn!("recorder: {}: {e}", dir.display());
            return None;
        }
        let stem = format!(
            "{}-{}_{}",
            local_timestamp(),
            sanitize(outcome),
            pending.label
        );
        let path = unique_path(dir, &stem);
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: CAPTURE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let written = hound::WavWriter::create(&path, spec).and_then(|mut w| {
            for &s in &pending.samples {
                w.write_sample(s)?;
            }
            w.finalize()
        });
        if let Err(e) = written {
            log::warn!("recorder: {}: {e}", path.display());
            let _ = std::fs::remove_file(&path);
            return None;
        }

        let duration_ms = (pending.samples.len() as u64 * 1000) / CAPTURE_RATE as u64;
        if let Some(meta) = pending.metadata_json {
            let sidecar = path.with_extension("json");
            let json_body = format!(
                "{{\"outcome\":\"{}\",\"is_false_wake\":{},\"duration_ms\":{},\"sample_rate\":{},\"wake\":{}}}\n",
                sanitize(outcome),
                is_false_wake,
                duration_ms,
                CAPTURE_RATE,
                meta
            );
            if let Err(e) = std::fs::write(&sidecar, json_body) {
                log::warn!("recorder: {}: {e}", sidecar.display());
            }
        }
        prune(dir, self.0.cfg.keep, self.0.cfg.max_total_bytes);
        let file_bytes = std::fs::metadata(&path).map_or(0, |m| m.len());
        log::info!(
            event = "dev_wake_capture_saved",
            outcome = outcome,
            is_false_wake = is_false_wake,
            duration_ms = duration_ms,
            bytes = file_bytes;
            "dev wake capture saved ({} ms, {} B, outcome={})",
            duration_ms,
            file_bytes,
            outcome
        );
        Some(path)
    }

    /// Discards any RAM-buffered wake clip without touching disk.
    pub fn discard_wake_capture(&self) {
        lock(&self.0.state).pending_wake = None;
    }

    /// Begins `<dir>/<yyyymmdd-hhmmss>-<label>.wav` with the pre-roll. A recording in
    /// progress is closed first. Failures are logged (the recorder is a debug tool).
    pub fn start(&self, label: &str) {
        if !self.is_within_ttl() {
            let mut st = lock(&self.0.state);
            let _ = self.check_ttl_and_clear(&mut st, now_unix_secs());
            return;
        }
        if self.is_recording() {
            self.stop();
        }
        let dir = &self.0.cfg.dir;
        if let Err(e) = create_private_dir(dir) {
            log::warn!("recorder: {}: {e}", dir.display());
            return;
        }
        let path = unique_path(dir, &format!("{}-{}", local_timestamp(), sanitize(label)));
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: CAPTURE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = match hound::WavWriter::create(&path, spec) {
            Ok(w) => w,
            Err(e) => {
                log::warn!("recorder: {}: {e}", path.display());
                return;
            }
        };
        let mut st = lock(&self.0.state);
        let mut ok = true;
        for &s in st.ring.iter() {
            ok &= w.write_sample(s).is_ok();
        }
        st.ring.clear();
        if !st.context.is_empty() {
            let ctx = path.with_file_name(format!(
                "{}-wake.wav",
                path.file_stem().unwrap_or_default().to_string_lossy()
            ));
            let written = hound::WavWriter::create(&ctx, spec).and_then(|mut c| {
                for &s in st.context.iter() {
                    c.write_sample(s)?;
                }
                c.finalize()
            });
            if let Err(e) = written {
                log::warn!("recorder: {}: {e}", ctx.display());
            }
            st.context.clear();
        }
        if !ok {
            log::warn!("recorder: {}: write failed", path.display());
            return;
        }
        log::debug!("recorder: started {}", path.display());
        st.writer = Some((path, w));
    }

    /// Closes the file and returns its path; deletes the oldest files beyond `keep` / `max_total_bytes`.
    pub fn stop(&self) -> Option<PathBuf> {
        let (path, w) = lock(&self.0.state).writer.take()?;
        if let Err(e) = w.finalize() {
            log::warn!("recorder: {}: {e}", path.display());
        }
        prune(&self.0.cfg.dir, self.0.cfg.keep, self.0.cfg.max_total_bytes);
        log::info!("recorder: wrote {}", path.display());
        Some(path)
    }

    /// The last `wake_context_ms` heard while not recording (the character's own voice while it
    /// answers, a stop word over it) as `<dir>/<yyyymmdd-hhmmss>-<label>.wav`, kept as it is;
    /// its path, or None (nothing kept, no directory, a write error).
    pub fn save_context(&self, label: &str) -> Option<PathBuf> {
        let now_unix = now_unix_secs();
        let mut st = lock(&self.0.state);
        if !self.check_ttl_and_clear(&mut st, now_unix) || st.context.is_empty() {
            return None;
        }
        let dir = &self.0.cfg.dir;
        if let Err(e) = create_private_dir(dir) {
            log::warn!("recorder: {}: {e}", dir.display());
            return None;
        }
        let path = unique_path(dir, &format!("{}-{}", local_timestamp(), sanitize(label)));
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: CAPTURE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let written = hound::WavWriter::create(&path, spec).and_then(|mut w| {
            for &s in st.context.iter() {
                w.write_sample(s)?;
            }
            w.finalize()
        });
        match written {
            Ok(()) => {
                prune(dir, self.0.cfg.keep, self.0.cfg.max_total_bytes);
                Some(path)
            }
            Err(e) => {
                log::warn!("recorder: {}: {e}", path.display());
                None
            }
        }
    }

    pub fn is_recording(&self) -> bool {
        lock(&self.0.state).writer.is_some()
    }

    /// Capture thread: one frame after the channel pick / spatial front-end.
    pub(crate) fn tap(&self, frame: &[i16]) {
        let now_unix = now_unix_secs();
        let mut st = lock(&self.0.state);
        if !self.check_ttl_and_clear(&mut st, now_unix) {
            return;
        }
        if let Some(pending) = st.pending_wake.as_mut()
            && pending.post_remaining > 0
        {
            let take = pending.post_remaining.min(frame.len());
            pending.samples.extend_from_slice(&frame[..take]);
            pending.post_remaining -= take;
        }
        if let Some((path, w)) = st.writer.as_mut() {
            let mut w16 = w.get_i16_writer(frame.len() as u32);
            for &s in frame {
                w16.write_sample(s);
            }
            if let Err(e) = w16.flush() {
                log::warn!("recorder: {}: {e}; recording dropped", path.display());
                st.writer = None;
            }
        } else {
            if st.ring_cap > 0 {
                st.ring.extend(frame.iter().copied());
                let extra = st.ring.len().saturating_sub(st.ring_cap);
                st.ring.drain(..extra);
            }
            if st.context_cap > 0 {
                st.context.extend(frame.iter().copied());
                let extra = st.context.len().saturating_sub(st.context_cap);
                st.context.drain(..extra);
            }
        }
    }
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

fn sanitize(label: &str) -> String {
    let s: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    if s.is_empty() { "utterance".into() } else { s }
}

fn unique_path(dir: &Path, stem: &str) -> PathBuf {
    let mut p = dir.join(format!("{stem}.wav"));
    let mut k = 2;
    while p.exists() {
        p = dir.join(format!("{stem}-{k}.wav"));
        k += 1;
    }
    p
}

/// `yyyymmdd-hhmmss` in local time.
fn local_timestamp() -> String {
    // SAFETY: time(NULL) and localtime_r only write into the struct we pass.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return "00000000-000000".into();
        }
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

/// True for names written by the recorder: `dddddddd-dddddd-*.wav`.
fn is_recording_name(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() > 20
        && name.ends_with(".wav")
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'-'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && b[15] == b'-'
        && !name.ends_with("-wake.wav")
}

fn entry_bundle_bytes(path: &Path) -> u64 {
    let mut total = std::fs::metadata(path).map_or(0, |m| m.len());
    total += std::fs::metadata(path.with_extension("json")).map_or(0, |m| m.len());
    let stem = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let wake = path.with_file_name(format!("{stem}-wake.wav"));
    total += std::fs::metadata(wake).map_or(0, |m| m.len());
    total
}

fn remove_entry_bundle(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => log::debug!("recorder: deleted {}", path.display()),
        Err(e) => log::warn!("recorder: {}: {e}", path.display()),
    }
    let _ = std::fs::remove_file(path.with_extension("json"));
    let stem = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let _ = std::fs::remove_file(path.with_file_name(format!("{stem}-wake.wav")));
}

fn prune(dir: &Path, keep: usize, max_total_bytes: u64) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, String, PathBuf, u64)> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !is_recording_name(&name) {
                return None;
            }
            let modified = e.metadata().and_then(|m| m.modified()).ok()?;
            let path = e.path();
            let sz = entry_bundle_bytes(&path);
            Some((modified, name, path, sz))
        })
        .collect();
    // Oldest first: by name (the timestamp), then by modification time for equal seconds.
    files.sort_by(|a, b| a.1[..15].cmp(&b.1[..15]).then(a.0.cmp(&b.0)));

    let mut total_bytes: u64 = files.iter().map(|f| f.3).sum();
    let mut remaining = files.len();
    for (_, _, path, sz) in files {
        let over_count = remaining > keep;
        let over_bytes = max_total_bytes > 0 && total_bytes > max_total_bytes;
        if !over_count && !over_bytes {
            break;
        }
        remove_entry_bundle(&path);
        remaining = remaining.saturating_sub(1);
        total_bytes = total_bytes.saturating_sub(sz);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(is_recording_name("20261103-101500-utterance.wav"));
        assert!(is_recording_name("20261103-101500-rejected_fp_wake.wav"));
        assert!(!is_recording_name("20261103-101500-utterance-wake.wav"));
        assert!(!is_recording_name("notes.wav"));
        assert!(!is_recording_name("20261103-101500-x.txt"));
        assert_eq!(sanitize("a b/../c"), "a_b____c");
        assert_eq!(sanitize(""), "utterance");
        assert_eq!(local_timestamp().len(), 15);
    }

    #[test]
    fn ttl_check_enforces_expiry_boundary() {
        let rec = Recorder::new(RecorderConfig {
            enabled_until_unix: Some(1_700_000_000),
            ..RecorderConfig::default()
        });
        assert!(rec.is_within_ttl_at(1_699_999_999));
        assert!(!rec.is_within_ttl_at(1_700_000_000));
        assert!(!rec.is_within_ttl_at(1_700_000_001));
    }
}
