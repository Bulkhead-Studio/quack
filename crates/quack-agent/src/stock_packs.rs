// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Verified, idempotent sync for the decoupled Project Quack stock Sound Pack library.
//!
//! Stock Sound Packs ship as a separate immutable plain `.tar` GitHub Release asset
//! (`sound-packs-<ver>`) rather than bloating the core ARM64 binary bundle or Git repo.
//! On first install (or stock library upgrades), `quack-sound-packs.service` invokes
//! `quackctl packs sync-stock`, which:
//!
//! 1. Short-circuits in `<1 ms` with zero network I/O when `.stock-packs-sync.json`
//!    already matches the target `(version, sha256)` and at least one valid pack exists.
//! 2. Streams the HTTPS release tarball (or reads a local `--file` archive) into a
//!    temporary file while computing streaming SHA-256 and enforcing strict size bounds.
//! 3. Verifies the SHA-256 digest in constant time **before** extracting a single byte.
//! 4. Extracts into a sibling staging directory, strictly rejecting symlinks, hardlinks,
//!    device/FIFO nodes, `..` traversal, absolute/Windows/NUL paths, and hidden dotfiles.
//! 5. Atomically installs each pack into `<packs_dir>/<pack_id>`, **never** overwriting
//!    user-generated packs (`generated = true` in `pack.toml`).

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::backup::write_file_atomic_durable;
use crate::security::{HttpSchemePolicy, SsrfPolicy, constant_time_eq_str, validate_parsed_ssrf_url};
use crate::state::SoundPackTomlManifest;

/// Pinned stock Sound Pack library release version.
pub const STOCK_PACKS_VERSION: &str = "v2.5";

/// Immutable GitHub Release download URL for the plain uncompressed stock packs `.tar`.
pub const STOCK_PACKS_RELEASE_URL: &str =
    "https://github.com/Guydada/quack/releases/download/sound-packs-v2.5/quack-sound-packs-v2.5.tar";

/// Exact lowercase SHA-256 hex digest of `quack-sound-packs-v2.5.tar` (282 packs, 156,979,200 bytes).
pub const STOCK_PACKS_SHA256: &str =
    "21df9799eb6369e7bb5f000362a90a5d0e30b972d2854fc44106c84755c154db";

/// Stamp file written atomically inside `<packs_dir>` once stock packs are synced or stamped.
pub const STOCK_PACKS_STAMP_FILE: &str = ".stock-packs-sync.json";

/// Hard upper bound on downloaded and total extracted stock archive bytes (512 MiB).
pub const MAX_STOCK_PACKS_TAR_BYTES: u64 = 512 * 1024 * 1024;

/// Hard upper bound on any single extracted file inside the stock packs archive (16 MiB).
pub const MAX_ENTRY_BYTES: u64 = 16 * 1024 * 1024;

/// Default on-device Sound Packs directory.
pub const DEFAULT_STOCK_PACKS_DIR: &str = "/var/lib/quack/packs";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CHUNK_READ_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_REDIRECTS: usize = 5;
const USER_AGENT: &str = concat!("quackctl/", env!("CARGO_PKG_VERSION"));

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Configuration for [`sync_stock_packs`].
#[derive(Debug, Clone)]
pub struct StockPacksSyncConfig {
    pub packs_dir: PathBuf,
    pub version: String,
    pub url: String,
    pub sha256: String,
    pub local_tar: Option<PathBuf>,
    pub force: bool,
    pub allow_http_for_tests: bool,
}

impl StockPacksSyncConfig {
    /// Construct the default production sync config targeting `packs_dir`.
    pub fn default_for(packs_dir: PathBuf) -> Self {
        Self {
            packs_dir,
            version: STOCK_PACKS_VERSION.to_string(),
            url: STOCK_PACKS_RELEASE_URL.to_string(),
            sha256: STOCK_PACKS_SHA256.to_string(),
            local_tar: None,
            force: false,
            allow_http_for_tests: false,
        }
    }
}

/// Structured outcome returned by [`sync_stock_packs`] and [`stamp_local_stock_packs`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StockPacksSyncReport {
    /// `"already_synced"`, `"synced"`, or `"stamped"`.
    pub status: String,
    pub version: String,
    pub sha256: String,
    pub installed_packs: usize,
    pub updated_packs: usize,
    pub skipped_user_generated: usize,
    pub skipped_existing: usize,
    pub bytes_verified: u64,
}

/// Persistent stamp stored at `<packs_dir>/.stock-packs-sync.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StockPacksStamp {
    pub version: String,
    pub sha256: String,
    pub source: String,
    pub synced_at_unix: u64,
    pub pack_count: usize,
}

/// RAII cleanup guard ensuring temporary download/staging artifacts are removed on every exit path.
struct CleanupGuard {
    paths: Vec<PathBuf>,
}

impl CleanupGuard {
    fn new() -> Self {
        Self { paths: Vec::new() }
    }

    fn track(&mut self, path: PathBuf) {
        self.paths.push(path);
    }
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        for p in self.paths.iter().rev() {
            if let Ok(meta) = fs::symlink_metadata(p) {
                if meta.is_dir() {
                    let _ = fs::remove_dir_all(p);
                } else {
                    let _ = fs::remove_file(p);
                }
            }
        }
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn next_temp_tag() -> String {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}-{seq}", std::process::id())
}

fn normalize_sha256(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid expected sha256 digest (expected 64 hex chars, got len {})",
            trimmed.len()
        ));
    }
    Ok(trimmed)
}

fn validate_version(version: &str) -> Result<String, String> {
    let v = version.trim();
    if v.is_empty()
        || v.len() > 64
        || !v
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
    {
        return Err(format!("invalid stock packs version '{version}'"));
    }
    Ok(v.to_string())
}

fn is_valid_pack_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn format_digest_hex(digest: &[u8]) -> String {
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn ensure_real_packs_dir(packs_dir: &Path) -> Result<(), String> {
    if packs_dir.exists() {
        let meta = fs::symlink_metadata(packs_dir)
            .map_err(|e| format!("stat packs_dir {}: {e}", packs_dir.display()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "packs_dir {} must be a real directory (not a symlink or file)",
                packs_dir.display()
            ));
        }
    } else {
        fs::create_dir_all(packs_dir)
            .map_err(|e| format!("create packs_dir {}: {e}", packs_dir.display()))?;
    }
    Ok(())
}

fn read_stamp(packs_dir: &Path) -> Option<StockPacksStamp> {
    let path = packs_dir.join(STOCK_PACKS_STAMP_FILE);
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<StockPacksStamp>(&raw).ok()
}

fn write_stamp(packs_dir: &Path, stamp: &StockPacksStamp) -> Result<(), String> {
    let path = packs_dir.join(STOCK_PACKS_STAMP_FILE);
    let mut bytes =
        serde_json::to_vec_pretty(stamp).map_err(|e| format!("serialize stock stamp: {e}"))?;
    bytes.push(b'\n');
    write_file_atomic_durable(&path, &bytes, 0o644)
        .map_err(|e| format!("write stock stamp {}: {e}", path.display()))
}

/// Inspect `<pack_dir>/pack.toml` and return `Ok(true)` if it is a user-generated pack
/// (`generated = true`), `Ok(false)` if it is a stock/non-generated pack, or `Err` if unreadable.
fn is_pack_user_generated(pack_dir: &Path) -> bool {
    let toml_path = pack_dir.join("pack.toml");
    let Ok(meta) = fs::symlink_metadata(&toml_path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let Ok(raw) = fs::read_to_string(&toml_path) else {
        return false;
    };
    if let Ok(manifest) = toml::from_str::<SoundPackTomlManifest>(&raw) {
        return manifest.generated;
    }
    // Fallback raw TOML check in case a future user-generated pack contains newer schema fields.
    toml::from_str::<toml::Value>(&raw)
        .ok()
        .and_then(|v| v.get("generated").and_then(toml::Value::as_bool))
        .unwrap_or(false)
}

#[derive(Debug, Default)]
struct DiskPackStats {
    total: usize,
    stock: usize,
    user_generated: usize,
}

fn scan_disk_packs(packs_dir: &Path) -> DiskPackStats {
    let mut stats = DiskPackStats::default();
    let Ok(entries) = fs::read_dir(packs_dir) else {
        return stats;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_s) = name.to_str() else {
            continue;
        };
        if !is_valid_pack_id(name_s) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        let pack_toml = path.join("pack.toml");
        if fs::symlink_metadata(&pack_toml)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false)
        {
            stats.total += 1;
            if is_pack_user_generated(&path) {
                stats.user_generated += 1;
            } else {
                stats.stock += 1;
            }
        }
    }
    stats
}

fn ssrf_policy(allow_http_for_tests: bool) -> SsrfPolicy {
    SsrfPolicy {
        scheme: if allow_http_for_tests {
            HttpSchemePolicy::HttpAndHttps
        } else {
            HttpSchemePolicy::HttpsOnly
        },
        allow_loopback: allow_http_for_tests,
        allow_private_lan: false,
        allow_cgnat: false,
        allow_query_or_fragment: true,
        block_local_tld: !allow_http_for_tests,
        block_internal_tld: !allow_http_for_tests,
        block_env_placeholders: true,
    }
}

fn validate_download_url(url_str: &str, allow_http_for_tests: bool) -> Result<reqwest::Url, String> {
    let parsed = reqwest::Url::parse(url_str)
        .map_err(|e| format!("invalid stock packs download URL '{url_str}': {e}"))?;
    if !allow_http_for_tests && parsed.scheme() != "https" {
        return Err(format!(
            "refusing non-HTTPS stock packs URL '{}': HTTPS is required",
            parsed.scheme()
        ));
    }
    validate_parsed_ssrf_url(&parsed, ssrf_policy(allow_http_for_tests))
        .map_err(|e| format!("stock packs URL blocked by security policy: {e}"))?;
    Ok(parsed)
}

async fn download_and_hash_tar(
    url: &reqwest::Url,
    dest_path: &Path,
    allow_http_for_tests: bool,
) -> Result<(String, u64), String> {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many HTTP redirects while fetching stock sound packs");
        }
        let target = attempt.url();
        if !allow_http_for_tests && target.scheme() != "https" {
            return attempt.error("refusing redirect to non-HTTPS URL");
        }
        if let Err(err) = validate_parsed_ssrf_url(target, ssrf_policy(allow_http_for_tests)) {
            return attempt.error(format!("redirect URL blocked by security policy: {err}"));
        }
        attempt.follow()
    });

    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(policy)
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| format!("init HTTP client: {e}"))?;

    let mut resp = client
        .get(url.clone())
        .send()
        .await
        .map_err(|e| format!("download stock packs from {url}: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "download stock packs failed with HTTP {}",
            resp.status()
        ));
    }

    if let Some(len) = resp.content_length()
        && len > MAX_STOCK_PACKS_TAR_BYTES
    {
        return Err(format!(
            "stock packs archive Content-Length ({len} bytes) exceeds cap ({MAX_STOCK_PACKS_TAR_BYTES} bytes)"
        ));
    }

    let mut out = tokio::fs::File::create(dest_path)
        .await
        .map_err(|e| format!("create temp tarball {}: {e}", dest_path.display()))?;
    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;

    loop {
        let next = tokio::time::timeout(CHUNK_READ_TIMEOUT, resp.chunk())
            .await
            .map_err(|_| "timed out while streaming stock packs archive".to_string())?
            .map_err(|e| format!("stream stock packs archive: {e}"))?;
        let Some(chunk) = next else {
            break;
        };
        total_bytes = total_bytes
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| "stock packs archive byte counter overflow".to_string())?;
        if total_bytes > MAX_STOCK_PACKS_TAR_BYTES {
            return Err(format!(
                "stock packs archive exceeds maximum allowed size ({MAX_STOCK_PACKS_TAR_BYTES} bytes)"
            ));
        }
        hasher.update(&chunk);
        tokio::io::AsyncWriteExt::write_all(&mut out, &chunk)
            .await
            .map_err(|e| format!("write temp tarball {}: {e}", dest_path.display()))?;
    }

    tokio::io::AsyncWriteExt::flush(&mut out)
        .await
        .map_err(|e| format!("flush temp tarball {}: {e}", dest_path.display()))?;
    out.sync_data()
        .await
        .map_err(|e| format!("sync temp tarball {}: {e}", dest_path.display()))?;

    let digest = format_digest_hex(&hasher.finalize());
    Ok((digest, total_bytes))
}

fn hash_local_tar(path: &Path) -> Result<(String, u64), String> {
    let file = File::open(path)
        .map_err(|e| format!("open local stock packs tar {}: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("stat local stock packs tar {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "local stock packs tar {} is not a regular file",
            path.display()
        ));
    }
    if meta.len() > MAX_STOCK_PACKS_TAR_BYTES {
        return Err(format!(
            "local stock packs tar ({} bytes) exceeds maximum allowed size ({MAX_STOCK_PACKS_TAR_BYTES} bytes)",
            meta.len()
        ));
    }
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total_bytes: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("read local stock packs tar {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        total_bytes = total_bytes
            .checked_add(n as u64)
            .ok_or_else(|| "stock packs archive byte counter overflow".to_string())?;
        if total_bytes > MAX_STOCK_PACKS_TAR_BYTES {
            return Err(format!(
                "local stock packs tar exceeds maximum allowed size ({MAX_STOCK_PACKS_TAR_BYTES} bytes)"
            ));
        }
        hasher.update(&buf[..n]);
    }
    Ok((format_digest_hex(&hasher.finalize()), total_bytes))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ValidatedArchiveTarget {
    SkipWrapperDir,
    AttributionFile,
    PackEntry { pack_id: String, rel_path: PathBuf },
}

fn validate_tar_entry_path(
    raw_bytes: &[u8],
    is_dir: bool,
) -> Result<ValidatedArchiveTarget, String> {
    if raw_bytes.is_empty() {
        return Err("tar archive contains empty entry path".into());
    }
    if raw_bytes.contains(&0) {
        return Err("tar archive contains NUL byte in entry path".into());
    }
    let raw = std::str::from_utf8(raw_bytes)
        .map_err(|_| "tar archive contains non-UTF-8 entry path".to_string())?;
    if raw.starts_with('/') || raw.contains('\\') {
        return Err(format!("tar archive contains unsafe path '{raw}'"));
    }

    let trimmed = if is_dir {
        raw.strip_suffix('/').unwrap_or(raw)
    } else {
        raw
    };
    if trimmed.is_empty() {
        return Err(format!("tar archive contains empty/root path '{raw}'"));
    }

    let parts: Vec<&str> = trimmed.split('/').collect();
    for part in &parts {
        if part.is_empty()
            || *part == "."
            || *part == ".."
            || part.starts_with('.')
            || part.contains(':')
        {
            return Err(format!(
                "tar archive contains forbidden path component '{part}' in '{raw}'"
            ));
        }
    }

    let effective: &[&str] = if parts[0].starts_with("quack-sound-packs-") {
        if !parts[0]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
        {
            return Err(format!(
                "tar archive contains unsafe leading wrapper dir '{}'",
                parts[0]
            ));
        }
        if parts.len() == 1 {
            if is_dir {
                return Ok(ValidatedArchiveTarget::SkipWrapperDir);
            }
            return Err(format!(
                "tar archive contains unexpected top-level file '{raw}'"
            ));
        }
        &parts[1..]
    } else {
        &parts[..]
    };

    if effective.len() == 1 && effective[0] == "ATTRIBUTION.md" {
        if is_dir {
            return Err("tar archive has directory named ATTRIBUTION.md".into());
        }
        return Ok(ValidatedArchiveTarget::AttributionFile);
    }

    let pack_id = effective[0];
    if !is_valid_pack_id(pack_id) {
        return Err(format!(
            "tar archive contains invalid pack id '{pack_id}' in '{raw}' (must match [a-z0-9_-]{{1,64}})"
        ));
    }

    let mut rel_path = PathBuf::new();
    for segment in effective {
        rel_path.push(segment);
    }

    Ok(ValidatedArchiveTarget::PackEntry {
        pack_id: pack_id.to_string(),
        rel_path,
    })
}

fn ensure_no_symlink_components(base: &Path, rel: &Path) -> Result<(), String> {
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            return Err(format!(
                "refusing symlink encountered during extraction: {}",
                cur.display()
            ));
        }
    }
    Ok(())
}

fn set_mode_unix(path: &Path, mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("chmod {:o} {}: {e}", mode, path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

fn extract_tar_to_staging(tar_path: &Path, staging_dir: &Path) -> Result<(BTreeSet<String>, bool), String> {
    fs::create_dir_all(staging_dir)
        .map_err(|e| format!("create staging dir {}: {e}", staging_dir.display()))?;
    set_mode_unix(staging_dir, 0o755)?;

    let file = File::open(tar_path)
        .map_err(|e| format!("open verified tar {}: {e}", tar_path.display()))?;
    let mut archive = tar::Archive::new(BufReader::with_capacity(64 * 1024, file));
    archive.set_preserve_permissions(false);
    archive.set_preserve_mtime(false);
    archive.set_unpack_xattrs(false);

    let mut total_extracted: u64 = 0;
    let mut staged_pack_ids: BTreeSet<String> = BTreeSet::new();
    let mut has_attribution = false;

    let entries = archive
        .entries()
        .map_err(|e| format!("read tar entries: {e}"))?;

    for entry_res in entries {
        let entry = entry_res.map_err(|e| format!("read tar entry: {e}"))?;
        let entry_type = entry.header().entry_type();
        let is_dir = match entry_type {
            tar::EntryType::Regular => false,
            tar::EntryType::Directory => true,
            other => {
                return Err(format!(
                    "tar archive contains forbidden entry type {other:?} (only regular files and directories allowed)"
                ));
            }
        };

        let raw_bytes = entry.path_bytes();
        let target = validate_tar_entry_path(raw_bytes.as_ref(), is_dir)?;

        match target {
            ValidatedArchiveTarget::SkipWrapperDir => continue,
            ValidatedArchiveTarget::AttributionFile => {
                let declared_size = entry.size();
                if declared_size > MAX_ENTRY_BYTES {
                    return Err(format!(
                        "ATTRIBUTION.md exceeds max entry size ({declared_size} > {MAX_ENTRY_BYTES})"
                    ));
                }
                let dest = staging_dir.join("ATTRIBUTION.md");
                let written = write_bounded_entry(entry, &dest, &mut total_extracted)?;
                let _ = written;
                has_attribution = true;
            }
            ValidatedArchiveTarget::PackEntry { pack_id, rel_path } => {
                staged_pack_ids.insert(pack_id);
                let dest = staging_dir.join(&rel_path);
                if is_dir {
                    ensure_no_symlink_components(staging_dir, &rel_path)?;
                    fs::create_dir_all(&dest)
                        .map_err(|e| format!("create staged dir {}: {e}", dest.display()))?;
                    set_mode_unix(&dest, 0o755)?;
                } else {
                    let declared_size = entry.size();
                    if declared_size > MAX_ENTRY_BYTES {
                        return Err(format!(
                            "tar entry '{}' exceeds max entry size ({declared_size} > {MAX_ENTRY_BYTES})",
                            rel_path.display()
                        ));
                    }
                    if let Some(parent) = rel_path.parent()
                        && !parent.as_os_str().is_empty()
                    {
                        ensure_no_symlink_components(staging_dir, parent)?;
                        let parent_abs = staging_dir.join(parent);
                        fs::create_dir_all(&parent_abs).map_err(|e| {
                            format!("create staged parent {}: {e}", parent_abs.display())
                        })?;
                    }
                    ensure_no_symlink_components(staging_dir, &rel_path)?;
                    write_bounded_entry(entry, &dest, &mut total_extracted)?;
                }
            }
        }
    }

    Ok((staged_pack_ids, has_attribution))
}

fn write_bounded_entry<R: Read>(
    entry: tar::Entry<'_, R>,
    dest: &Path,
    total_extracted: &mut u64,
) -> Result<u64, String> {
    let mut limited = entry.take(MAX_ENTRY_BYTES + 1);
    let mut out = File::create(dest)
        .map_err(|e| format!("create staged file {}: {e}", dest.display()))?;
    let mut buf = [0u8; 32 * 1024];
    let mut written: u64 = 0;

    loop {
        let n = limited
            .read(&mut buf)
            .map_err(|e| format!("read tar entry for {}: {e}", dest.display()))?;
        if n == 0 {
            break;
        }
        written = written
            .checked_add(n as u64)
            .ok_or_else(|| "tar entry byte counter overflow".to_string())?;
        if written > MAX_ENTRY_BYTES {
            return Err(format!(
                "tar entry {} exceeded MAX_ENTRY_BYTES ({MAX_ENTRY_BYTES})",
                dest.display()
            ));
        }
        *total_extracted = total_extracted
            .checked_add(n as u64)
            .ok_or_else(|| "total extracted byte counter overflow".to_string())?;
        if *total_extracted > MAX_STOCK_PACKS_TAR_BYTES {
            return Err(format!(
                "total extracted size exceeded MAX_STOCK_PACKS_TAR_BYTES ({MAX_STOCK_PACKS_TAR_BYTES})"
            ));
        }
        out.write_all(&buf[..n])
            .map_err(|e| format!("write staged file {}: {e}", dest.display()))?;
    }

    out.flush()
        .map_err(|e| format!("flush staged file {}: {e}", dest.display()))?;
    set_mode_unix(dest, 0o644)?;
    Ok(written)
}

fn validate_staged_pack_dir(dir: &Path, pack_id: &str) -> Result<(), String> {
    let toml_path = dir.join("pack.toml");
    let meta = fs::symlink_metadata(&toml_path)
        .map_err(|_| format!("staged pack '{pack_id}' is missing pack.toml"))?;
    if !meta.file_type().is_file() {
        return Err(format!("staged pack '{pack_id}' pack.toml is not a regular file"));
    }
    let raw = fs::read_to_string(&toml_path)
        .map_err(|e| format!("read staged {pack_id}/pack.toml: {e}"))?;
    toml::from_str::<SoundPackTomlManifest>(&raw)
        .map_err(|e| format!("parse staged {pack_id}/pack.toml: {e}"))?;
    Ok(())
}

fn atomic_swap_dir(staged_src: &Path, dst: &Path, backup_path: &Path) -> Result<(), String> {
    if backup_path.exists() {
        fs::remove_dir_all(backup_path)
            .map_err(|e| format!("clean stale backup {}: {e}", backup_path.display()))?;
    }
    fs::rename(dst, backup_path)
        .map_err(|e| format!("move existing {} -> {}: {e}", dst.display(), backup_path.display()))?;
    if let Err(err) = fs::rename(staged_src, dst) {
        // Best-effort rollback so existing working pack is preserved on swap error.
        let _ = fs::rename(backup_path, dst);
        return Err(format!(
            "move staged {} -> {}: {err}",
            staged_src.display(),
            dst.display()
        ));
    }
    let _ = fs::remove_dir_all(backup_path);
    Ok(())
}

/// Synchronize the verified stock Sound Packs archive into `cfg.packs_dir`.
pub async fn sync_stock_packs(cfg: &StockPacksSyncConfig) -> Result<StockPacksSyncReport, String> {
    let version = validate_version(&cfg.version)?;
    let expected_sha256 = normalize_sha256(&cfg.sha256)?;
    ensure_real_packs_dir(&cfg.packs_dir)?;

    let existing_stamp = read_stamp(&cfg.packs_dir);
    let existing_stats = scan_disk_packs(&cfg.packs_dir);

    // 1. Fast-path idempotency: zero network or disk extraction when already synced.
    if !cfg.force
        && let Some(ref stamp) = existing_stamp
        && stamp.version == version
        && constant_time_eq_str(&stamp.sha256.to_ascii_lowercase(), &expected_sha256)
        && existing_stats.total > 0
    {
        return Ok(StockPacksSyncReport {
            status: "already_synced".to_string(),
            version,
            sha256: expected_sha256,
            installed_packs: 0,
            updated_packs: 0,
            skipped_user_generated: existing_stats.user_generated,
            skipped_existing: existing_stats.stock,
            bytes_verified: 0,
        });
    }

    let mut guard = CleanupGuard::new();
    let tag = next_temp_tag();

    // 2. Acquire archive (local file or streaming HTTPS download) and compute SHA-256.
    let (tar_path, actual_sha256, bytes_verified, source_label) = match &cfg.local_tar {
        Some(local_path) => {
            let (digest, bytes) = hash_local_tar(local_path)?;
            (local_path.clone(), digest, bytes, "local_tar")
        }
        None => {
            let parsed_url = validate_download_url(&cfg.url, cfg.allow_http_for_tests)?;
            let tmp_tar = cfg
                .packs_dir
                .join(format!(".stock-download-{tag}.tar.tmp"));
            guard.track(tmp_tar.clone());
            let (digest, bytes) =
                download_and_hash_tar(&parsed_url, &tmp_tar, cfg.allow_http_for_tests).await?;
            (tmp_tar, digest, bytes, "release")
        }
    };

    // 3. Verify SHA-256 strictly BEFORE extracting a single byte.
    if !constant_time_eq_str(&actual_sha256, &expected_sha256) {
        return Err(format!(
            "stock packs SHA-256 mismatch: expected {expected_sha256}, got {actual_sha256}"
        ));
    }

    // 4. Extract safely into sibling staging directory (same filesystem for atomic rename).
    let staging_dir = cfg.packs_dir.join(format!(".stock-staging-{tag}"));
    guard.track(staging_dir.clone());
    let (staged_pack_ids, has_attribution) = extract_tar_to_staging(&tar_path, &staging_dir)?;

    // Validate all staged packs before touching any live pack directory.
    let mut valid_staged_packs: Vec<String> = Vec::new();
    for pack_id in &staged_pack_ids {
        let pack_dir = staging_dir.join(pack_id);
        validate_staged_pack_dir(&pack_dir, pack_id)?;
        valid_staged_packs.push(pack_id.clone());
    }
    if valid_staged_packs.is_empty() {
        return Err("stock packs archive contained zero valid <pack_id>/pack.toml packs".into());
    }

    // 5. Atomically install each pack while NEVER overwriting user-generated packs.
    let same_stock_version = existing_stamp
        .as_ref()
        .is_some_and(|s| s.version == version);

    let mut installed_packs = 0usize;
    let mut updated_packs = 0usize;
    let mut skipped_user_generated = 0usize;
    let mut skipped_existing = 0usize;

    for pack_id in &valid_staged_packs {
        let staged_pack = staging_dir.join(pack_id);
        let dst = cfg.packs_dir.join(pack_id);

        if dst.exists() {
            let dst_meta = fs::symlink_metadata(&dst)
                .map_err(|e| format!("stat existing pack {}: {e}", dst.display()))?;
            if dst_meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to replace symlink pack directory {}",
                    dst.display()
                ));
            }
            if is_pack_user_generated(&dst) {
                skipped_user_generated += 1;
                continue;
            }
            if !cfg.force && same_stock_version {
                skipped_existing += 1;
                continue;
            }
            let backup_path = cfg.packs_dir.join(format!(".stock-old-{tag}-{pack_id}"));
            atomic_swap_dir(&staged_pack, &dst, &backup_path)?;
            updated_packs += 1;
        } else {
            fs::rename(&staged_pack, &dst).map_err(|e| {
                format!(
                    "install staged pack {} -> {}: {e}",
                    staged_pack.display(),
                    dst.display()
                )
            })?;
            installed_packs += 1;
        }
    }

    if has_attribution {
        let staged_attr = staging_dir.join("ATTRIBUTION.md");
        if staged_attr.is_file() {
            let dst_attr = cfg.packs_dir.join("ATTRIBUTION.md");
            fs::rename(&staged_attr, &dst_attr).map_err(|e| {
                format!(
                    "install {} -> {}: {e}",
                    staged_attr.display(),
                    dst_attr.display()
                )
            })?;
        }
    }

    let final_stats = scan_disk_packs(&cfg.packs_dir);
    let stamp = StockPacksStamp {
        version: version.clone(),
        sha256: expected_sha256.clone(),
        source: source_label.to_string(),
        synced_at_unix: unix_now_secs(),
        pack_count: final_stats.total,
    };
    write_stamp(&cfg.packs_dir, &stamp)?;

    Ok(StockPacksSyncReport {
        status: "synced".to_string(),
        version,
        sha256: expected_sha256,
        installed_packs,
        updated_packs,
        skipped_user_generated,
        skipped_existing,
        bytes_verified,
    })
}

/// Write `.stock-packs-sync.json` after an offline/local `--sound-packs-dir` install so
/// `quack-sound-packs.service` skips redundant GitHub downloads on boot and upgrades.
pub fn stamp_local_stock_packs(
    packs_dir: &Path,
    version: &str,
    sha256: &str,
    pack_count: usize,
) -> Result<StockPacksSyncReport, String> {
    let version = validate_version(version)?;
    let expected_sha256 = normalize_sha256(sha256)?;
    ensure_real_packs_dir(packs_dir)?;

    let disk_stats = scan_disk_packs(packs_dir);
    let effective_count = if pack_count > 0 {
        pack_count
    } else {
        disk_stats.total
    };

    let stamp = StockPacksStamp {
        version: version.clone(),
        sha256: expected_sha256.clone(),
        source: "local_dir".to_string(),
        synced_at_unix: unix_now_secs(),
        pack_count: effective_count,
    };
    write_stamp(packs_dir, &stamp)?;

    Ok(StockPacksSyncReport {
        status: "stamped".to_string(),
        version,
        sha256: expected_sha256,
        installed_packs: effective_count,
        updated_packs: 0,
        skipped_user_generated: disk_stats.user_generated,
        skipped_existing: 0,
        bytes_verified: 0,
    })
}

/// Return a structured JSON status summary for `<packs_dir>` and its stock sync stamp.
pub fn stock_packs_status(packs_dir: &Path) -> Value {
    let exists = packs_dir.is_dir();
    let stamp = if exists { read_stamp(packs_dir) } else { None };
    let stats = if exists {
        scan_disk_packs(packs_dir)
    } else {
        DiskPackStats::default()
    };
    let synced = stamp.as_ref().is_some_and(|s| {
        s.version == STOCK_PACKS_VERSION
            && constant_time_eq_str(&s.sha256.to_ascii_lowercase(), STOCK_PACKS_SHA256)
            && stats.total > 0
    });
    json!({
        "packs_dir": packs_dir.display().to_string(),
        "exists": exists,
        "synced": synced,
        "expected_version": STOCK_PACKS_VERSION,
        "expected_sha256": STOCK_PACKS_SHA256,
        "release_url": STOCK_PACKS_RELEASE_URL,
        "pack_count": stats.total,
        "stock_pack_count": stats.stock,
        "user_generated_pack_count": stats.user_generated,
        "has_attribution": exists && packs_dir.join("ATTRIBUTION.md").is_file(),
        "stamp": stamp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::sha256_hex;
    use tempfile::tempdir;

    fn sample_pack_toml(id: &str, generated: bool) -> String {
        format!(
            r#"schema_version = 2
canonical_id = "{id}"
generated = {generated}
thumb = "thumb.webp"

[titles]
en = "{id}"

[[photos]]
file = "photos/photo_1.webp"

[[takes]]
id = "{id}-take-1"
file = "takes/take_1.ogg"
"#
        )
    }

    fn build_tar_file(
        dest: &Path,
        entries: &[(&str, tar::EntryType, &[u8], Option<&str>)],
    ) -> String {
        let mut buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut buf);
            for (path, kind, data, link_target) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(*kind);
                header.set_mode(if *kind == tar::EntryType::Directory {
                    0o755
                } else {
                    0o644
                });
                header.set_size(if *kind == tar::EntryType::Regular {
                    data.len() as u64
                } else {
                    0
                });
                header.set_mtime(1_767_225_600);
                if let Some(target) = link_target {
                    builder
                        .append_link(&mut header, *path, *target)
                        .expect("append tar link");
                } else {
                    builder
                        .append_data(&mut header, *path, *data)
                        .expect("append tar entry");
                }
            }
            builder.finish().expect("finish tar");
        }
        fs::write(dest, &buf).expect("write tar");
        sha256_hex(&buf)
    }

    /// Construct a raw 512-byte ustar tar archive directly so hostile paths like `../escape.txt`
    /// (which `tar::Builder` refuses to emit) can be fed into our extractor as a real negative control.
    fn build_raw_hostile_tar(dest: &Path, raw_paths: &[(&str, &[u8])]) -> String {
        let mut out = Vec::new();
        for (name, data) in raw_paths {
            let mut header = [0u8; 512];
            let name_bytes = name.as_bytes();
            assert!(name_bytes.len() <= 100);
            header[..name_bytes.len()].copy_from_slice(name_bytes);
            header[100..108].copy_from_slice(b"0000644\0");
            header[108..116].copy_from_slice(b"0000000\0");
            header[116..124].copy_from_slice(b"0000000\0");
            let size_octal = format!("{:011o}\0", data.len());
            header[124..136].copy_from_slice(size_octal.as_bytes());
            header[136..148].copy_from_slice(b"15125624000\0");
            header[148..156].copy_from_slice(b"        ");
            header[156] = b'0'; // regular file
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            let cksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
            let cksum_str = format!("{cksum:06o}\0 ");
            header[148..156].copy_from_slice(cksum_str.as_bytes());

            out.extend_from_slice(&header);
            out.extend_from_slice(data);
            let rem = data.len() % 512;
            if rem != 0 {
                out.resize(out.len() + (512 - rem), 0);
            }
        }
        out.resize(out.len() + 1024, 0);
        fs::write(dest, &out).expect("write raw hostile tar");
        sha256_hex(&out)
    }

    fn make_standard_two_pack_tar(tar_path: &Path) -> String {
        let duck_toml = sample_pack_toml("duck", false);
        let lion_toml = sample_pack_toml("lion", false);
        build_tar_file(
            tar_path,
            &[
                ("ATTRIBUTION.md", tar::EntryType::Regular, b"# Attribution\n", None),
                ("duck/pack.toml", tar::EntryType::Regular, duck_toml.as_bytes(), None),
                ("duck/thumb.webp", tar::EntryType::Regular, b"webp-duck-thumb", None),
                ("duck/photos/photo_1.webp", tar::EntryType::Regular, b"webp-duck-stock", None),
                ("duck/takes/take_1.ogg", tar::EntryType::Regular, b"ogg-duck-stock", None),
                ("lion/pack.toml", tar::EntryType::Regular, lion_toml.as_bytes(), None),
                ("lion/thumb.webp", tar::EntryType::Regular, b"webp-lion-thumb", None),
                ("lion/photos/photo_1.webp", tar::EntryType::Regular, b"webp-lion-stock", None),
                ("lion/takes/take_1.ogg", tar::EntryType::Regular, b"ogg-lion-stock", None),
            ],
        )
    }

    #[tokio::test]
    async fn sync_happy_path_installs_and_is_idempotent() {
        let tmp = tempdir().unwrap();
        let tar_path = tmp.path().join("stock.tar");
        let packs_dir = tmp.path().join("packs");
        let sha = make_standard_two_pack_tar(&tar_path);

        let cfg = StockPacksSyncConfig {
            packs_dir: packs_dir.clone(),
            version: "v2.5".into(),
            url: STOCK_PACKS_RELEASE_URL.into(),
            sha256: sha.clone(),
            local_tar: Some(tar_path.clone()),
            force: false,
            allow_http_for_tests: false,
        };

        let first = sync_stock_packs(&cfg).await.expect("first sync succeeds");
        assert_eq!(first.status, "synced");
        assert_eq!(first.installed_packs, 2);
        assert_eq!(first.updated_packs, 0);
        assert_eq!(first.skipped_user_generated, 0);
        assert!(first.bytes_verified > 0);
        assert!(packs_dir.join("duck/pack.toml").is_file());
        assert!(packs_dir.join("lion/pack.toml").is_file());
        assert!(packs_dir.join("ATTRIBUTION.md").is_file());
        assert!(packs_dir.join(STOCK_PACKS_STAMP_FILE).is_file());

        // Second run with missing local_tar proves fast-path does zero tar/network I/O.
        let cfg_second = StockPacksSyncConfig {
            local_tar: Some(tmp.path().join("does-not-exist.tar")),
            ..cfg
        };
        let second = sync_stock_packs(&cfg_second)
            .await
            .expect("second sync short-circuits");
        assert_eq!(second.status, "already_synced");
        assert_eq!(second.installed_packs, 0);
        assert_eq!(second.updated_packs, 0);
        assert_eq!(second.skipped_existing, 2);
        assert_eq!(second.bytes_verified, 0);
    }

    #[tokio::test]
    async fn sync_preserves_user_generated_packs_even_under_force() {
        let tmp = tempdir().unwrap();
        let tar_path = tmp.path().join("stock.tar");
        let packs_dir = tmp.path().join("packs");
        let sha = make_standard_two_pack_tar(&tar_path);

        // Pre-populate a user-generated `duck` pack with a sentinel asset.
        let user_duck = packs_dir.join("duck");
        fs::create_dir_all(user_duck.join("photos")).unwrap();
        fs::write(user_duck.join("pack.toml"), sample_pack_toml("duck", true)).unwrap();
        fs::write(user_duck.join("photos/photo_1.webp"), b"USER-GENERATED-SENTINEL").unwrap();

        let cfg = StockPacksSyncConfig {
            packs_dir: packs_dir.clone(),
            version: "v2.5".into(),
            url: STOCK_PACKS_RELEASE_URL.into(),
            sha256: sha,
            local_tar: Some(tar_path),
            force: true,
            allow_http_for_tests: false,
        };

        let report = sync_stock_packs(&cfg).await.expect("sync succeeds");
        assert_eq!(report.status, "synced");
        assert_eq!(report.installed_packs, 1); // lion installed
        assert_eq!(report.updated_packs, 0);
        assert_eq!(report.skipped_user_generated, 1); // duck preserved!
        assert_eq!(
            fs::read(user_duck.join("photos/photo_1.webp")).unwrap(),
            b"USER-GENERATED-SENTINEL"
        );
        assert!(is_pack_user_generated(&user_duck));
        assert!(packs_dir.join("lion/pack.toml").is_file());
    }

    #[tokio::test]
    async fn negative_control_corrupted_tar_fails_sha256_before_extraction() {
        let tmp = tempdir().unwrap();
        let tar_path = tmp.path().join("stock.tar");
        let packs_dir = tmp.path().join("packs");
        let expected_sha = make_standard_two_pack_tar(&tar_path);

        // Corrupt 1 byte of the archive on disk.
        let mut bytes = fs::read(&tar_path).unwrap();
        bytes[10] ^= 0x01;
        fs::write(&tar_path, &bytes).unwrap();

        let cfg = StockPacksSyncConfig {
            packs_dir: packs_dir.clone(),
            version: "v2.5".into(),
            url: STOCK_PACKS_RELEASE_URL.into(),
            sha256: expected_sha,
            local_tar: Some(tar_path),
            force: false,
            allow_http_for_tests: false,
        };

        let err = sync_stock_packs(&cfg)
            .await
            .expect_err("1-byte corrupted tar MUST fail SHA-256 check");
        assert!(err.contains("SHA-256 mismatch"), "unexpected error: {err}");
        assert!(
            fs::read_dir(&packs_dir).unwrap().next().is_none(),
            "packs_dir must remain completely empty after SHA-256 rejection"
        );
    }

    #[tokio::test]
    async fn negative_control_symlink_entry_fails_loudly_with_zero_extracted_packs() {
        let tmp = tempdir().unwrap();
        let tar_path = tmp.path().join("symlink.tar");
        let packs_dir = tmp.path().join("packs");
        let duck_toml = sample_pack_toml("duck", false);
        let sha = build_tar_file(
            &tar_path,
            &[
                ("duck/pack.toml", tar::EntryType::Regular, duck_toml.as_bytes(), None),
                ("duck/evil_link", tar::EntryType::Symlink, &[], Some("/etc/passwd")),
            ],
        );

        let cfg = StockPacksSyncConfig {
            packs_dir: packs_dir.clone(),
            version: "v2.5".into(),
            url: STOCK_PACKS_RELEASE_URL.into(),
            sha256: sha,
            local_tar: Some(tar_path),
            force: false,
            allow_http_for_tests: false,
        };

        let err = sync_stock_packs(&cfg)
            .await
            .expect_err("tar containing symlink MUST fail loudly");
        assert!(err.contains("forbidden entry type"), "unexpected error: {err}");
        assert!(
            fs::read_dir(&packs_dir).unwrap().next().is_none(),
            "packs_dir must contain zero extracted packs or staging leftovers"
        );
    }

    #[tokio::test]
    async fn negative_control_path_traversal_fails_loudly_with_zero_extracted_files() {
        for bad_path in ["../escape.txt", "foo/../../escape.txt"] {
            let tmp = tempdir().unwrap();
            let tar_path = tmp.path().join("traversal.tar");
            let packs_dir = tmp.path().join("packs");
            let duck_toml = sample_pack_toml("duck", false);
            let sha = build_raw_hostile_tar(
                &tar_path,
                &[
                    ("duck/pack.toml", duck_toml.as_bytes()),
                    (bad_path, b"pwned"),
                ],
            );

            let cfg = StockPacksSyncConfig {
                packs_dir: packs_dir.clone(),
                version: "v2.5".into(),
                url: STOCK_PACKS_RELEASE_URL.into(),
                sha256: sha,
                local_tar: Some(tar_path),
                force: false,
                allow_http_for_tests: false,
            };

            let err = sync_stock_packs(&cfg)
                .await
                .expect_err("tar with path traversal MUST fail loudly");
            assert!(
                err.contains("forbidden path component"),
                "unexpected error for '{bad_path}': {err}"
            );
            assert!(
                !tmp.path().join("escape.txt").exists(),
                "traversal target must never be created"
            );
            assert!(
                fs::read_dir(&packs_dir).unwrap().next().is_none(),
                "packs_dir must remain empty after traversal rejection"
            );
        }
    }

    #[tokio::test]
    async fn negative_control_non_https_url_rejected_when_prod() {
        let tmp = tempdir().unwrap();
        let packs_dir = tmp.path().join("packs");

        let cfg = StockPacksSyncConfig {
            packs_dir: packs_dir.clone(),
            version: "v2.5".into(),
            url: "http://example.invalid/quack-sound-packs-v2.5.tar".into(),
            sha256: STOCK_PACKS_SHA256.into(),
            local_tar: None,
            force: false,
            allow_http_for_tests: false,
        };

        let err = sync_stock_packs(&cfg)
            .await
            .expect_err("non-HTTPS URL MUST be rejected in prod mode");
        assert!(err.contains("non-HTTPS"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn sync_supports_leading_strip_component_and_version_upgrade() {
        let tmp = tempdir().unwrap();
        let tar_v1 = tmp.path().join("v2.4.tar");
        let tar_v2 = tmp.path().join("v2.5.tar");
        let packs_dir = tmp.path().join("packs");

        let duck_toml = sample_pack_toml("duck", false);
        let sha_v1 = build_tar_file(
            &tar_v1,
            &[
                ("quack-sound-packs-v2.4/", tar::EntryType::Directory, &[], None),
                ("quack-sound-packs-v2.4/ATTRIBUTION.md", tar::EntryType::Regular, b"v2.4\n", None),
                ("quack-sound-packs-v2.4/duck/pack.toml", tar::EntryType::Regular, duck_toml.as_bytes(), None),
                ("quack-sound-packs-v2.4/duck/photos/photo_1.webp", tar::EntryType::Regular, b"old-v24", None),
            ],
        );
        let sha_v2 = build_tar_file(
            &tar_v2,
            &[
                ("ATTRIBUTION.md", tar::EntryType::Regular, b"v2.5\n", None),
                ("duck/pack.toml", tar::EntryType::Regular, duck_toml.as_bytes(), None),
                ("duck/photos/photo_1.webp", tar::EntryType::Regular, b"new-v25", None),
            ],
        );

        let r1 = sync_stock_packs(&StockPacksSyncConfig {
            packs_dir: packs_dir.clone(),
            version: "v2.4".into(),
            url: STOCK_PACKS_RELEASE_URL.into(),
            sha256: sha_v1,
            local_tar: Some(tar_v1),
            force: false,
            allow_http_for_tests: false,
        })
        .await
        .expect("v2.4 install succeeds");
        assert_eq!(r1.installed_packs, 1);
        assert_eq!(fs::read(packs_dir.join("duck/photos/photo_1.webp")).unwrap(), b"old-v24");

        // Upgrading to v2.5 atomically swaps the existing stock pack without --force.
        let r2 = sync_stock_packs(&StockPacksSyncConfig {
            packs_dir: packs_dir.clone(),
            version: "v2.5".into(),
            url: STOCK_PACKS_RELEASE_URL.into(),
            sha256: sha_v2,
            local_tar: Some(tar_v2),
            force: false,
            allow_http_for_tests: false,
        })
        .await
        .expect("v2.5 upgrade succeeds");
        assert_eq!(r2.installed_packs, 0);
        assert_eq!(r2.updated_packs, 1);
        assert_eq!(fs::read(packs_dir.join("duck/photos/photo_1.webp")).unwrap(), b"new-v25");
        assert_eq!(fs::read_to_string(packs_dir.join("ATTRIBUTION.md")).unwrap(), "v2.5\n");
    }

    #[tokio::test]
    async fn stamp_local_stock_packs_short_circuits_sync_and_reports_status() {
        let tmp = tempdir().unwrap();
        let packs_dir = tmp.path().join("packs");
        let duck_dir = packs_dir.join("duck");
        fs::create_dir_all(&duck_dir).unwrap();
        fs::write(duck_dir.join("pack.toml"), sample_pack_toml("duck", false)).unwrap();

        let stamped =
            stamp_local_stock_packs(&packs_dir, STOCK_PACKS_VERSION, STOCK_PACKS_SHA256, 1)
                .expect("stamp succeeds");
        assert_eq!(stamped.status, "stamped");
        assert_eq!(stamped.installed_packs, 1);

        let status = stock_packs_status(&packs_dir);
        assert_eq!(status["synced"], json!(true));
        assert_eq!(status["pack_count"], json!(1));
        assert_eq!(status["stock_pack_count"], json!(1));
        assert_eq!(status["user_generated_pack_count"], json!(0));

        // Subsequent sync_stock_packs with default URL must short-circuit with zero network I/O.
        let report = sync_stock_packs(&StockPacksSyncConfig::default_for(packs_dir))
            .await
            .expect("stamped local dir skips remote download");
        assert_eq!(report.status, "already_synced");
        assert_eq!(report.bytes_verified, 0);
    }
}
