// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Power-loss durable file persistence and encrypted `.quack-backup` engine (`DECISIONS.md`).
//!
//! Provides:
//! - [`write_file_atomic_durable`] and [`write_file_atomic_durable_with_bak`] (`write_all` ->
//!   `file.sync_all` -> `mode` -> `rename` -> parent directory `sync_all`).
//! - Household Recovery Key (`backup-recovery.key`, `0600`) and hashed pull token
//!   (`backup-pull-token.json`, `0600`) management using OS CSPRNG and constant-time comparison.
//! - Deterministic, gzip-compressed, `HKDF-SHA256` + `AES-256-GCM` (`QBK1`) backup export
//!   with hot SQLite `VACUUM INTO` snapshots and read-only `ETag` fingerprinting.
//! - Fail-closed restore with archive size caps, bounded decompression, canonical path
//!   containment, symlink/hardlink rejection, and manifest SHA-256 verification.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::hkdf::{HKDF_SHA256, Salt};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const BACKUP_MAGIC: &[u8; 4] = b"QBK1";
pub const MAX_BACKUP_ARCHIVE_BYTES: usize = 128 * 1024 * 1024;

const BACKUP_FORMAT_VERSION: u32 = 1;
const RECOVERY_KEY_FILE: &str = "backup-recovery.key";
const PULL_TOKEN_FILE: &str = "backup-pull-token.json";
const BACKUP_META_FILE: &str = "backup-meta.json";
const HKDF_INFO: &[u8] = b"quack-backup-v1";
const HEADER_LEN: usize = 4 + 16 + 12;
const TAG_LEN: usize = 16;
const MAX_UNCOMPRESSED_BACKUP_BYTES: u64 = 256 * 1024 * 1024;
const MAX_BACKUP_ENTRIES: usize = 2000;
const MAX_BACKUP_CONTROL_FILE_BYTES: usize = 64 * 1024;

const TRACKED_ROOT_FILES: &[&str] = &[
    "settings.json",
    "settings.toml",
    "timers.json",
    "agent-timers.json",
    "alarms.json",
    "ha-setup.json",
    "ha-auth.json",
    "music-accounts.json",
    "ai-auth.json",
    "ai-config.json",
    "family-events.json",
    "linked-units.json",
    "youtube-policy.json",
    PULL_TOKEN_FILE,
];

const TRACKED_DIRS_ALWAYS: &[&str] = &[
    "prompts",
    "wake",
    "wake_models",
    "companion-photos",
];

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);
static RECOVERY_KEY_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Default)]
pub struct BackupOptions {
    pub include_packs: bool,
    pub config_path: Option<PathBuf>,
}

/// Target semantics when restoring an encrypted `.quack-backup` archive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreMode {
    /// Full disaster recovery onto the same physical unit (restores all archived files).
    #[default]
    SameDevice,
    /// Household onboarding onto a second unit in another room: preserves the target unit's
    /// `SyncScope::DeviceLocal` settings and files (`clock_face`, `accent`, `volume`,
    /// `brightness`, `orientation`, `presence_*`, `airplay/uxplay.pem`, room config, local
    /// timers/alarms, and unit link identity) while restoring household-shared state.
    NewRoomUnit,
}

/// Options controlling how [`restore_encrypted_backup_with_options`] applies an archive.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreOptions {
    pub mode: RestoreMode,
    /// Preserve `SyncScope::DeviceLocal` settings and files on the target unit (default `false`
    /// for backward compatibility; always active when `mode == RestoreMode::NewRoomUnit`).
    pub preserve_device_local: bool,
}

impl RestoreOptions {
    pub fn should_preserve_device_local(&self) -> bool {
        self.preserve_device_local || self.mode == RestoreMode::NewRoomUnit
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupStatus {
    pub recovery_key_initialized: bool,
    #[serde(default)]
    pub recovery_key_revealed: bool,
    #[serde(default)]
    pub recovery_key_locked: bool,
    pub pull_token_configured: bool,
    pub content_etag: String,
    pub last_backup_at_unix: Option<u64>,
    pub tracked_files: usize,
    pub estimated_bytes: u64,
}

/// Result of a one-time HTTP recovery-key reveal attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryKeyReveal {
    /// First-ever reveal succeeded; caller should present the key once so the owner can save it.
    Revealed(String),
    /// Key was already revealed once earlier (or locked after unpair-all); caller must prove
    /// possession of the current key to rotate, or inspect/rotate locally via `quackctl`.
    AlreadyRevealed { locked: bool },
}

/// Failure modes for [`rotate_recovery_key_verified`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RotateRecoveryKeyError {
    /// No recovery key exists on disk yet (nothing to verify against).
    NotInitialized,
    /// Provided current recovery key was empty, malformed, or did not match on-disk key.
    InvalidCurrentKey,
    /// Unexpected filesystem or cryptographic error.
    Internal(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportedBackup {
    pub etag: String,
    pub created_at_unix: u64,
    pub include_packs: bool,
    pub file_count: usize,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreSummary {
    pub format_version: u32,
    pub created_at_unix: u64,
    pub restored_files: usize,
    #[serde(default)]
    pub preserved_device_local_files: usize,
    pub include_packs: bool,
    pub restart_recommended: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PullTokenRecord {
    token_sha256: String,
    created_at_unix: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct BackupMetaRecord {
    #[serde(default)]
    last_backup_at_unix: Option<u64>,
    #[serde(default)]
    last_etag: String,
    #[serde(default)]
    recovery_key_revealed_at_unix: Option<u64>,
    #[serde(default)]
    recovery_key_locked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManifestFileEntry {
    path: String,
    size: u64,
    sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupManifest {
    format_version: u32,
    created_at_unix: u64,
    include_packs: bool,
    content_etag: String,
    files: Vec<ManifestFileEntry>,
}

struct TempPathGuard(Option<PathBuf>);

impl TempPathGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(&path);
        }
    }
}

struct TempDirGuard(Option<PathBuf>);

impl TempDirGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

struct BoundedReader<R> {
    inner: R,
    read_bytes: u64,
    limit: u64,
}

impl<R> BoundedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            read_bytes: 0,
            limit,
        }
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read_bytes = self.read_bytes.saturating_add(n as u64);
        if self.read_bytes > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "decompressed backup exceeds size limit",
            ));
        }
        Ok(n)
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

use crate::security::sha256_hex;

fn append_suffix(path: &Path, suffix: &str) -> io::Result<PathBuf> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "path has no file name")
    })?;
    let mut os = OsString::from(name);
    os.push(suffix);
    Ok(path.with_file_name(os))
}

/// Companion `.bak` path (`<path>.bak`) used by [`write_file_atomic_durable_with_bak`].
pub fn backup_sidecar_path(path: &Path) -> io::Result<PathBuf> {
    append_suffix(path, ".bak")
}

fn sync_parent_dir(path: &Path) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dir_file = match File::open(dir) {
        Ok(f) => f,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::InvalidInput
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::Unsupported
            ) =>
        {
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    match dir_file.sync_all() {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::InvalidInput
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::Unsupported
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Atomically write `bytes` to `path` with `write_all` -> `sync_all` -> `mode` -> `rename` ->
/// parent-directory `sync_all`.
pub fn write_file_atomic_durable(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    write_file_atomic_durable_with_commit_gate(path, bytes, mode, |commit| commit())
}

/// Atomically write `bytes` to `path`, invoking `commit_gate` around the final `fs::rename`
/// after the temp file is written, synced, and chmodded. If `commit_gate` returns an error or
/// declines to run the commit closure, the temp file is deleted and `path` is untouched.
pub(crate) fn write_file_atomic_durable_with_commit_gate<F>(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    commit_gate: F,
) -> io::Result<()>
where
    F: FnOnce(&mut dyn FnMut() -> io::Result<()>) -> io::Result<()>,
{
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = append_suffix(path, &format!(".tmp.{}.{seq}", std::process::id()))?;
    let mut guard = TempPathGuard::new(tmp.clone());

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }

    {
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;

    let mut committed = false;
    let mut do_commit = || -> io::Result<()> {
        fs::rename(&tmp, path)?;
        committed = true;
        Ok(())
    };
    commit_gate(&mut do_commit)?;
    if !committed {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "atomic write commit gate declined commit",
        ));
    }
    guard.disarm();
    sync_parent_dir(path)?;
    Ok(())
}

/// Open and read a strictly private (`0600`), non-symlink (`O_NOFOLLOW`), single-link (`nlink == 1`)
/// regular file bounded to `max_bytes`, verifying `fstat` on the open descriptor matches `lstat`.
/// Returns `Ok(None)` if the file does not exist; `PermissionDenied` on symlink/hardlink/mode/race
/// violations; `InvalidData` if the file exceeds `max_bytes`.
pub(crate) fn read_private_regular_file(path: &Path, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    let lstat = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    validate_private_file_meta(&lstat)?;
    if lstat.len() > max_bytes as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "private file exceeds maximum size",
        ));
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0o100000;
        opts.custom_flags(O_NOFOLLOW);
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0o400000;
        opts.custom_flags(O_NOFOLLOW);
    }
    #[cfg(target_vendor = "apple")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0x0100;
        opts.custom_flags(O_NOFOLLOW);
    }

    let file = opts.open(path).map_err(|err| {
        if matches!(err.raw_os_error(), Some(40 | 62)) {
            io::Error::new(io::ErrorKind::PermissionDenied, "refusing to follow symlink")
        } else {
            err
        }
    })?;
    let fstat = file.metadata()?;
    validate_private_file_meta(&fstat)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if fstat.dev() != lstat.dev() || fstat.ino() != lstat.ino() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private file changed during open",
            ));
        }
    }
    if fstat.len() > max_bytes as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "private file exceeds maximum size",
        ));
    }
    let mut bytes = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "private file exceeds maximum size",
        ));
    }
    Ok(Some(bytes))
}

fn validate_private_file_meta(meta: &fs::Metadata) -> io::Result<()> {
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private file must be a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o777 != 0o600 || meta.nlink() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private file must be mode 0600 with nlink == 1",
            ));
        }
    }
    Ok(())
}

/// Atomically copy any existing regular non-empty `path` to `<path>.bak` (`0600`) before
/// atomically writing `bytes` to `path`.
pub fn write_file_atomic_durable_with_bak(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_file()
        && meta.len() > 0
    {
        let existing = fs::read(path)?;
        if !existing.is_empty() {
            let bak = backup_sidecar_path(path)?;
            write_file_atomic_durable(&bak, &existing, 0o600)?;
        }
    }
    write_file_atomic_durable(path, bytes, mode)
}

fn decode_recovery_key(raw: &str) -> Result<[u8; 32], String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("recovery key is empty".into());
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(trimmed.as_bytes())
        .map_err(|_| "recovery key is not valid base64url".to_string())?;
    let arr: [u8; 32] = decoded
        .try_into()
        .map_err(|_| "recovery key must decode to 32 bytes".to_string())?;
    Ok(arr)
}

fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let rng = SystemRandom::new();
    let mut buf = [0u8; N];
    rng.fill(&mut buf)
        .map_err(|_| "system CSPRNG failure".to_string())?;
    Ok(buf)
}

fn read_backup_meta(state_dir: &Path) -> Result<BackupMetaRecord, String> {
    let meta_path = state_dir.join(BACKUP_META_FILE);
    match read_private_regular_file(&meta_path, MAX_BACKUP_CONTROL_FILE_BYTES) {
        Ok(None) => Ok(BackupMetaRecord::default()),
        Ok(Some(bytes)) => serde_json::from_slice::<BackupMetaRecord>(&bytes)
            .map_err(|e| format!("parse {BACKUP_META_FILE}: {e}")),
        Err(e) => Err(format!("read {BACKUP_META_FILE}: {e}")),
    }
}

fn write_backup_meta(state_dir: &Path, meta: &BackupMetaRecord) -> Result<(), String> {
    fs::create_dir_all(state_dir).map_err(|e| format!("create state_dir: {e}"))?;
    let meta_bytes = serde_json::to_vec_pretty(meta)
        .map_err(|e| format!("serialize {BACKUP_META_FILE}: {e}"))?;
    write_file_atomic_durable(&state_dir.join(BACKUP_META_FILE), &meta_bytes, 0o600)
        .map_err(|e| format!("write {BACKUP_META_FILE}: {e}"))?;
    Ok(())
}

fn read_existing_recovery_key(state_dir: &Path) -> Result<Option<String>, String> {
    let key_path = state_dir.join(RECOVERY_KEY_FILE);
    match read_private_regular_file(&key_path, MAX_BACKUP_CONTROL_FILE_BYTES) {
        Ok(None) => Ok(None),
        Ok(Some(bytes)) => {
            let raw = String::from_utf8(bytes)
                .map_err(|_| format!("{RECOVERY_KEY_FILE} is not valid UTF-8"))?;
            let _ = decode_recovery_key(&raw)?;
            Ok(Some(raw.trim().to_string()))
        }
        Err(e) => Err(format!("read {RECOVERY_KEY_FILE}: {e}")),
    }
}

fn write_fresh_recovery_key(state_dir: &Path) -> Result<String, String> {
    fs::create_dir_all(state_dir).map_err(|e| format!("create state_dir: {e}"))?;
    let raw_bytes = random_bytes::<32>()?;
    let encoded = URL_SAFE_NO_PAD.encode(raw_bytes);
    write_file_atomic_durable(
        &state_dir.join(RECOVERY_KEY_FILE),
        encoded.as_bytes(),
        0o600,
    )
    .map_err(|e| format!("write {RECOVERY_KEY_FILE}: {e}"))?;
    Ok(encoded)
}

/// Read an existing valid recovery key from `<state_dir>/backup-recovery.key` or create and
/// durably persist a new 256-bit key (`0600`).
pub fn ensure_recovery_key(state_dir: &Path) -> Result<String, String> {
    if let Some(existing) = read_existing_recovery_key(state_dir)? {
        return Ok(existing);
    }
    write_fresh_recovery_key(state_dir)
}

/// Reveal `<state_dir>/backup-recovery.key` over HTTP **at most once**.
///
/// The first successful call ensures the key exists, durably persists `recovery_key_revealed_at_unix`
/// in `backup-meta.json` (`0600`) **before** returning the key, and returns
/// [`RecoveryKeyReveal::Revealed`]. Subsequent calls — and any call after
/// [`lock_recovery_key_and_revoke_pull_token`] — return [`RecoveryKeyReveal::AlreadyRevealed`].
pub fn reveal_recovery_key_once(state_dir: &Path) -> Result<RecoveryKeyReveal, String> {
    let _guard = RECOVERY_KEY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut meta = read_backup_meta(state_dir)?;
    if meta.recovery_key_locked || meta.recovery_key_revealed_at_unix.is_some() {
        return Ok(RecoveryKeyReveal::AlreadyRevealed {
            locked: meta.recovery_key_locked,
        });
    }
    let key = ensure_recovery_key(state_dir)?;
    meta.recovery_key_revealed_at_unix = Some(now_unix_secs());
    write_backup_meta(state_dir, &meta)?;
    Ok(RecoveryKeyReveal::Revealed(key))
}

/// Rotate `<state_dir>/backup-recovery.key` only after verifying `current_key` against the
/// on-disk key in constant time. Returns the freshly generated 256-bit key once and keeps
/// HTTP one-time reveal sealed.
pub fn rotate_recovery_key_verified(
    state_dir: &Path,
    current_key: &str,
) -> Result<String, RotateRecoveryKeyError> {
    let _guard = RECOVERY_KEY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(candidate_bytes) = decode_recovery_key(current_key) else {
        return Err(RotateRecoveryKeyError::InvalidCurrentKey);
    };
    let existing = read_existing_recovery_key(state_dir)
        .map_err(RotateRecoveryKeyError::Internal)?
        .ok_or(RotateRecoveryKeyError::NotInitialized)?;
    let existing_bytes =
        decode_recovery_key(&existing).map_err(RotateRecoveryKeyError::Internal)?;
    if !crate::security::constant_time_eq(&candidate_bytes, &existing_bytes) {
        return Err(RotateRecoveryKeyError::InvalidCurrentKey);
    }

    let mut meta = read_backup_meta(state_dir).map_err(RotateRecoveryKeyError::Internal)?;
    let new_key = write_fresh_recovery_key(state_dir).map_err(RotateRecoveryKeyError::Internal)?;
    meta.recovery_key_revealed_at_unix = Some(now_unix_secs());
    meta.recovery_key_locked = false;
    write_backup_meta(state_dir, &meta).map_err(RotateRecoveryKeyError::Internal)?;
    Ok(new_key)
}

/// Unconditionally generate and persist a fresh 256-bit recovery key (local CLI only).
pub fn force_rotate_recovery_key(state_dir: &Path) -> Result<String, String> {
    let _guard = RECOVERY_KEY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut meta = read_backup_meta(state_dir)?;
    let new_key = write_fresh_recovery_key(state_dir)?;
    meta.recovery_key_revealed_at_unix = Some(now_unix_secs());
    meta.recovery_key_locked = false;
    write_backup_meta(state_dir, &meta)?;
    Ok(new_key)
}

/// Revoke `<state_dir>/backup-pull-token.json` if configured. Returns `true` if a token file existed.
pub fn revoke_pull_token(state_dir: &Path) -> Result<bool, String> {
    let path = state_dir.join(PULL_TOKEN_FILE);
    match fs::remove_file(&path) {
        Ok(()) => {
            let _ = sync_parent_dir(&path);
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("remove {PULL_TOKEN_FILE}: {e}")),
    }
}

/// Returns `true` if a valid hashed pull token is currently stored in `<state_dir>/backup-pull-token.json`.
pub fn pull_token_configured(state_dir: &Path) -> bool {
    let token_path = state_dir.join(PULL_TOKEN_FILE);
    read_private_regular_file(&token_path, MAX_BACKUP_CONTROL_FILE_BYTES)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_slice::<PullTokenRecord>(&raw).ok())
        .is_some_and(|rec| decode_hex_32(&rec.token_sha256).is_some())
}

/// Called when all companion devices are unpaired ("Unpair All"): revokes any active backup pull
/// token, ensures a recovery key exists on disk, and seals HTTP one-time reveal so a freshly paired
/// post-unpair device cannot reveal or blindly rotate the key to decrypt pre-existing credentials.
pub fn lock_recovery_key_and_revoke_pull_token(state_dir: &Path) -> Result<(), String> {
    let _guard = RECOVERY_KEY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _ = revoke_pull_token(state_dir)?;
    let _ = ensure_recovery_key(state_dir)?;
    let mut meta = read_backup_meta(state_dir)?;
    meta.recovery_key_locked = true;
    write_backup_meta(state_dir, &meta)?;
    Ok(())
}

/// Rotate the scoped backup pull bearer token, persisting only its SHA-256 digest in
/// `<state_dir>/backup-pull-token.json` (`0600`) and returning the raw token once.
pub fn rotate_pull_token(state_dir: &Path) -> Result<String, String> {
    fs::create_dir_all(state_dir).map_err(|e| format!("create state_dir: {e}"))?;
    let raw_bytes = random_bytes::<32>()?;
    let token = URL_SAFE_NO_PAD.encode(raw_bytes);
    let record = PullTokenRecord {
        token_sha256: sha256_hex(token.as_bytes()),
        created_at_unix: now_unix_secs(),
    };
    let payload = serde_json::to_vec_pretty(&record)
        .map_err(|e| format!("serialize backup-pull-token.json: {e}"))?;
    let path = state_dir.join(PULL_TOKEN_FILE);
    write_file_atomic_durable(&path, &payload, 0o600)
        .map_err(|e| format!("write backup-pull-token.json: {e}"))?;
    Ok(token)
}

fn decode_hex_32(hex_str: &str) -> Option<[u8; 32]> {
    let trimmed = hex_str.trim();
    if trimmed.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in trimmed.as_bytes().chunks_exact(2).enumerate() {
        let s = std::str::from_utf8(chunk).ok()?;
        out[i] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(out)
}

/// Verify a candidate bearer token against `<state_dir>/backup-pull-token.json` in constant time.
pub fn verify_pull_token(state_dir: &Path, candidate: &str) -> bool {
    if candidate.is_empty() {
        return false;
    }
    let path = state_dir.join(PULL_TOKEN_FILE);
    let Ok(Some(raw)) = read_private_regular_file(&path, MAX_BACKUP_CONTROL_FILE_BYTES) else {
        return false;
    };
    let Ok(record) = serde_json::from_slice::<PullTokenRecord>(&raw) else {
        return false;
    };
    let Some(expected) = decode_hex_32(&record.token_sha256) else {
        return false;
    };
    let actual: [u8; 32] = Sha256::digest(candidate.as_bytes()).into();
    crate::security::constant_time_eq(&actual, &expected)
}

fn is_disposable_filename(name: &str) -> bool {
    name.ends_with(".tmp")
        || name.contains(".tmp.")
        || name.ends_with(".bak")
        || name.ends_with(".wal")
        || name.ends_with(".shm")
}

fn collect_dir_files(
    dir: &Path,
    archive_prefix: &str,
    out: &mut BTreeMap<String, PathBuf>,
) -> Result<(), String> {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return Ok(());
    };
    if !meta.file_type().is_dir() {
        return Ok(());
    }
    let mut stack = vec![(dir.to_path_buf(), archive_prefix.to_string())];
    while let Some((cur_dir, cur_prefix)) = stack.pop() {
        let entries = fs::read_dir(&cur_dir)
            .map_err(|e| format!("read dir {}: {e}", cur_dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("read dir entry: {e}"))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("stat {}: {e}", path.display()))?;
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if name == "." || name == ".." {
                continue;
            }
            let rel = format!("{cur_prefix}/{name}");
            if file_type.is_dir() {
                stack.push((path, rel));
            } else if file_type.is_file() && !is_disposable_filename(&name) {
                out.insert(rel, path);
            }
        }
    }
    Ok(())
}

fn collect_tracked_paths(
    state_dir: &Path,
    opts: &BackupOptions,
) -> Result<(BTreeMap<String, PathBuf>, Option<PathBuf>), String> {
    let mut files = BTreeMap::new();
    for name in TRACKED_ROOT_FILES {
        let path = state_dir.join(name);
        if let Ok(meta) = fs::symlink_metadata(&path)
            && meta.file_type().is_file()
        {
            files.insert(format!("state/{name}"), path);
        }
    }
    for dir_name in TRACKED_DIRS_ALWAYS {
        collect_dir_files(&state_dir.join(dir_name), &format!("state/{dir_name}"), &mut files)?;
    }
    if opts.include_packs {
        collect_dir_files(&state_dir.join("packs"), "state/packs", &mut files)?;
    }
    if let Some(cfg_path) = &opts.config_path
        && let Ok(meta) = fs::symlink_metadata(cfg_path)
        && meta.file_type().is_file()
    {
        files.insert("config/quack.toml".into(), cfg_path.clone());
    }
    let cameras_db = state_dir.join("cameras.db");
    let has_cameras_db = fs::symlink_metadata(&cameras_db)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false);
    Ok((files, has_cameras_db.then_some(cameras_db)))
}

fn mtime_nanos(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn compute_etag_and_stats(
    state_dir: &Path,
    opts: &BackupOptions,
) -> Result<(String, usize, u64), String> {
    let (files, cameras_db) = collect_tracked_paths(state_dir, opts)?;
    let mut hasher = Sha256::new();
    hasher.update(if opts.include_packs { b"packs=1;" } else { b"packs=0;" });

    let mut tracked_files = files.len();
    let mut estimated_bytes = 0u64;

    for (rel, path) in &files {
        let bytes = fs::read(path)
            .map_err(|e| format!("read tracked file {rel}: {e}"))?;
        let digest = Sha256::digest(&bytes);
        estimated_bytes = estimated_bytes.saturating_add(bytes.len() as u64);
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(digest);
    }

    if let Some(db_path) = &cameras_db {
        tracked_files += 1;
        if let Ok(meta) = fs::symlink_metadata(db_path)
            && meta.file_type().is_file()
        {
            estimated_bytes = estimated_bytes.saturating_add(meta.len());
            hasher.update(b"state/cameras.db\0");
            hasher.update(meta.len().to_le_bytes());
            hasher.update(mtime_nanos(&meta).to_le_bytes());
        }
        let wal_path = append_suffix(db_path, "-wal")
            .map_err(|e| format!("cameras.db-wal path: {e}"))?;
        if let Ok(wal_meta) = fs::symlink_metadata(&wal_path)
            && wal_meta.file_type().is_file()
        {
            estimated_bytes = estimated_bytes.saturating_add(wal_meta.len());
            hasher.update(b"state/cameras.db-wal\0");
            hasher.update(wal_meta.len().to_le_bytes());
            hasher.update(mtime_nanos(&wal_meta).to_le_bytes());
        }
    }

    let digest: [u8; 32] = hasher.finalize().into();
    let mut etag = String::with_capacity(64);
    for b in digest {
        let _ = write!(etag, "{b:02x}");
    }
    Ok((etag, tracked_files, estimated_bytes))
}

/// Fast, read-only content fingerprint over tracked backup state.
pub fn compute_backup_etag(state_dir: &Path, opts: &BackupOptions) -> Result<String, String> {
    let (etag, _, _) = compute_etag_and_stats(state_dir, opts)?;
    Ok(etag)
}

/// Inspect current backup readiness, ETag, last backup timestamp, and estimated payload size.
pub fn backup_status(state_dir: &Path, opts: &BackupOptions) -> Result<BackupStatus, String> {
    let recovery_key_initialized = read_existing_recovery_key(state_dir)
        .ok()
        .flatten()
        .is_some();

    let pull_token_configured = pull_token_configured(state_dir);

    let meta = read_backup_meta(state_dir).unwrap_or_default();
    let last_backup_at_unix = meta.last_backup_at_unix.filter(|&ts| ts > 0);
    let recovery_key_locked = meta.recovery_key_locked;
    let recovery_key_revealed =
        meta.recovery_key_revealed_at_unix.is_some() || recovery_key_locked;

    let (content_etag, tracked_files, estimated_bytes) = compute_etag_and_stats(state_dir, opts)?;

    Ok(BackupStatus {
        recovery_key_initialized,
        recovery_key_revealed,
        recovery_key_locked,
        pull_token_configured,
        content_etag,
        last_backup_at_unix,
        tracked_files,
        estimated_bytes,
    })
}

fn snapshot_sqlite_bytes(db_path: &Path) -> Result<Vec<u8>, String> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = append_suffix(
        db_path,
        &format!(".vacuum.{}.{seq}.tmp", std::process::id()),
    )
    .map_err(|e| format!("sqlite snapshot path: {e}"))?;
    let _guard = TempPathGuard::new(tmp_path.clone());

    let conn = Connection::open(db_path)
        .map_err(|e| format!("open {} for backup: {e}", db_path.display()))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(3));
    let tmp_str = tmp_path
        .to_str()
        .ok_or_else(|| "non-UTF8 temp path for SQLite snapshot".to_string())?;
    conn.execute("VACUUM INTO ?1", [tmp_str])
        .map_err(|e| format!("VACUUM INTO {}: {e}", db_path.display()))?;
    drop(conn);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }

    fs::read(&tmp_path).map_err(|e| format!("read SQLite snapshot: {e}"))
}

fn derive_aead_key(raw_key: &[u8; 32], salt: &[u8; 16]) -> Result<LessSafeKey, String> {
    let salt = Salt::new(HKDF_SHA256, salt);
    let prk = salt.extract(raw_key);
    let okm = prk
        .expand(&[HKDF_INFO], &AES_256_GCM)
        .map_err(|_| "HKDF expand failed".to_string())?;
    let mut key_bytes = [0u8; 32];
    okm.fill(&mut key_bytes)
        .map_err(|_| "HKDF fill failed".to_string())?;
    let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes)
        .map_err(|_| "AES-256-GCM key init failed".to_string())?;
    Ok(LessSafeKey::new(unbound))
}

fn append_tar_bytes(
    builder: &mut tar::Builder<GzEncoder<Vec<u8>>>,
    rel_path: &str,
    bytes: &[u8],
    mode: u32,
    mtime: u64,
) -> Result<(), String> {
    let mut header = tar::Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(mode);
    header.set_mtime(mtime);
    header.set_cksum();
    builder
        .append_data(&mut header, rel_path, Cursor::new(bytes))
        .map_err(|e| format!("append tar entry {rel_path}: {e}"))
}

fn is_root_sensitive_state_rel(rel: &str) -> bool {
    TRACKED_ROOT_FILES.contains(&rel) || rel == "cameras.db"
}

fn mode_for_archive_path(archive_path: &str) -> u32 {
    if let Some(rel) = archive_path.strip_prefix("state/")
        && is_root_sensitive_state_rel(rel)
    {
        return 0o600;
    }
    if archive_path == "config/quack.toml" || archive_path == "config/home-companion.toml" {
        return 0o600;
    }
    0o644
}

/// Export a deterministically archived, gzip-compressed, `QBK1`-encrypted `.quack-backup` blob.
pub fn export_encrypted_backup(
    state_dir: &Path,
    opts: &BackupOptions,
) -> Result<ExportedBackup, String> {
    let recovery_key = ensure_recovery_key(state_dir)?;
    let raw_key = decode_recovery_key(&recovery_key)?;
    let created_at_unix = now_unix_secs();
    let etag = compute_backup_etag(state_dir, opts)?;
    let (files, cameras_db) = collect_tracked_paths(state_dir, opts)?;

    let mut payloads: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (rel, path) in files {
        let bytes = fs::read(&path).map_err(|e| format!("read {rel}: {e}"))?;
        payloads.insert(rel, bytes);
    }
    if let Some(db_path) = cameras_db {
        let db_bytes = snapshot_sqlite_bytes(&db_path)?;
        payloads.insert("state/cameras.db".into(), db_bytes);
    }

    let manifest_files: Vec<ManifestFileEntry> = payloads
        .iter()
        .map(|(path, bytes)| ManifestFileEntry {
            path: path.clone(),
            size: bytes.len() as u64,
            sha256: sha256_hex(bytes),
        })
        .collect();
    let file_count = manifest_files.len();

    let manifest = BackupManifest {
        format_version: BACKUP_FORMAT_VERSION,
        created_at_unix,
        include_packs: opts.include_packs,
        content_etag: etag.clone(),
        files: manifest_files,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| format!("serialize manifest.json: {e}"))?;

    let gz = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = tar::Builder::new(gz);
    append_tar_bytes(
        &mut builder,
        "manifest.json",
        &manifest_bytes,
        0o600,
        created_at_unix,
    )?;
    for (rel, bytes) in &payloads {
        let mode = mode_for_archive_path(rel);
        append_tar_bytes(&mut builder, rel, bytes, mode, created_at_unix)?;
    }
    let gz = builder
        .into_inner()
        .map_err(|e| format!("finalize tar archive: {e}"))?;
    let mut plaintext = gz
        .finish()
        .map_err(|e| format!("finalize gzip stream: {e}"))?;

    let salt = random_bytes::<16>()?;
    let nonce_bytes = random_bytes::<12>()?;
    let key = derive_aead_key(&raw_key, &salt)?;

    let mut header = Vec::with_capacity(HEADER_LEN);
    header.extend_from_slice(BACKUP_MAGIC);
    header.extend_from_slice(&salt);
    header.extend_from_slice(&nonce_bytes);

    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(&header[..HEADER_LEN]),
        &mut plaintext,
    )
    .map_err(|_| "encrypt backup archive failed".to_string())?;

    let total_len = header.len().saturating_add(plaintext.len());
    if total_len > MAX_BACKUP_ARCHIVE_BYTES {
        return Err(format!(
            "encrypted backup ({total_len} bytes) exceeds MAX_BACKUP_ARCHIVE_BYTES ({MAX_BACKUP_ARCHIVE_BYTES})"
        ));
    }

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&header);
    out.extend_from_slice(&plaintext);

    {
        let _guard = RECOVERY_KEY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut meta = read_backup_meta(state_dir)?;
        meta.last_backup_at_unix = Some(created_at_unix);
        meta.last_etag = etag.clone();
        write_backup_meta(state_dir, &meta)?;
    }

    Ok(ExportedBackup {
        etag,
        created_at_unix,
        include_packs: opts.include_packs,
        file_count,
        bytes: out,
    })
}

fn validate_archive_rel_path(path: &Path, is_dir: bool) -> Result<String, String> {
    let raw = path
        .to_str()
        .ok_or_else(|| "archive entry path is not valid UTF-8".to_string())?;
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') || raw.contains('\r') || raw.contains('\n') {
        return Err(format!("invalid archive entry path: {raw:?}"));
    }

    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| "non-UTF8 archive path segment".to_string())?;
                if s.is_empty() || s == "." || s == ".." {
                    return Err(format!("unsafe archive path segment in {raw:?}"));
                }
                parts.push(s.to_string());
            }
            Component::RootDir | Component::Prefix(_) | Component::ParentDir | Component::CurDir => {
                return Err(format!("disallowed path component in archive entry: {raw:?}"));
            }
        }
    }
    if parts.is_empty() {
        return Err("empty archive entry path".into());
    }
    let normalized = parts.join("/");
    if is_dir {
        let allowed_dir = normalized == "state"
            || normalized == "config"
            || normalized == "state/prompts"
            || normalized.starts_with("state/prompts/")
            || normalized == "state/wake"
            || normalized.starts_with("state/wake/")
            || normalized == "state/wake_models"
            || normalized.starts_with("state/wake_models/")
            || normalized == "state/companion-photos"
            || normalized.starts_with("state/companion-photos/")
            || normalized == "state/packs"
            || normalized.starts_with("state/packs/");
        if !allowed_dir {
            return Err(format!("disallowed directory in archive: {normalized}"));
        }
        return Ok(normalized);
    }

    if normalized == "manifest.json"
        || normalized == "config/quack.toml"
        || normalized == "config/home-companion.toml"
    {
        return Ok(normalized);
    }

    let Some(state_rel) = normalized.strip_prefix("state/") else {
        return Err(format!("path outside allowed backup roots: {normalized}"));
    };
    let last_name = parts.last().map(String::as_str).unwrap_or("");
    if is_disposable_filename(last_name)
        || state_rel == RECOVERY_KEY_FILE
        || state_rel == BACKUP_META_FILE
        || state_rel == "companion-sessions.json"
        || state_rel == crate::speaker_profiles::SPEAKER_PROFILES_FILE
        || state_rel == crate::music::SPEAKER_MUSIC_PREFS_FILE
        || state_rel == crate::voice_memory::NOTEBOOK_FILE
        || state_rel == crate::voice_memory::CONSENT_FILE
        || state_rel == "youtube-history.json"
        || state_rel == "youtube-visitor.json"
        || state_rel == "youtube-clients.json"
        || state_rel == "music-pinned"
        || state_rel.starts_with("music-pinned/")
    {
        return Err(format!("forbidden file in backup archive: {normalized}"));
    }
    let allowed_file = is_root_sensitive_state_rel(state_rel)
        || state_rel.starts_with("prompts/")
        || state_rel.starts_with("wake/")
        || state_rel.starts_with("wake_models/")
        || state_rel.starts_with("companion-photos/")
        || state_rel.starts_with("packs/");
    if !allowed_file {
        return Err(format!("unrecognized file in backup archive: {normalized}"));
    }
    Ok(normalized)
}

fn commit_path_inside_root(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let mut dst = root.to_path_buf();
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\0') {
            return Err(format!("invalid restore path segment: {rel}"));
        }
        dst.push(seg);
        if let Ok(meta) = fs::symlink_metadata(&dst)
            && meta.file_type().is_symlink()
        {
            return Err(format!("refusing to write through symlink: {}", dst.display()));
        }
    }
    Ok(dst)
}

/// Decrypt, verify, and atomically restore a `.quack-backup` archive into `state_dir` using
/// [`RestoreMode::SameDevice`] semantics.
///
/// Fails closed on size violations, AEAD tampering, wrong recovery key, path traversal,
/// symlinks/hardlinks, decompression bombs, or manifest SHA-256 mismatches before touching
/// any live file in `state_dir`.
pub fn restore_encrypted_backup(
    state_dir: &Path,
    encrypted_bytes: &[u8],
    recovery_key: &str,
    config_restore_path: Option<&Path>,
) -> Result<RestoreSummary, String> {
    restore_encrypted_backup_with_options(
        state_dir,
        encrypted_bytes,
        recovery_key,
        config_restore_path,
        &RestoreOptions::default(),
    )
}

/// Decrypt, verify, and atomically restore a `.quack-backup` archive into `state_dir` with
/// explicit [`RestoreOptions`] (`RestoreMode::SameDevice` vs `RestoreMode::NewRoomUnit` /
/// `preserve_device_local`).
pub fn restore_encrypted_backup_with_options(
    state_dir: &Path,
    encrypted_bytes: &[u8],
    recovery_key: &str,
    config_restore_path: Option<&Path>,
    options: &RestoreOptions,
) -> Result<RestoreSummary, String> {
    if encrypted_bytes.len() > MAX_BACKUP_ARCHIVE_BYTES {
        return Err(format!(
            "backup archive exceeds MAX_BACKUP_ARCHIVE_BYTES ({MAX_BACKUP_ARCHIVE_BYTES})"
        ));
    }
    if encrypted_bytes.len() < HEADER_LEN + TAG_LEN {
        return Err("backup archive is too small to contain valid QBK1 header and tag".into());
    }
    if &encrypted_bytes[..4] != BACKUP_MAGIC {
        return Err("invalid backup magic header (expected QBK1)".into());
    }

    let raw_key = decode_recovery_key(recovery_key)?;
    let salt: [u8; 16] = encrypted_bytes[4..20]
        .try_into()
        .map_err(|_| "invalid salt slice".to_string())?;
    let nonce_bytes: [u8; 12] = encrypted_bytes[20..32]
        .try_into()
        .map_err(|_| "invalid nonce slice".to_string())?;
    let key = derive_aead_key(&raw_key, &salt)?;

    let mut ciphertext = encrypted_bytes[HEADER_LEN..].to_vec();
    let plaintext = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(&encrypted_bytes[..HEADER_LEN]),
            &mut ciphertext,
        )
        .map_err(|_| "backup decryption failed (wrong recovery key or tampered archive)".to_string())?;

    fs::create_dir_all(state_dir).map_err(|e| format!("create state_dir: {e}"))?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage_dir = state_dir.join(format!(".restore-staging.{}.{seq}", std::process::id()));
    fs::create_dir_all(&stage_dir).map_err(|e| format!("create restore staging dir: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&stage_dir, fs::Permissions::from_mode(0o700));
    }
    let _stage_guard = TempDirGuard::new(stage_dir.clone());

    let gz = GzDecoder::new(Cursor::new(plaintext));
    let bounded = BoundedReader::new(gz, MAX_UNCOMPRESSED_BACKUP_BYTES);
    let mut archive = tar::Archive::new(bounded);

    let mut manifest_bytes: Option<Vec<u8>> = None;
    let mut extracted_files: BTreeMap<String, (PathBuf, u64, String)> = BTreeMap::new();
    let mut entry_count = 0usize;

    let entries = archive
        .entries()
        .map_err(|e| format!("read backup tar entries: {e}"))?;
    for entry_res in entries {
        entry_count += 1;
        if entry_count > MAX_BACKUP_ENTRIES {
            return Err(format!(
                "backup archive exceeds MAX_BACKUP_ENTRIES ({MAX_BACKUP_ENTRIES})"
            ));
        }

        let mut entry = entry_res.map_err(|e| format!("read tar entry: {e}"))?;
        let entry_type = entry.header().entry_type();
        let is_dir = match entry_type {
            tar::EntryType::Regular => false,
            tar::EntryType::Directory => true,
            other => {
                return Err(format!("disallowed tar entry type: {other:?}"));
            }
        };

        let raw_path = entry
            .path()
            .map_err(|e| format!("read tar entry path: {e}"))?
            .into_owned();
        let rel = validate_archive_rel_path(&raw_path, is_dir)?;
        if is_dir {
            continue;
        }

        let mut content = Vec::new();
        entry
            .read_to_end(&mut content)
            .map_err(|e| format!("extract {rel}: {e}"))?;

        if rel == "manifest.json" {
            if manifest_bytes.is_some() {
                return Err("duplicate manifest.json in archive".into());
            }
            manifest_bytes = Some(content);
            continue;
        }

        if extracted_files.contains_key(&rel) {
            return Err(format!("duplicate archive entry: {rel}"));
        }

        let staged_path = commit_path_inside_root(&stage_dir, &rel)?;
        write_file_atomic_durable(&staged_path, &content, 0o600)
            .map_err(|e| format!("stage {rel}: {e}"))?;
        let digest = sha256_hex(&content);
        extracted_files.insert(rel, (staged_path, content.len() as u64, digest));
    }

    let manifest_raw = manifest_bytes
        .ok_or_else(|| "backup archive is missing manifest.json".to_string())?;
    let manifest: BackupManifest = serde_json::from_slice(&manifest_raw)
        .map_err(|e| format!("parse manifest.json: {e}"))?;
    if manifest.format_version != BACKUP_FORMAT_VERSION {
        return Err(format!(
            "unsupported backup format_version {}",
            manifest.format_version
        ));
    }

    let mut manifested_paths = BTreeSet::new();
    for item in &manifest.files {
        if !manifested_paths.insert(item.path.clone()) {
            return Err(format!("duplicate path in manifest.json: {}", item.path));
        }
        let Some((_, actual_size, actual_sha)) = extracted_files.get(&item.path) else {
            return Err(format!(
                "manifest lists missing file {}",
                item.path
            ));
        };
        if *actual_size != item.size || *actual_sha != item.sha256 {
            return Err(format!(
                "manifest SHA-256 mismatch for {}",
                item.path
            ));
        }
    }
    for rel in extracted_files.keys() {
        if !manifested_paths.contains(rel) {
            return Err(format!("archive contains unmanifested file {rel}"));
        }
    }

    let preserve_local = options.should_preserve_device_local();
    let mut restored_files = 0usize;
    let mut preserved_device_local_files = 0usize;
    for (rel, (staged_path, _, _)) in &extracted_files {
        let bytes = fs::read(staged_path)
            .map_err(|e| format!("read staged {rel}: {e}"))?;
        if rel == "config/quack.toml" || rel == "config/home-companion.toml" {
            if preserve_local {
                preserved_device_local_files += 1;
                continue;
            }
            if let Some(cfg_dst) = config_restore_path {
                write_file_atomic_durable(cfg_dst, &bytes, 0o600)
                    .map_err(|e| format!("restore {}: {e}", cfg_dst.display()))?;
                restored_files += 1;
            }
            continue;
        }
        if let Some(state_rel) = rel.strip_prefix("state/") {
            let dst = commit_path_inside_root(state_dir, state_rel)?;
            let mode = mode_for_archive_path(rel);
            if preserve_local {
                if state_rel == "settings.json" {
                    let existing = read_existing_regular_file(&dst)?;
                    let merged =
                        merge_settings_json_preserving_device_local(existing.as_deref(), &bytes)?;
                    write_file_atomic_durable(&dst, &merged, mode)
                        .map_err(|e| format!("restore {state_rel}: {e}"))?;
                    restored_files += 1;
                    preserved_device_local_files += 1;
                    continue;
                }
                if state_rel == "settings.toml" {
                    let existing = read_existing_regular_file(&dst)?;
                    if let Some(merged) =
                        merge_settings_toml_preserving_device_local(existing.as_deref(), &bytes)?
                    {
                        write_file_atomic_durable(&dst, &merged, mode)
                            .map_err(|e| format!("restore {state_rel}: {e}"))?;
                        restored_files += 1;
                    }
                    preserved_device_local_files += 1;
                    continue;
                }
                if state_rel == crate::youtube_policy::YOUTUBE_POLICY_FILE {
                    let existing = read_existing_regular_file(&dst)?;
                    let merged =
                        merge_youtube_policy_preserving_device_local(existing.as_deref(), &bytes)?;
                    write_file_atomic_durable(&dst, &merged, mode)
                        .map_err(|e| format!("restore {state_rel}: {e}"))?;
                    restored_files += 1;
                    preserved_device_local_files += 1;
                    continue;
                }
                if crate::family_link::classify_state_file(state_rel)
                    == crate::family_link::SyncScope::DeviceLocal
                {
                    preserved_device_local_files += 1;
                    continue;
                }
            }
            if state_rel == "cameras.db" {
                for suffix in ["-wal", "-shm"] {
                    if let Ok(sidecar) = append_suffix(&dst, suffix) {
                        let _ = fs::remove_file(sidecar);
                    }
                }
            }
            write_file_atomic_durable(&dst, &bytes, mode)
                .map_err(|e| format!("restore {state_rel}: {e}"))?;
            restored_files += 1;
        }
    }

    Ok(RestoreSummary {
        format_version: manifest.format_version,
        created_at_unix: manifest.created_at_unix,
        restored_files,
        preserved_device_local_files,
        include_packs: manifest.include_packs,
        restart_recommended: true,
    })
}

fn read_existing_regular_file(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => fs::read(path)
            .map(Some)
            .map_err(|e| format!("read existing {}: {e}", path.display())),
        Ok(_) => Err(format!("refusing non-regular existing file: {}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("stat {}: {e}", path.display())),
    }
}

fn merge_settings_json_object(
    existing: Option<&serde_json::Map<String, serde_json::Value>>,
    archived: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut merged = existing.cloned().unwrap_or_default();
    for (key, value) in archived {
        if crate::family_link::classify_setting_key(key)
            == crate::family_link::SyncScope::HouseholdShared
        {
            merged.insert(key.clone(), value.clone());
        }
    }
    merged
}

fn merge_settings_json_preserving_device_local(
    existing_bytes: Option<&[u8]>,
    archived_bytes: &[u8],
) -> Result<Vec<u8>, String> {
    let archived: serde_json::Value = serde_json::from_slice(archived_bytes)
        .map_err(|e| format!("parse archived settings.json: {e}"))?;
    let existing: Option<serde_json::Value> = existing_bytes
        .and_then(|raw| serde_json::from_slice(raw).ok());

    if let Some(archived_current) = archived.get("current").and_then(serde_json::Value::as_object) {
        let base_current_val = match existing
            .as_ref()
            .and_then(|v| v.get("current"))
            .and_then(serde_json::Value::as_object)
        {
            Some(obj) => obj.clone(),
            None => serde_json::to_value(crate::state::DeviceSettings::default())
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
        };
        let merged_current = merge_settings_json_object(Some(&base_current_val), archived_current);
        let undo_stack = existing
            .as_ref()
            .and_then(|v| v.get("undo_stack"))
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let out = serde_json::json!({
            "current": serde_json::Value::Object(merged_current),
            "undo_stack": serde_json::Value::Array(undo_stack),
        });
        return serde_json::to_vec_pretty(&out)
            .map_err(|e| format!("serialize merged settings.json: {e}"));
    }

    if let Some(archived_obj) = archived.as_object() {
        let existing_obj = existing.as_ref().and_then(serde_json::Value::as_object);
        let merged = merge_settings_json_object(existing_obj, archived_obj);
        return serde_json::to_vec_pretty(&serde_json::Value::Object(merged))
            .map_err(|e| format!("serialize merged settings.json: {e}"));
    }

    Err("archived settings.json is not a JSON object".into())
}

fn merge_youtube_policy_preserving_device_local(
    existing_bytes: Option<&[u8]>,
    archived_bytes: &[u8],
) -> Result<Vec<u8>, String> {
    let archived: serde_json::Value = serde_json::from_slice(archived_bytes)
        .map_err(|e| format!("parse archived youtube-policy.json: {e}"))?;
    let Some(archived_obj) = archived.as_object() else {
        return Err("archived youtube-policy.json is not a JSON object".into());
    };
    let mut merged = existing_bytes
        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_else(|| {
            let mut obj = serde_json::Map::new();
            if let Ok(default_room) =
                serde_json::to_value(crate::youtube_policy::RoomYouTubePolicy::default())
            {
                obj.insert("room".into(), default_room);
            }
            obj
        });
    for shared_key in ["household_allowlist", "revision"] {
        if let Some(val) = archived_obj.get(shared_key) {
            merged.insert(shared_key.into(), val.clone());
        }
    }
    serde_json::to_vec_pretty(&serde_json::Value::Object(merged))
        .map_err(|e| format!("serialize merged youtube-policy.json: {e}"))
}

fn merge_settings_toml_preserving_device_local(
    existing_bytes: Option<&[u8]>,
    archived_bytes: &[u8],
) -> Result<Option<Vec<u8>>, String> {
    let archived_str = std::str::from_utf8(archived_bytes)
        .map_err(|e| format!("archived settings.toml is not UTF-8: {e}"))?;
    let archived_table: toml::Table = toml::from_str(archived_str)
        .map_err(|e| format!("parse archived settings.toml: {e}"))?;
    let mut merged: toml::Table = existing_bytes
        .and_then(|raw| std::str::from_utf8(raw).ok())
        .and_then(|s| toml::from_str(s).ok())
        .unwrap_or_default();

    let mut changed = false;
    for (key, value) in archived_table {
        if crate::family_link::classify_setting_key(&key)
            == crate::family_link::SyncScope::HouseholdShared
        {
            merged.insert(key, value);
            changed = true;
        }
    }
    if !changed && existing_bytes.is_none() {
        return Ok(None);
    }
    let rendered =
        toml::to_string_pretty(&merged).map_err(|e| format!("serialize merged settings.toml: {e}"))?;
    Ok(Some(rendered.into_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn build_custom_encrypted_archive(
        raw_key: &[u8; 32],
        entries: &[(&str, tar::EntryType, &[u8], Option<&str>)],
    ) -> Vec<u8> {
        let gz = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = tar::Builder::new(gz);
        for (path, kind, data, link_target) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*kind);
            header.set_mode(0o644);
            header.set_mtime(1_700_000_000);
            if let Some(target) = link_target {
                header.set_size(0);
                // Write raw path directly into header bytes to bypass tar crate's safe path check.
                let mut raw = [0u8; 100];
                let bytes = path.as_bytes();
                raw[..bytes.len()].copy_from_slice(bytes);
                header.as_gnu_mut().unwrap().name = raw;
                let mut link_raw = [0u8; 100];
                let lb = target.as_bytes();
                link_raw[..lb.len()].copy_from_slice(lb);
                header.as_gnu_mut().unwrap().linkname = link_raw;
                header.set_cksum();
                builder.append(&header, Cursor::new(&[][..])).unwrap();
            } else {
                header.set_size(data.len() as u64);
                let mut raw = [0u8; 100];
                let bytes = path.as_bytes();
                raw[..bytes.len()].copy_from_slice(bytes);
                header.as_gnu_mut().unwrap().name = raw;
                header.set_cksum();
                builder.append(&header, Cursor::new(*data)).unwrap();
            }
        }
        let gz = builder.into_inner().unwrap();
        let mut plaintext = gz.finish().unwrap();
        let salt = [7u8; 16];
        let nonce_bytes = [9u8; 12];
        let key = derive_aead_key(raw_key, &salt).unwrap();
        let mut header = Vec::with_capacity(HEADER_LEN);
        header.extend_from_slice(BACKUP_MAGIC);
        header.extend_from_slice(&salt);
        header.extend_from_slice(&nonce_bytes);
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(&header[..HEADER_LEN]),
            &mut plaintext,
        )
        .unwrap();
        header.extend_from_slice(&plaintext);
        header
    }

    #[test]
    fn round_trip_export_and_restore_with_wal_db_prompts_and_packs() {
        let src_dir = tempdir().unwrap();
        let state = src_dir.path();
        fs::write(state.join("settings.json"), br#"{"volume":55}"#).unwrap();
        fs::write(state.join("settings.toml"), b"language = \"en\"\n").unwrap();
        fs::create_dir_all(state.join("prompts")).unwrap();
        fs::write(state.join("prompts/custom.md"), b"Be concise.").unwrap();
        fs::create_dir_all(state.join("packs/sounds/rain")).unwrap();
        fs::write(state.join("packs/sounds/rain/pack.toml"), b"id = \"rain\"\n").unwrap();
        for file in [
            "speaker-profiles.json",
            "speaker-music-prefs.json",
            "voice-notebook.json",
            "voice-learning-consent",
        ] {
            fs::write(state.join(file), b"sample").unwrap();
        }
        // Disposable files that must NEVER be archived.
        fs::create_dir_all(state.join("update")).unwrap();
        fs::write(state.join("update/blob.tar"), b"disposable").unwrap();
        fs::write(state.join("settings.json.bak"), b"old-bak").unwrap();
        fs::write(state.join("settings.json.tmp"), b"tmp").unwrap();

        // Create a WAL-mode cameras.db with uncommitted WAL frames to verify VACUUM INTO.
        let db_path = state.join("cameras.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             CREATE TABLE presets (id TEXT PRIMARY KEY, name TEXT);
             INSERT INTO presets (id, name) VALUES ('p1', 'Front');",
        )
        .unwrap();

        let cfg_src = src_dir.path().join("home-companion.toml");
        fs::write(&cfg_src, b"[quack]\nenabled = true\n").unwrap();

        let key = ensure_recovery_key(state).unwrap();
        assert_eq!(key.len(), 43);
        assert_eq!(ensure_recovery_key(state).unwrap(), key);

        let opts = BackupOptions {
            include_packs: true,
            config_path: Some(cfg_src.clone()),
        };
        let exported = export_encrypted_backup(state, &opts).unwrap();
        assert!(exported.bytes.starts_with(BACKUP_MAGIC));
        assert!(exported.file_count >= 5);

        let dst_dir = tempdir().unwrap();
        let dst_cfg = dst_dir.path().join("restored-home-companion.toml");
        let summary = restore_encrypted_backup(
            dst_dir.path(),
            &exported.bytes,
            &key,
            Some(&dst_cfg),
        )
        .unwrap();
        assert_eq!(summary.format_version, 1);
        assert!(summary.include_packs);
        assert!(summary.restart_recommended);
        assert_eq!(
            fs::read_to_string(dst_dir.path().join("settings.json")).unwrap(),
            r#"{"volume":55}"#
        );
        assert_eq!(
            fs::read_to_string(dst_dir.path().join("prompts/custom.md")).unwrap(),
            "Be concise."
        );
        assert_eq!(
            fs::read_to_string(dst_dir.path().join("packs/sounds/rain/pack.toml")).unwrap(),
            "id = \"rain\"\n"
        );
        assert_eq!(
            fs::read_to_string(&dst_cfg).unwrap(),
            "[quack]\nenabled = true\n"
        );
        assert!(!dst_dir.path().join("update/blob.tar").exists());
        assert!(!dst_dir.path().join("settings.json.bak").exists());
        assert!(!dst_dir.path().join("settings.json.tmp").exists());
        assert!(!dst_dir.path().join("backup-recovery.key").exists());
        for file in [
            "speaker-profiles.json",
            "speaker-music-prefs.json",
            "voice-notebook.json",
            "voice-learning-consent",
        ] {
            assert!(!dst_dir.path().join(file).exists());
        }

        let restored_conn = Connection::open(dst_dir.path().join("cameras.db")).unwrap();
        let name: String = restored_conn
            .query_row("SELECT name FROM presets WHERE id = 'p1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name, "Front");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let s_mode = fs::metadata(dst_dir.path().join("settings.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let p_mode = fs::metadata(dst_dir.path().join("packs/sounds/rain/pack.toml"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(s_mode, 0o600);
            assert_eq!(p_mode, 0o644);
        }
    }

    #[test]
    fn wrong_key_and_tampered_ciphertext_fail_closed_without_modifying_state() {
        let src_dir = tempdir().unwrap();
        fs::write(src_dir.path().join("settings.json"), br#"{"volume":30}"#).unwrap();
        let key = ensure_recovery_key(src_dir.path()).unwrap();
        let exported = export_encrypted_backup(
            src_dir.path(),
            &BackupOptions::default(),
        )
        .unwrap();

        let target_dir = tempdir().unwrap();
        fs::write(target_dir.path().join("settings.json"), br#"{"volume":99}"#).unwrap();

        let wrong_key = URL_SAFE_NO_PAD.encode([42u8; 32]);
        assert!(
            restore_encrypted_backup(target_dir.path(), &exported.bytes, &wrong_key, None)
                .is_err()
        );

        let mut tampered = exported.bytes.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(
            restore_encrypted_backup(target_dir.path(), &tampered, &key, None).is_err()
        );

        assert_eq!(
            fs::read_to_string(target_dir.path().join("settings.json")).unwrap(),
            r#"{"volume":99}"#
        );
    }

    #[test]
    fn crafted_malicious_archives_are_rejected_without_touching_state() {
        let dir = tempdir().unwrap();
        let key_bytes = [11u8; 32];
        let key = URL_SAFE_NO_PAD.encode(key_bytes);
        fs::write(dir.path().join("settings.json"), br#"{"volume":50}"#).unwrap();

        // 1. Path traversal `../escape`
        let manifest_trav = serde_json::to_vec(&BackupManifest {
            format_version: 1,
            created_at_unix: 100,
            include_packs: false,
            content_etag: "abc".into(),
            files: vec![ManifestFileEntry {
                path: "../escape".into(),
                size: 3,
                sha256: sha256_hex(b"bad"),
            }],
        })
        .unwrap();
        let trav_blob = build_custom_encrypted_archive(
            &key_bytes,
            &[
                ("manifest.json", tar::EntryType::Regular, &manifest_trav, None),
                ("../escape", tar::EntryType::Regular, b"bad", None),
            ],
        );
        assert!(restore_encrypted_backup(dir.path(), &trav_blob, &key, None).is_err());

        // 2. Symlink entry
        let manifest_sym = serde_json::to_vec(&BackupManifest {
            format_version: 1,
            created_at_unix: 100,
            include_packs: false,
            content_etag: "abc".into(),
            files: vec![],
        })
        .unwrap();
        let sym_blob = build_custom_encrypted_archive(
            &key_bytes,
            &[
                ("manifest.json", tar::EntryType::Regular, &manifest_sym, None),
                ("state/link", tar::EntryType::Symlink, &[], Some("/etc/passwd")),
            ],
        );
        assert!(restore_encrypted_backup(dir.path(), &sym_blob, &key, None).is_err());

        // 3. Manifest SHA-256 mismatch
        let manifest_bad_sha = serde_json::to_vec(&BackupManifest {
            format_version: 1,
            created_at_unix: 100,
            include_packs: false,
            content_etag: "abc".into(),
            files: vec![ManifestFileEntry {
                path: "state/settings.json".into(),
                size: 4,
                sha256: sha256_hex(b"good"),
            }],
        })
        .unwrap();
        let sha_blob = build_custom_encrypted_archive(
            &key_bytes,
            &[
                ("manifest.json", tar::EntryType::Regular, &manifest_bad_sha, None),
                ("state/settings.json", tar::EntryType::Regular, b"evil", None),
            ],
        );
        assert!(restore_encrypted_backup(dir.path(), &sha_blob, &key, None).is_err());

        assert_eq!(
            fs::read_to_string(dir.path().join("settings.json")).unwrap(),
            r#"{"volume":50}"#
        );
    }

    #[test]
    fn etag_is_stable_across_exports_and_changes_on_mutation() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("settings.json"), br#"{"volume":65}"#).unwrap();
        let opts = BackupOptions::default();

        let etag1 = compute_backup_etag(dir.path(), &opts).unwrap();
        let etag2 = compute_backup_etag(dir.path(), &opts).unwrap();
        assert_eq!(etag1, etag2);

        let exported = export_encrypted_backup(dir.path(), &opts).unwrap();
        assert_eq!(exported.etag, etag1);
        let etag_after_export = compute_backup_etag(dir.path(), &opts).unwrap();
        assert_eq!(etag_after_export, etag1);

        let status = backup_status(dir.path(), &opts).unwrap();
        assert!(status.recovery_key_initialized);
        assert_eq!(status.content_etag, etag1);
        assert!(status.last_backup_at_unix.is_some());

        // Same byte length, different content -> must change ETag!
        fs::write(dir.path().join("settings.json"), br#"{"volume":70}"#).unwrap();
        let etag_changed = compute_backup_etag(dir.path(), &opts).unwrap();
        assert_ne!(etag_changed, etag1);
    }

    #[test]
    fn include_packs_false_excludes_packs() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("settings.json"), br#"{"volume":50}"#).unwrap();
        fs::create_dir_all(dir.path().join("packs/characters/hero")).unwrap();
        fs::write(dir.path().join("packs/characters/hero/character.toml"), b"id = \"hero\"\n").unwrap();
        let key = ensure_recovery_key(dir.path()).unwrap();

        let exported = export_encrypted_backup(
            dir.path(),
            &BackupOptions {
                include_packs: false,
                config_path: None,
            },
        )
        .unwrap();
        assert!(!exported.include_packs);
        assert_eq!(exported.file_count, 1);

        let dst = tempdir().unwrap();
        let summary = restore_encrypted_backup(dst.path(), &exported.bytes, &key, None).unwrap();
        assert!(!summary.include_packs);
        assert!(!dst.path().join("packs/characters/hero/character.toml").exists());
    }

    #[test]
    fn rotate_and_verify_pull_token() {
        let dir = tempdir().unwrap();
        assert!(!verify_pull_token(dir.path(), "anything"));
        let tok1 = rotate_pull_token(dir.path()).unwrap();
        assert!(verify_pull_token(dir.path(), &tok1));
        assert!(!verify_pull_token(dir.path(), "wrong-token"));

        let tok2 = rotate_pull_token(dir.path()).unwrap();
        assert_ne!(tok1, tok2);
        assert!(!verify_pull_token(dir.path(), &tok1));
        assert!(verify_pull_token(dir.path(), &tok2));
    }

    #[test]
    fn write_file_atomic_durable_with_bak_preserves_prior_good_bytes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        write_file_atomic_durable_with_bak(&path, br#"{"v":1}"#, 0o600).unwrap();
        let bak = backup_sidecar_path(&path).unwrap();
        assert!(!bak.exists());

        write_file_atomic_durable_with_bak(&path, br#"{"v":2}"#, 0o600).unwrap();
        assert_eq!(fs::read(&path).unwrap(), br#"{"v":2}"#);
        assert_eq!(fs::read(&bak).unwrap(), br#"{"v":1}"#);
    }

    #[test]
    fn voice_memory_stores_are_excluded_from_export_and_rejected_on_restore() {
        let src = tempdir().unwrap();
        let key = ensure_recovery_key(src.path()).unwrap();
        let key_bytes = decode_recovery_key(&key).unwrap();
        fs::write(src.path().join("settings.json"), br#"{"volume":45}"#).unwrap();
        write_file_atomic_durable(
            &src.path().join(crate::speaker_profiles::SPEAKER_PROFILES_FILE),
            br#"{"version":2,"model":"test","profiles":[]}"#,
            0o600,
        )
        .unwrap();
        write_file_atomic_durable(
            &src.path().join(crate::voice_memory::NOTEBOOK_FILE),
            br#"{"version":1,"household":{"entries":[],"turns":[]},"personal":{}}"#,
            0o600,
        )
        .unwrap();
        write_file_atomic_durable(
            &src.path().join(crate::music::SPEAKER_MUSIC_PREFS_FILE),
            br#"[{"speaker_id":"spk-1","provider_id":"spotify"}]"#,
            0o600,
        )
        .unwrap();
        write_file_atomic_durable(&src.path().join("voice-learning-consent"), b"enabled", 0o600)
            .unwrap();

        let exported = export_encrypted_backup(src.path(), &BackupOptions::default()).unwrap();
        assert_eq!(
            exported.file_count, 1,
            "shared backup must only include settings.json, never speaker profiles or voice notebook"
        );

        let dst = tempdir().unwrap();
        restore_encrypted_backup(dst.path(), &exported.bytes, &key, None).unwrap();
        assert!(dst.path().join("settings.json").exists());
        assert!(!dst.path().join(crate::speaker_profiles::SPEAKER_PROFILES_FILE).exists());
        assert!(!dst.path().join(crate::music::SPEAKER_MUSIC_PREFS_FILE).exists());
        assert!(!dst.path().join(crate::voice_memory::NOTEBOOK_FILE).exists());
        assert!(!dst.path().join("voice-learning-consent").exists());

        for forbidden in [
            crate::speaker_profiles::SPEAKER_PROFILES_FILE,
            crate::music::SPEAKER_MUSIC_PREFS_FILE,
            crate::voice_memory::NOTEBOOK_FILE,
            "voice-learning-consent",
        ] {
            let rel = format!("state/{forbidden}");
            let payload = b"forged-private-state";
            let manifest = serde_json::to_vec(&BackupManifest {
                format_version: 1,
                created_at_unix: 100,
                include_packs: false,
                content_etag: "abc".into(),
                files: vec![ManifestFileEntry {
                    path: rel.clone(),
                    size: payload.len() as u64,
                    sha256: sha256_hex(payload),
                }],
            })
            .unwrap();
            let forged = build_custom_encrypted_archive(
                &key_bytes,
                &[
                    ("manifest.json", tar::EntryType::Regular, &manifest, None),
                    (&rel, tar::EntryType::Regular, payload, None),
                ],
            );
            assert!(
                restore_encrypted_backup(dst.path(), &forged, &key, None).is_err(),
                "restore must reject forged archive containing {rel}"
            );
            assert!(!dst.path().join(forbidden).exists());
        }
    }

    #[test]
    fn companion_sessions_excluded_from_export_and_rejected_on_restore() {
        let src = tempdir().unwrap();
        let key = ensure_recovery_key(src.path()).unwrap();
        let key_bytes = decode_recovery_key(&key).unwrap();
        fs::write(src.path().join("settings.json"), br#"{"volume":50}"#).unwrap();
        write_file_atomic_durable(
            &src.path().join("companion-sessions.json"),
            br#"[{"id":"dev-1","token_sha256":"deadbeef","device_name":"Phone","client_kind":"web","paired_at":1,"last_seen_at":1}]"#,
            0o600,
        )
        .unwrap();

        let exported = export_encrypted_backup(src.path(), &BackupOptions::default()).unwrap();
        assert_eq!(
            exported.file_count, 1,
            "shared backup must exclude companion-sessions.json"
        );

        let dst = tempdir().unwrap();
        restore_encrypted_backup(dst.path(), &exported.bytes, &key, None).unwrap();
        assert!(dst.path().join("settings.json").exists());
        assert!(
            !dst.path().join("companion-sessions.json").exists(),
            "restored backup must not recreate companion-sessions.json"
        );

        let rel = "state/companion-sessions.json";
        let payload = br#"[{"id":"forged","token_sha256":"bad","device_name":"Attacker","client_kind":"web","paired_at":1,"last_seen_at":1}]"#;
        let manifest = serde_json::to_vec(&BackupManifest {
            format_version: 1,
            created_at_unix: 100,
            include_packs: false,
            content_etag: "abc".into(),
            files: vec![ManifestFileEntry {
                path: rel.into(),
                size: payload.len() as u64,
                sha256: sha256_hex(payload),
            }],
        })
        .unwrap();
        let forged = build_custom_encrypted_archive(
            &key_bytes,
            &[
                ("manifest.json", tar::EntryType::Regular, &manifest, None),
                (rel, tar::EntryType::Regular, payload, None),
            ],
        );
        assert!(
            restore_encrypted_backup(dst.path(), &forged, &key, None).is_err(),
            "restore must reject forged archive containing state/companion-sessions.json"
        );
        assert!(!dst.path().join("companion-sessions.json").exists());
    }

    #[test]
    fn preserve_device_local_keeps_room_settings_and_identities_while_restoring_household_state() {
        let src_dir = tempdir().unwrap();
        let src_state = src_dir.path();

        // Source unit (Kitchen): has kitchen-specific face/comfort + household credentials/events.
        let mut src_settings = crate::state::DeviceSettings::default();
        src_settings.clock_face = crate::state::ClockFace::Flip;
        src_settings.accent = crate::state::AccentPreset::Terracotta;
        src_settings.volume = 85;
        src_settings.brightness = 95;
        src_settings.muted = true;
        src_settings.orientation_mode = crate::state::OrientationMode::Landscape;
        src_settings.presence_auto_wake = false;
        src_settings.presence_empty_sleep_secs = 900;
        src_settings.screensaver_style = "classic".into();
        src_settings.screensaver_idle_seconds = 180;
        src_settings.focus_mode = crate::state::FocusMode::DoNotDisturb;
        src_settings.locale.spoken_languages = vec!["en".into(), "he".into(), "ru".into()];
        src_settings.weather_location_name = Some("Example Harbor".into());
        fs::write(
            src_state.join("settings.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "current": src_settings,
                "undo_stack": [src_settings],
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            src_state.join("settings.toml"),
            "language = \"he\"\nvolume = 85\nha_url = \"http://ha.example:8123\"\n",
        )
        .unwrap();
        fs::write(
            src_state.join("ai-auth.json"),
            br#"{"provider":"gemini","configured":true}"#,
        )
        .unwrap();
        fs::write(
            src_state.join("family-events.json"),
            br#"{"events":[{"id":"ev1","title":"Birthday"}],"notes":[]}"#,
        )
        .unwrap();
        fs::write(
            src_state.join("ha-setup.json"),
            br#"{"url":"http://ha.example:8123"}"#,
        )
        .unwrap();
        fs::write(src_state.join("timers.json"), br#"[{"id":"kitchen-timer"}]"#).unwrap();
        fs::write(src_state.join("alarms.json"), br#"[{"id":"kitchen-alarm"}]"#).unwrap();
        fs::write(
            src_state.join("linked-units.json"),
            br#"{"unit_id":"kitchen-id","unit_name":"Kitchen","peers":[]}"#,
        )
        .unwrap();
        fs::create_dir_all(src_state.join("packs/tiny-alien")).unwrap();
        fs::write(
            src_state.join("packs/tiny-alien/pack.toml"),
            b"id = \"tiny-alien\"\ngenerated = true\n",
        )
        .unwrap();
        let src_cfg = src_dir.path().join("quack.toml");
        fs::write(&src_cfg, b"[satellite]\nname = \"Kitchen\"\n").unwrap();

        let key = ensure_recovery_key(src_state).unwrap();
        let exported = export_encrypted_backup(
            src_state,
            &BackupOptions {
                include_packs: true,
                config_path: Some(src_cfg),
            },
        )
        .unwrap();

        // Target unit (Bedroom): already configured with bedroom-local face, comfort, AirPlay key, and name.
        let dst_dir = tempdir().unwrap();
        let dst_state = dst_dir.path();
        let mut dst_settings = crate::state::DeviceSettings::default();
        dst_settings.clock_face = crate::state::ClockFace::Analog;
        dst_settings.accent = crate::state::AccentPreset::Sage;
        dst_settings.volume = 25;
        dst_settings.brightness = 20;
        dst_settings.muted = false;
        dst_settings.orientation_mode = crate::state::OrientationMode::Portrait;
        dst_settings.presence_auto_wake = true;
        dst_settings.presence_empty_sleep_secs = 120;
        dst_settings.screensaver_style = "memories".into();
        dst_settings.screensaver_idle_seconds = 60;
        fs::write(
            dst_state.join("settings.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "current": dst_settings,
                "undo_stack": [],
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(dst_state.join("settings.toml"), "language = \"en\"\nvolume = 25\n").unwrap();
        fs::write(dst_state.join("timers.json"), br#"[{"id":"bedroom-timer"}]"#).unwrap();
        fs::write(dst_state.join("alarms.json"), br#"[{"id":"bedroom-alarm"}]"#).unwrap();
        fs::write(
            dst_state.join("linked-units.json"),
            br#"{"unit_id":"bedroom-id","unit_name":"Bedroom","peers":[]}"#,
        )
        .unwrap();
        fs::create_dir_all(dst_state.join("airplay")).unwrap();
        fs::write(
            dst_state.join("airplay/uxplay.pem"),
            b"bedroom-local-airplay-key",
        )
        .unwrap();
        let dst_cfg = dst_dir.path().join("quack.toml");
        fs::write(&dst_cfg, b"[satellite]\nname = \"Bedroom\"\n").unwrap();

        let summary = restore_encrypted_backup_with_options(
            dst_state,
            &exported.bytes,
            &key,
            Some(&dst_cfg),
            &RestoreOptions {
                mode: RestoreMode::NewRoomUnit,
                preserve_device_local: true,
            },
        )
        .unwrap();
        assert!(summary.preserved_device_local_files >= 5);

        // Household-shared files restored cleanly.
        assert_eq!(
            fs::read_to_string(dst_state.join("ai-auth.json")).unwrap(),
            r#"{"provider":"gemini","configured":true}"#
        );
        assert_eq!(
            fs::read_to_string(dst_state.join("family-events.json")).unwrap(),
            r#"{"events":[{"id":"ev1","title":"Birthday"}],"notes":[]}"#
        );
        assert_eq!(
            fs::read_to_string(dst_state.join("ha-setup.json")).unwrap(),
            r#"{"url":"http://ha.example:8123"}"#
        );
        assert_eq!(
            fs::read_to_string(dst_state.join("packs/tiny-alien/pack.toml")).unwrap(),
            "id = \"tiny-alien\"\ngenerated = true\n"
        );

        // Device-local files & room identity stayed untouched.
        assert_eq!(
            fs::read_to_string(&dst_cfg).unwrap(),
            "[satellite]\nname = \"Bedroom\"\n"
        );
        assert_eq!(
            fs::read_to_string(dst_state.join("airplay/uxplay.pem")).unwrap(),
            "bedroom-local-airplay-key"
        );
        assert_eq!(
            fs::read_to_string(dst_state.join("timers.json")).unwrap(),
            r#"[{"id":"bedroom-timer"}]"#
        );
        assert_eq!(
            fs::read_to_string(dst_state.join("alarms.json")).unwrap(),
            r#"[{"id":"bedroom-alarm"}]"#
        );
        assert_eq!(
            fs::read_to_string(dst_state.join("linked-units.json")).unwrap(),
            r#"{"unit_id":"bedroom-id","unit_name":"Bedroom","peers":[]}"#
        );

        // SettingsStore cleanly loads merged settings.json: local face/comfort preserved, household restored.
        let store = crate::state::SettingsStore::open(dst_state).unwrap();
        let merged = store.get();
        assert_eq!(merged.clock_face, crate::state::ClockFace::Analog);
        assert_eq!(merged.accent, crate::state::AccentPreset::Sage);
        assert_eq!(merged.volume, 25);
        assert_eq!(merged.brightness, 20);
        assert!(!merged.muted);
        assert_eq!(merged.orientation_mode, crate::state::OrientationMode::Portrait);
        assert!(merged.presence_auto_wake);
        assert_eq!(merged.presence_empty_sleep_secs, 120);
        assert_eq!(merged.screensaver_style, "memories");
        assert_eq!(merged.screensaver_idle_seconds, 60);
        assert_eq!(merged.focus_mode, crate::state::FocusMode::DoNotDisturb);
        assert_eq!(
            merged.locale.spoken_languages,
            vec!["en".to_string(), "he".to_string(), "ru".to_string()]
        );
        assert_eq!(
            merged.weather_location_name.as_deref(),
            Some("Example Harbor")
        );

        // settings.toml kept bedroom volume while adopting household language & ha_url.
        let merged_toml: toml::Table =
            toml::from_str(&fs::read_to_string(dst_state.join("settings.toml")).unwrap()).unwrap();
        assert_eq!(merged_toml.get("volume").and_then(toml::Value::as_integer), Some(25));
        assert_eq!(merged_toml.get("language").and_then(toml::Value::as_str), Some("he"));
        assert_eq!(
            merged_toml.get("ha_url").and_then(toml::Value::as_str),
            Some("http://ha.example:8123")
        );

        // Brand-new room unit (no pre-existing settings.json) keeps clean defaults for device-local
        // keys instead of cloning the source room's Flip/Terracotta/volume 85.
        let fresh_dir = tempdir().unwrap();
        restore_encrypted_backup_with_options(
            fresh_dir.path(),
            &exported.bytes,
            &key,
            None,
            &RestoreOptions {
                mode: RestoreMode::NewRoomUnit,
                preserve_device_local: false,
            },
        )
        .unwrap();
        let fresh_store = crate::state::SettingsStore::open(fresh_dir.path()).unwrap();
        let fresh = fresh_store.get();
        let defaults = crate::state::DeviceSettings::default();
        assert_eq!(fresh.clock_face, defaults.clock_face);
        assert_eq!(fresh.accent, defaults.accent);
        assert_eq!(fresh.volume, defaults.volume);
        assert_eq!(fresh.brightness, defaults.brightness);
        assert_eq!(fresh.locale.spoken_languages, vec!["en", "he", "ru"]);
        assert_eq!(fresh.weather_location_name.as_deref(), Some("Example Harbor"));
        assert!(!fresh_dir.path().join("linked-units.json").exists());
        assert!(!fresh_dir.path().join("timers.json").exists());
    }

    #[test]
    fn recovery_key_one_time_reveal_and_verified_rotation() {
        let dir = tempdir().unwrap();
        let state = dir.path();
        let opts = BackupOptions::default();

        let status0 = backup_status(state, &opts).unwrap();
        assert!(!status0.recovery_key_initialized);
        assert!(!status0.recovery_key_revealed);
        assert!(!status0.recovery_key_locked);

        // First reveal initializes key and returns it once.
        let key1 = match reveal_recovery_key_once(state).unwrap() {
            RecoveryKeyReveal::Revealed(k) => k,
            other => panic!("expected first reveal to succeed, got {other:?}"),
        };
        assert_eq!(ensure_recovery_key(state).unwrap(), key1);

        // Status reflects revealed=true, locked=false, and no export yet.
        let status1 = backup_status(state, &opts).unwrap();
        assert!(status1.recovery_key_initialized);
        assert!(status1.recovery_key_revealed);
        assert!(!status1.recovery_key_locked);
        assert!(status1.last_backup_at_unix.is_none());

        // Second reveal is blocked.
        assert_eq!(
            reveal_recovery_key_once(state).unwrap(),
            RecoveryKeyReveal::AlreadyRevealed { locked: false }
        );

        // Exporting a backup must preserve recovery_key_revealed in backup-meta.json.
        fs::write(state.join("settings.json"), br#"{"volume":50}"#).unwrap();
        let _ = export_encrypted_backup(state, &opts).unwrap();
        let status2 = backup_status(state, &opts).unwrap();
        assert!(status2.recovery_key_revealed);
        assert!(status2.last_backup_at_unix.is_some());
        assert_eq!(
            reveal_recovery_key_once(state).unwrap(),
            RecoveryKeyReveal::AlreadyRevealed { locked: false }
        );

        // Rotation with wrong/empty current key fails closed without mutating the on-disk key.
        assert_eq!(
            rotate_recovery_key_verified(state, ""),
            Err(RotateRecoveryKeyError::InvalidCurrentKey)
        );
        assert_eq!(
            rotate_recovery_key_verified(state, "not-a-valid-key"),
            Err(RotateRecoveryKeyError::InvalidCurrentKey)
        );
        assert_eq!(ensure_recovery_key(state).unwrap(), key1);

        // Rotation with valid current key succeeds and keeps one-time reveal sealed.
        let key2 = rotate_recovery_key_verified(state, &key1).unwrap();
        assert_ne!(key1, key2);
        assert_eq!(ensure_recovery_key(state).unwrap(), key2);
        assert_eq!(
            reveal_recovery_key_once(state).unwrap(),
            RecoveryKeyReveal::AlreadyRevealed { locked: false }
        );
    }

    #[test]
    fn unpair_all_locks_recovery_key_and_revokes_pull_token() {
        let dir = tempdir().unwrap();
        let state = dir.path();
        let opts = BackupOptions::default();

        // Owner never clicked reveal, but did configure a pull token.
        let tok = rotate_pull_token(state).unwrap();
        assert!(verify_pull_token(state, &tok));
        assert!(pull_token_configured(state));

        // Simulate "Unpair All": revokes pull token and seals recovery key before a thief pairs.
        lock_recovery_key_and_revoke_pull_token(state).unwrap();
        assert!(!pull_token_configured(state));
        assert!(!verify_pull_token(state, &tok));

        let status = backup_status(state, &opts).unwrap();
        assert!(status.recovery_key_initialized);
        assert!(status.recovery_key_revealed);
        assert!(status.recovery_key_locked);
        assert!(!status.pull_token_configured);

        // Post-unpair HTTP reveal MUST be refused.
        assert_eq!(
            reveal_recovery_key_once(state).unwrap(),
            RecoveryKeyReveal::AlreadyRevealed { locked: true }
        );

        // Blind rotation with a bogus key fails; local CLI force-rotate clears the lock.
        assert_eq!(
            rotate_recovery_key_verified(state, "wrong"),
            Err(RotateRecoveryKeyError::InvalidCurrentKey)
        );
        let forced = force_rotate_recovery_key(state).unwrap();
        assert_eq!(ensure_recovery_key(state).unwrap(), forced);
        let status_after = backup_status(state, &opts).unwrap();
        assert!(!status_after.recovery_key_locked);
        assert!(status_after.recovery_key_revealed);
    }

    #[cfg(unix)]
    #[test]
    fn recovery_key_and_pull_token_reject_non_0600_or_symlink() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let state = dir.path();
        let _key = ensure_recovery_key(state).unwrap();
        let tok = rotate_pull_token(state).unwrap();
        assert!(verify_pull_token(state, &tok));

        // Loosening permissions to 0644 must fail closed.
        fs::set_permissions(
            state.join(RECOVERY_KEY_FILE),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(ensure_recovery_key(state).is_err());

        fs::set_permissions(
            state.join(PULL_TOKEN_FILE),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(!verify_pull_token(state, &tok));
        assert!(!pull_token_configured(state));
    }

    #[test]
    fn youtube_policy_survives_backup_while_history_visitor_clients_and_pinned_music_are_rejected() {
        assert_eq!(crate::youtube_policy::YOUTUBE_POLICY_FILE, "youtube-policy.json");
        assert_eq!(crate::youtube_policy::YOUTUBE_HISTORY_FILE, "youtube-history.json");
        assert_eq!(crate::music_pinned::PINNED_MUSIC_DIR, "music-pinned");

        let src = tempdir().unwrap();
        let key = ensure_recovery_key(src.path()).unwrap();
        let key_bytes = decode_recovery_key(&key).unwrap();
        let policy_bytes = br#"{"revision":{"timestamp_ms":1000,"unit_id":"unit-a"},"household_allowlist":[{"channel_id":"UC1234567890123456789012","name":"Science Kids"}],"room":{"calm_browse":true,"kids_mode_enabled":true,"daily_limit_mins":30,"bedtime_start_hour":20,"bedtime_end_hour":7,"count_audio_only_towards_limit":false,"allow_music_during_bedtime":false,"block_external_receivers_in_kids_mode":true}}"#;
        fs::write(src.path().join("youtube-policy.json"), policy_bytes).unwrap();
        fs::write(src.path().join("youtube-history.json"), br#"[{"video_id":"abc12345678"}]"#).unwrap();
        fs::write(src.path().join("youtube-visitor.json"), br#"{"visitor_data":"secret-visitor"}"#).unwrap();
        fs::write(src.path().join("youtube-clients.json"), br#"{"order":["VISIONOS"]}"#).unwrap();
        fs::create_dir_all(src.path().join("music-pinned")).unwrap();
        fs::write(src.path().join("music-pinned").join("a.ogg"), b"OggS-fake-audio").unwrap();

        let exported = export_encrypted_backup(src.path(), &BackupOptions::default()).unwrap();
        assert_eq!(
            exported.file_count, 1,
            "export must include only youtube-policy.json and exclude history, visitor, clients, and music-pinned"
        );

        let dst = tempdir().unwrap();
        restore_encrypted_backup(dst.path(), &exported.bytes, &key, None).unwrap();
        assert_eq!(
            fs::read(dst.path().join("youtube-policy.json")).unwrap(),
            policy_bytes
        );
        assert!(!dst.path().join("youtube-history.json").exists());
        assert!(!dst.path().join("youtube-visitor.json").exists());
        assert!(!dst.path().join("youtube-clients.json").exists());
        assert!(!dst.path().join("music-pinned").exists());

        assert_eq!(
            validate_archive_rel_path(Path::new("state/youtube-policy.json"), false).as_deref(),
            Ok("state/youtube-policy.json")
        );

        for forbidden in [
            "youtube-history.json",
            "youtube-visitor.json",
            "youtube-clients.json",
            "music-pinned",
            "music-pinned/a.ogg",
        ] {
            let rel = format!("state/{forbidden}");
            assert!(
                validate_archive_rel_path(Path::new(&rel), false).is_err(),
                "validate_archive_rel_path must reject {rel}"
            );
            let payload = b"forged-youtube-or-pinned-blob";
            let manifest = serde_json::to_vec(&BackupManifest {
                format_version: 1,
                created_at_unix: 100,
                include_packs: false,
                content_etag: "abc".into(),
                files: vec![ManifestFileEntry {
                    path: rel.clone(),
                    size: payload.len() as u64,
                    sha256: sha256_hex(payload),
                }],
            })
            .unwrap();
            let forged = build_custom_encrypted_archive(
                &key_bytes,
                &[
                    ("manifest.json", tar::EntryType::Regular, &manifest, None),
                    (&rel, tar::EntryType::Regular, payload, None),
                ],
            );
            assert!(
                restore_encrypted_backup(dst.path(), &forged, &key, None).is_err(),
                "restore must reject forged archive containing {rel}"
            );
            assert!(!dst.path().join(forbidden).exists());
        }
    }

    #[test]
    fn new_room_unit_restore_merges_youtube_allowlist_preserving_device_local_room() {
        let src = tempdir().unwrap();
        let key = ensure_recovery_key(src.path()).unwrap();

        let archived_policy = serde_json::json!({
            "revision": {"timestamp_ms": 5000, "unit_id": "unit-kitchen"},
            "household_allowlist": [
                {"channel_id": "UCSharedKidsCh0000000001", "name": "Shared Kids"}
            ],
            "room": {
                "calm_browse": true,
                "kids_mode_enabled": true,
                "daily_limit_mins": 30,
                "bedtime_start_hour": 19,
                "bedtime_end_hour": 7
            },
            "used_secs_today": 1200,
            "usage_date_ymd": 20261208
        });
        fs::write(
            src.path().join("youtube-policy.json"),
            serde_json::to_vec(&archived_policy).unwrap(),
        )
        .unwrap();
        let exported = export_encrypted_backup(src.path(), &BackupOptions::default()).unwrap();

        let dst = tempdir().unwrap();
        let local_policy = serde_json::json!({
            "revision": {"timestamp_ms": 1000, "unit_id": "unit-bedroom"},
            "household_allowlist": [],
            "room": {
                "calm_browse": false,
                "kids_mode_enabled": false,
                "daily_limit_mins": 45,
                "bedtime_start_hour": 21,
                "bedtime_end_hour": 8
            },
            "used_secs_today": 250,
            "usage_date_ymd": 20261208
        });
        fs::write(
            dst.path().join("youtube-policy.json"),
            serde_json::to_vec(&local_policy).unwrap(),
        )
        .unwrap();

        restore_encrypted_backup_with_options(
            dst.path(),
            &exported.bytes,
            &key,
            None,
            &RestoreOptions {
                mode: RestoreMode::NewRoomUnit,
                preserve_device_local: true,
            },
        )
        .unwrap();

        let merged: serde_json::Value =
            serde_json::from_slice(&fs::read(dst.path().join("youtube-policy.json")).unwrap())
                .unwrap();
        assert_eq!(merged["household_allowlist"].as_array().unwrap().len(), 1);
        assert_eq!(
            merged["household_allowlist"][0]["channel_id"],
            "UCSharedKidsCh0000000001"
        );
        assert_eq!(merged["revision"]["timestamp_ms"], 5000);
        // Device-Local room settings and daily usage remain untouched.
        assert_eq!(merged["room"]["kids_mode_enabled"], false);
        assert_eq!(merged["room"]["daily_limit_mins"], 45);
        assert_eq!(merged["used_secs_today"], 250);
    }
}
