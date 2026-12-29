// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Verified, idempotent sync for the decoupled Project Quack stock Sound Pack library.
//!
//! Stock Sound Packs ship as a separate immutable plain `.tar` GitHub Release asset
//! (`sound-packs-<ver>`) rather than bloating the core ARM64 binary bundle or Git repo.
//! On first install (or stock library upgrades), `quack-sound-packs.service` invokes
//! `quackctl packs sync-stock`, which:
//!
//! 1. Skips network I/O when the stamp matches the target and the installed stock
//!    inventory still matches its recorded pack count and includes attribution.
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
pub const STOCK_PACKS_VERSION: &str = "v3.0";

/// Immutable GitHub Release download URL for the plain uncompressed stock packs `.tar`.
pub const STOCK_PACKS_RELEASE_URL: &str =
    "https://github.com/Bulkhead-Studio/quack/releases/download/sound-packs-v3.0/quack-sound-packs-v3.0.tar";

/// Exact lowercase SHA-256 hex digest of `quack-sound-packs-v3.0.tar` (287 packs, 170,229,760 bytes).
pub const STOCK_PACKS_SHA256: &str =
    "d94d7ea5ab023792b515c49f7cf6c969e3bafac11904f985b5ff22b376e3846b";

pub const STOCK_PACKS_COUNT: usize = 287;

/// Exact lowercase SHA-256 hex digest of the newline-terminated sorted canonical pack IDs
/// in `quack-sound-packs-v3.0.tar` (`STOCK_PACKS_V3_IDS`).
pub const STOCK_PACKS_IDS_SHA256: &str =
    "58cfa4261fd81eaf1e9d5d1a7369bf55251605fd057d717188e2e6eb0446aeed";

/// Sorted canonical pack IDs shipped in the pinned `v3.0` stock Sound Packs release.
pub const STOCK_PACKS_V3_IDS: [&str; STOCK_PACKS_COUNT] = [
    "accordion", "acoustic_guitar", "airplane", "alarm_clock", "alien", "alligator",
    "alpaca", "ambulance", "anteater", "antelope", "applause", "armadillo",
    "babbling_brook", "baboon", "baby_shusher", "badger", "bagpipes", "bald_eagle",
    "banjo", "bass_guitar", "bat", "bear", "beaver", "bee",
    "beetle", "bell", "beluga_whale", "bicycle_bell", "bird", "blender",
    "blizzard", "blue_jay", "boar", "boat", "bongo", "brown_noise",
    "bubble_pop", "budgie", "buffalo", "bull", "bulldozer", "bullfrog",
    "bus", "camel", "camera_shutter", "canary", "capybara", "car",
    "car_horn", "cardinal", "castanets", "cat", "cello", "chainsaw",
    "cheetah", "chick", "chicken", "chimpanzee", "chinchilla", "chipmunk",
    "church_bell", "cicada", "clarinet", "cockatiel", "coffee_maker", "conga",
    "country_night", "cow", "cowbell", "coyote", "crackling_fire", "cricket",
    "crocodile", "crow", "crying", "cuckoo", "cuckoo_clock", "cymbal",
    "deer", "didgeridoo", "dinosaur", "dishwasher", "dog", "dolphin",
    "donkey", "doorbell", "double_bass", "dove", "dragon", "dragonfly",
    "drill", "drums", "duck", "dump_truck", "eagle", "electric_guitar",
    "elephant", "elk", "excavator", "falcon", "ferret", "fire_truck",
    "fireworks", "flamingo", "flute", "fly", "foghorn", "forest",
    "fox", "french_horn", "frog", "garbage_truck", "ghost", "gibbon",
    "giraffe", "glockenspiel", "goat", "gong", "goose", "gorilla",
    "grasshopper", "guinea_pig", "guitar", "hammer", "hamster", "harmonica",
    "harp", "hawk", "heartbeat", "heavy_rain", "hedgehog", "helicopter",
    "hippopotamus", "hornet", "horse", "hot_air_balloon", "hummingbird", "humpback_whale",
    "hyena", "jackal", "jaguar", "jet", "kalimba", "kangaroo",
    "kettle", "knock_on_door", "koala", "kookaburra", "laughter", "lawnmower",
    "lemur", "leopard", "lion", "llama", "lullaby", "mammoth",
    "manatee", "mandolin", "marimba", "meerkat", "microwave", "monkey",
    "monster", "moose", "mosquito", "motorcycle", "mouse", "mule",
    "nightingale", "ocean_waves", "opossum", "orangutan", "orca", "organ",
    "oscillating_fan", "ostrich", "otter", "owl", "panda", "panther",
    "parrot", "party_horn", "peacock", "pelican", "penguin", "piano",
    "pig", "pigeon", "pink_noise", "polar_bear", "police_car", "porcupine",
    "portuguese_water_dog", "puma", "rabbit", "raccoon", "race_car", "rain",
    "ram", "rattlesnake", "raven", "recorder", "reindeer", "rhinoceros",
    "river", "robin", "robot", "rocket", "rooster", "sailboat",
    "saw", "saxophone", "school_bus", "sea_lion", "seagull", "seal",
    "shark", "sheep", "ship", "sitar", "skunk", "sleigh_bells",
    "sloth", "snake", "snare_drum", "sneeze", "snoring", "snow_leopard",
    "snowmobile", "spaceship", "sparrow", "squirrel", "steam_train", "steel_drum",
    "stegosaurus", "submarine", "subway", "swan", "synthesizer", "t_rex",
    "tambourine", "telephone", "thunder", "ticking_clock", "tiger", "timpani",
    "toad", "toucan", "tractor", "train", "tram", "triangle",
    "triceratops", "trombone", "truck", "trumpet", "tuba", "tugboat",
    "turkey", "turtle", "typewriter", "ukulele", "unicorn", "vacuum_cleaner",
    "velociraptor", "vibraphone", "viola", "violin", "volcano", "vulture",
    "walrus", "washing_machine", "wasp", "water_buffalo", "waterfall", "whale",
    "whistle", "white_noise", "wind", "wind_chimes", "wolf", "woodpecker",
    "xylophone", "yak", "yawn", "yeti", "zebra",
];

fn hash_pack_id_set<'a>(ids: impl IntoIterator<Item = &'a str>) -> String {
    let sorted: BTreeSet<&'a str> = ids.into_iter().collect();
    let mut digest = Sha256::new();
    for id in sorted {
        digest.update(id.as_bytes());
        digest.update(b"\n");
    }
    format_digest_hex(&digest.finalize())
}

fn is_pinned_v3_release(version: &str, sha256: &str) -> bool {
    version == STOCK_PACKS_VERSION
        && constant_time_eq_str(&sha256.to_ascii_lowercase(), STOCK_PACKS_SHA256)
}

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
    /// Stock pack IDs intentionally left intact because a user-generated pack
    /// (`generated = true`) already owns that directory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shadowed_user_generated: Vec<String>,
    /// Digest of the sorted stock IDs, including those covered by family packs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stock_ids_sha256: Option<String>,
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

// Stock releases use vMAJOR.MINOR with an optional patch, prerelease and build metadata.
fn compare_release_versions(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    fn parts(raw: &str) -> Option<([u64; 3], Option<&str>)> {
        let release = raw.strip_prefix('v').unwrap_or(raw);
        let release = release.split('+').next()?;
        let (core, prerelease) = release.split_once('-')
            .map_or((release, None), |(core, pre)| (core, Some(pre)));
        let mut fields = core.split('.');
        let numbers = [
            fields.next()?.parse().ok()?,
            fields.next()?.parse().ok()?,
            fields.next().unwrap_or("0").parse().ok()?,
        ];
        fields.next().is_none().then_some((numbers, prerelease))
    }

    let (left_core, left_pre) = parts(left)?;
    let (right_core, right_pre) = parts(right)?;
    Some(left_core.cmp(&right_core).then_with(|| match (left_pre, right_pre) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(left), Some(right)) => left.split('.').map(|id| {
            id.parse::<u64>().map_or((true, 0, id), |n| (false, n, ""))
        }).cmp(right.split('.').map(|id| {
            id.parse::<u64>().map_or((true, 0, id), |n| (false, n, ""))
        })),
    }))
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

/// Check the user-generated flag before ever replacing a pack.
pub(crate) fn is_pack_user_generated(pack_dir: &Path) -> bool {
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
    stock: BTreeSet<String>,
    /// All user-generated pack directories on disk (used for overwrite protection and counts).
    user_generated: BTreeSet<String>,
    /// User-generated pack directories whose `pack.toml` matches the directory ID and references
    /// valid non-empty regular photo + audio take files (eligible to satisfy a shadowed stock slot).
    valid_shadow_packs: BTreeSet<String>,
    has_attribution: bool,
}

impl DiskPackStats {
    fn stock_ids_sha256(&self, shadowed: &[String]) -> String {
        hash_pack_id_set(
            self.stock
                .iter()
                .chain(shadowed)
                .map(String::as_str),
        )
    }

    fn matches_stamp(&self, stamp: &StockPacksStamp) -> bool {
        let mut seen_shadowed = BTreeSet::new();
        for id in &stamp.shadowed_user_generated {
            if !is_valid_pack_id(id)
                || !seen_shadowed.insert(id.as_str())
                || !self.valid_shadow_packs.contains(id)
            {
                return false;
            }
        }
        let covered = stamp
            .pack_count
            .saturating_add(stamp.shadowed_user_generated.len());
        if covered == 0 || self.stock.len() != stamp.pack_count || !self.has_attribution {
            return false;
        }
        let actual_digest = self.stock_ids_sha256(&stamp.shadowed_user_generated);
        if is_pinned_v3_release(&stamp.version, &stamp.sha256)
            && !constant_time_eq_str(&actual_digest, STOCK_PACKS_IDS_SHA256)
        {
            return false;
        }
        stamp
            .stock_ids_sha256
            .as_ref()
            .is_none_or(|expected| constant_time_eq_str(&actual_digest, expected))
    }
}

fn nonempty_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && m.len() > 0)
}

fn scan_disk_packs(packs_dir: &Path) -> DiskPackStats {
    let mut stats = DiskPackStats {
        has_attribution: nonempty_regular_file(&packs_dir.join("ATTRIBUTION.md")),
        ..Default::default()
    };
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
        if is_pack_user_generated(&path) {
            stats.user_generated.insert(name_s.to_owned());
            if validate_pack_dir(&path, name_s, true).is_ok() {
                stats.valid_shadow_packs.insert(name_s.to_owned());
            }
        } else if validate_stock_pack_dir(&path, name_s).is_ok() {
            stats.stock.insert(name_s.to_owned());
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

fn validate_stock_pack_dir(dir: &Path, pack_id: &str) -> Result<(), String> {
    validate_pack_dir(dir, pack_id, false)
}

fn validate_pack_dir(dir: &Path, pack_id: &str, expected_generated: bool) -> Result<(), String> {
    let toml_path = dir.join("pack.toml");
    let meta = fs::symlink_metadata(&toml_path)
        .map_err(|_| format!("pack '{pack_id}' is missing pack.toml"))?;
    if !meta.file_type().is_file() {
        return Err(format!("pack '{pack_id}' pack.toml is not a regular file"));
    }
    let raw = fs::read_to_string(&toml_path)
        .map_err(|e| format!("read {pack_id}/pack.toml: {e}"))?;
    let manifest = toml::from_str::<SoundPackTomlManifest>(&raw)
        .map_err(|e| format!("parse {pack_id}/pack.toml: {e}"))?;
    if manifest.generated != expected_generated
        || manifest.id != pack_id
        || manifest.images.is_empty()
        || manifest.takes.is_empty()
    {
        return Err(format!("invalid manifest for '{pack_id}'"));
    }
    crate::sound_source::verify_takes(dir, &manifest.takes)?;
    let files = manifest.thumb.as_deref().into_iter()
        .chain(manifest.images.iter().flat_map(|img| {
            std::iter::once(img.path.as_str()).chain(img.thumb_path.as_deref())
        }))
        .chain(manifest.takes.iter().map(|take| take.path.as_str()));
    for file in files {
        let path = Path::new(file);
        if path.as_os_str().is_empty()
            || path.components().any(|component| !matches!(component, std::path::Component::Normal(_)))
            || ensure_no_symlink_components(dir, path).is_err()
            || !nonempty_regular_file(&dir.join(path))
        {
            return Err(format!("pack '{pack_id}' has a missing or invalid referenced file"));
        }
    }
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

fn checked_sync_stamp(
    cfg: &StockPacksSyncConfig,
    version: &str,
) -> Result<Option<StockPacksStamp>, String> {
    let stamp = read_stamp(&cfg.packs_dir);
    if !cfg.force
        && let Some(stamp) = &stamp
        && compare_release_versions(&stamp.version, version).is_some_and(|order| order.is_gt())
    {
        return Err(format!(
            "refusing stock packs downgrade from {} to {version}; use --force to downgrade",
            stamp.version
        ));
    }
    Ok(stamp)
}

/// Cross-process exclusive guard on the packs directory, shared between stock sync,
/// `quackctl packs stamp-stock`, and `SoundsPipeline` atomic installs.
pub(crate) struct StockPacksDirLock {
    #[cfg(unix)]
    _file: File,
    #[cfg(not(unix))]
    _guard: NonUnixDirLockGuard,
}

#[cfg(not(unix))]
struct NonUnixDirLockGuard;

#[cfg(not(unix))]
static NON_UNIX_DIR_LOCK: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());

#[cfg(not(unix))]
impl Drop for NonUnixDirLockGuard {
    fn drop(&mut self) {
        if let Ok(mut held) = NON_UNIX_DIR_LOCK.0.lock() {
            *held = false;
            NON_UNIX_DIR_LOCK.1.notify_one();
        }
    }
}

/// Acquire the cross-process exclusive directory lock for `<packs_dir>`.
pub(crate) fn lock_stock_packs_dir(packs_dir: &Path) -> Result<StockPacksDirLock, String> {
    ensure_real_packs_dir(packs_dir)?;
    #[cfg(unix)]
    {
        Ok(StockPacksDirLock {
            _file: lock_stock_packs(packs_dir)?,
        })
    }
    #[cfg(not(unix))]
    {
        let mut held = NON_UNIX_DIR_LOCK
            .0
            .lock()
            .map_err(|_| "stock packs lock poisoned".to_string())?;
        while *held {
            held = NON_UNIX_DIR_LOCK
                .1
                .wait(held)
                .map_err(|_| "stock packs lock poisoned".to_string())?;
        }
        *held = true;
        Ok(StockPacksDirLock {
            _guard: NonUnixDirLockGuard,
        })
    }
}

#[cfg(unix)]
fn lock_stock_packs(packs_dir: &Path) -> Result<File, String> {
    use std::os::fd::AsRawFd;

    unsafe extern "C" {
        fn flock(fd: std::ffi::c_int, operation: std::ffi::c_int) -> std::ffi::c_int;
    }

    // Hold the lock on the directory itself. Both the service and the root installer
    // can open it without introducing a lock-file ownership dependency.
    let file = File::open(packs_dir).map_err(|e| format!("open stock packs directory: {e}"))?;
    loop {
        const LOCK_EX: std::ffi::c_int = 2;
        // The file owns the descriptor and keeps the lock until it is dropped.
        if unsafe { flock(file.as_raw_fd(), LOCK_EX) } == 0 {
            return Ok(file);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(format!("lock stock packs: {err}"));
        }
    }
}
#[cfg(not(unix))]
fn lock_stock_packs(_packs_dir: &Path) -> Result<std::sync::MutexGuard<'static, ()>, String> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().map_err(|_| "stock packs lock poisoned".into())
}

/// Synchronize the verified stock Sound Packs archive into `cfg.packs_dir`.
pub async fn sync_stock_packs(cfg: &StockPacksSyncConfig) -> Result<StockPacksSyncReport, String> {
    let version = validate_version(&cfg.version)?;
    let expected_sha256 = normalize_sha256(&cfg.sha256)?;
    ensure_real_packs_dir(&cfg.packs_dir)?;

    let pinned_release = version == STOCK_PACKS_VERSION && expected_sha256 == STOCK_PACKS_SHA256;
    {
        let _lock = lock_stock_packs(&cfg.packs_dir)?;
        let existing_stamp = checked_sync_stamp(cfg, &version)?;
        let existing_stats = scan_disk_packs(&cfg.packs_dir);

        // 1. Fast-path idempotency: zero network or disk extraction when already synced.
        if !cfg.force
            && let Some(ref stamp) = existing_stamp
            && stamp.version == version
            && constant_time_eq_str(&stamp.sha256.to_ascii_lowercase(), &expected_sha256)
            && (!pinned_release
                || stamp
                    .pack_count
                    .saturating_add(stamp.shadowed_user_generated.len())
                    == STOCK_PACKS_COUNT)
            && existing_stats.matches_stamp(stamp)
        {
            return Ok(StockPacksSyncReport {
                status: "already_synced".to_string(),
                version,
                sha256: expected_sha256,
                installed_packs: 0,
                updated_packs: 0,
                skipped_user_generated: existing_stats.user_generated.len(),
                skipped_existing: existing_stats.stock.len(),
                bytes_verified: 0,
            });
        }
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
    for pack_id in &staged_pack_ids {
        validate_stock_pack_dir(&staging_dir.join(pack_id), pack_id)?;
    }
    if staged_pack_ids.is_empty() {
        return Err("stock packs archive contained zero valid <pack_id>/pack.toml packs".into());
    }
    let staged_attr = staging_dir.join("ATTRIBUTION.md");
    if !has_attribution || !nonempty_regular_file(&staged_attr) {
        return Err("stock packs archive is missing ATTRIBUTION.md".into());
    }
    if pinned_release {
        if staged_pack_ids.len() != STOCK_PACKS_COUNT {
            return Err(format!("pinned stock archive must contain {STOCK_PACKS_COUNT} packs"));
        }
        let staged_digest = hash_pack_id_set(staged_pack_ids.iter().map(String::as_str));
        if !constant_time_eq_str(&staged_digest, STOCK_PACKS_IDS_SHA256) {
            return Err("pinned stock archive pack IDs do not match v3.0 inventory digest".into());
        }
    }

    // Recheck under the lock after I/O. A concurrent sync may have installed a newer release.
    let _lock = lock_stock_packs(&cfg.packs_dir)?;
    let existing_stamp = checked_sync_stamp(cfg, &version)?;
    let existing_stats = scan_disk_packs(&cfg.packs_dir);

    // 5. Atomically install each pack while NEVER overwriting user-generated packs.
    let same_stock_archive = existing_stamp
        .as_ref()
        .is_some_and(|s| s.version == version && s.sha256.eq_ignore_ascii_case(&expected_sha256));

    let mut installed_packs = 0usize;
    let mut updated_packs = 0usize;
    let mut shadowed_user_generated: Vec<String> = Vec::new();
    let mut skipped_existing = 0usize;

    for pack_id in &staged_pack_ids {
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
                shadowed_user_generated.push(pack_id.clone());
                continue;
            }
            if !cfg.force && same_stock_archive && existing_stats.stock.contains(pack_id) {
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

    for obsolete in existing_stats.stock.difference(&staged_pack_ids) {
        let dir = cfg.packs_dir.join(obsolete);
        if !is_pack_user_generated(&dir) {
            fs::remove_dir_all(&dir)
                .map_err(|e| format!("remove obsolete stock pack '{obsolete}': {e}"))?;
        }
    }
    let dst_attr = cfg.packs_dir.join("ATTRIBUTION.md");
    fs::rename(&staged_attr, &dst_attr).map_err(|e| format!("install stock attribution: {e}"))?;

    let skipped_user_generated = shadowed_user_generated.len();
    let final_stats = scan_disk_packs(&cfg.packs_dir);
    let expected_count = staged_pack_ids.len() - skipped_user_generated;
    let stamp = StockPacksStamp {
        version: version.clone(),
        sha256: expected_sha256.clone(),
        source: source_label.to_string(),
        synced_at_unix: unix_now_secs(),
        pack_count: expected_count,
        stock_ids_sha256: Some(final_stats.stock_ids_sha256(&shadowed_user_generated)),
        shadowed_user_generated,
    };
    if !final_stats.matches_stamp(&stamp) {
        return Err(format!(
            "cannot stamp stock packs: expected {expected_count} valid stock packs, {} shadowed user-generated packs, and ATTRIBUTION.md; found {} stock packs",
            skipped_user_generated,
            final_stats.stock.len()
        ));
    }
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

/// Record a committed stock-to-family replacement without changing total release coverage.
pub fn record_shadowed_stock_pack(packs_dir: &Path, pack_id: &str) -> Result<bool, String> {
    let _lock = lock_stock_packs_dir(packs_dir)?;
    record_shadowed_stock_pack_locked(packs_dir, pack_id)
}

/// Same as [`record_shadowed_stock_pack`] when the caller already holds [`StockPacksDirLock`].
pub(crate) fn record_shadowed_stock_pack_locked(
    packs_dir: &Path,
    pack_id: &str,
) -> Result<bool, String> {
    if !is_valid_pack_id(pack_id) {
        return Err("invalid stock pack ID".into());
    }
    ensure_real_packs_dir(packs_dir)?;
    let Some(mut stamp) = read_stamp(packs_dir) else {
        return Ok(false);
    };
    if stamp.pack_count == 0 || stamp.shadowed_user_generated.iter().any(|id| id == pack_id) {
        return Ok(false);
    }

    // WHY: a missing stock directory and an unrelated new family pack also differ by one.
    // For non-pinned releases without a recorded ID digest, only the pipeline's pre-swap backup
    // proves ownership; pinned v3.0 is also independently bound by `STOCK_PACKS_IDS_SHA256`.
    if stamp.stock_ids_sha256.is_none() && !is_pinned_v3_release(&stamp.version, &stamp.sha256) {
        let previous = packs_dir.join(format!(".{pack_id}.prev"));
        if !fs::symlink_metadata(&previous).is_ok_and(|m| m.is_dir())
            || validate_stock_pack_dir(&previous, pack_id).is_err()
        {
            return Ok(false);
        }
    }
    let stats = scan_disk_packs(packs_dir);
    stamp.pack_count -= 1;
    stamp.shadowed_user_generated.push(pack_id.to_owned());
    stamp.shadowed_user_generated.sort_unstable();
    // Also checks real, non-symlink generated directories, uniqueness, attribution, and pinned IDs.
    if !stats.matches_stamp(&stamp) {
        return Ok(false);
    }
    if stamp.stock_ids_sha256.is_none() {
        stamp.stock_ids_sha256 = Some(stats.stock_ids_sha256(&stamp.shadowed_user_generated));
    }
    write_stamp(packs_dir, &stamp)?;
    Ok(true)
}

/// Write `.stock-packs-sync.json` after an offline/local `--sound-packs-dir` install so
/// `quack-sound-packs.service` skips redundant GitHub downloads on boot and upgrades.
pub fn stamp_local_stock_packs(
    packs_dir: &Path,
    version: &str,
    sha256: &str,
    pack_count: usize,
) -> Result<StockPacksSyncReport, String> {
    stamp_local_stock_packs_with_shadowed(packs_dir, version, sha256, pack_count, &[])
}

/// Stamp a local release including explicitly identified stock slots occupied by family packs.
pub fn stamp_local_stock_packs_with_shadowed(
    packs_dir: &Path,
    version: &str,
    sha256: &str,
    total_stock_count: usize,
    shadowed_user_generated: &[String],
) -> Result<StockPacksSyncReport, String> {
    let version = validate_version(version)?;
    let expected_sha256 = normalize_sha256(sha256)?;
    if version == STOCK_PACKS_VERSION
        && (expected_sha256 != STOCK_PACKS_SHA256 || total_stock_count != STOCK_PACKS_COUNT)
    {
        return Err(format!("stamping {version} requires the pinned SHA-256 and {STOCK_PACKS_COUNT} stock packs"));
    }
    ensure_real_packs_dir(packs_dir)?;
    let _lock = lock_stock_packs(packs_dir)?;
    let existing = read_stamp(packs_dir);
    if let Some(stamp) = &existing
        && compare_release_versions(&stamp.version, &version).is_some_and(|order| order.is_gt())
    {
        return Err(format!("refusing to replace the newer {} stock stamp", stamp.version));
    }
    let disk_stats = scan_disk_packs(packs_dir);
    let mut shadowed = shadowed_user_generated.to_vec();
    shadowed.sort_unstable();
    let pack_count = disk_stats.stock.len();
    let mut stamp = StockPacksStamp {
        version: version.clone(),
        sha256: expected_sha256.clone(),
        source: "local_dir".to_string(),
        synced_at_unix: unix_now_secs(),
        pack_count,
        stock_ids_sha256: None,
        shadowed_user_generated: shadowed,
    };
    if pack_count + shadowed_user_generated.len() != total_stock_count
        || !disk_stats.matches_stamp(&stamp)
    {
        return Err(format!(
            "cannot stamp stock packs: expected {total_stock_count} stock slots and ATTRIBUTION.md, found {pack_count} stock packs. Shadowed IDs must be unique, valid generated packs"
        ));
    }
    stamp.stock_ids_sha256 = Some(disk_stats.stock_ids_sha256(&stamp.shadowed_user_generated));
    if let Some(previous) = existing
        && previous.version == version
        && previous.sha256.eq_ignore_ascii_case(&expected_sha256)
        && previous.stock_ids_sha256.is_some()
        && previous.stock_ids_sha256 != stamp.stock_ids_sha256
    {
        return Err("stock IDs differ from the previously stamped release".into());
    }
    write_stamp(packs_dir, &stamp)?;

    Ok(StockPacksSyncReport {
        status: "stamped".to_string(),
        version,
        sha256: expected_sha256,
        installed_packs: pack_count,
        updated_packs: 0,
        skipped_user_generated: disk_stats.user_generated.len(),
        skipped_existing: 0,
        bytes_verified: 0,
    })
}

/// Return a structured JSON status summary for `<packs_dir>` and its stock sync stamp.
pub fn stock_packs_status(packs_dir: &Path) -> Value {
    let exists = fs::symlink_metadata(packs_dir).is_ok_and(|m| m.file_type().is_dir());
    let stamp = if exists { read_stamp(packs_dir) } else { None };
    let stats = if exists {
        scan_disk_packs(packs_dir)
    } else {
        DiskPackStats::default()
    };
    let synced = stamp.as_ref().is_some_and(|s| {
        s.version == STOCK_PACKS_VERSION
            && constant_time_eq_str(&s.sha256.to_ascii_lowercase(), STOCK_PACKS_SHA256)
            && s.pack_count
                .saturating_add(s.shadowed_user_generated.len())
                == STOCK_PACKS_COUNT
            && stats.matches_stamp(s)
    });
    json!({
        "packs_dir": packs_dir.display().to_string(),
        "exists": exists,
        "synced": synced,
        "expected_version": STOCK_PACKS_VERSION,
        "expected_sha256": STOCK_PACKS_SHA256,
        "release_url": STOCK_PACKS_RELEASE_URL,
        "pack_count": stats.stock.len() + stats.user_generated.len(),
        "stock_pack_count": stats.stock.len(),
        "user_generated_pack_count": stats.user_generated.len(),
        "has_attribution": stats.has_attribution,
        "stamp": stamp,
    })
}

#[cfg(test)]
pub(crate) mod tests {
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

    pub(crate) fn write_stock_inventory(packs_dir: &Path, named: &[&str]) {
        for required in named {
            assert!(
                STOCK_PACKS_V3_IDS.contains(required),
                "test pack ID '{required}' must belong to STOCK_PACKS_V3_IDS"
            );
        }
        for id in STOCK_PACKS_V3_IDS {
            let dir = packs_dir.join(id);
            fs::create_dir_all(dir.join("photos")).unwrap();
            fs::create_dir_all(dir.join("takes")).unwrap();
            fs::write(dir.join("pack.toml"), sample_pack_toml(id, false)).unwrap();
            fs::write(dir.join("thumb.webp"), b"thumbnail").unwrap();
            fs::write(dir.join("photos/photo_1.webp"), b"photo").unwrap();
            fs::write(dir.join("takes/take_1.ogg"), b"audio").unwrap();
        }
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
            version: STOCK_PACKS_VERSION.into(),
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

        // Pre-populate a valid user-generated `duck` pack with a sentinel asset.
        let user_duck = packs_dir.join("duck");
        fs::create_dir_all(user_duck.join("photos")).unwrap();
        fs::create_dir_all(user_duck.join("takes")).unwrap();
        fs::write(user_duck.join("pack.toml"), sample_pack_toml("duck", true)).unwrap();
        fs::write(user_duck.join("thumb.webp"), b"USER-THUMB").unwrap();
        fs::write(user_duck.join("photos/photo_1.webp"), b"USER-GENERATED-SENTINEL").unwrap();
        fs::write(user_duck.join("takes/take_1.ogg"), b"USER-AUDIO").unwrap();

        let cfg = StockPacksSyncConfig {
            packs_dir: packs_dir.clone(),
            version: STOCK_PACKS_VERSION.into(),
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
            version: STOCK_PACKS_VERSION.into(),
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
            version: STOCK_PACKS_VERSION.into(),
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
                version: STOCK_PACKS_VERSION.into(),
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
            version: STOCK_PACKS_VERSION.into(),
            url: "http://example.invalid/quack-sound-packs-v3.0.tar".into(),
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
        let tar_v1 = tmp.path().join("v2.5.tar");
        let tar_v2 = tmp.path().join("v3.0.tar");
        let packs_dir = tmp.path().join("packs");

        let duck_toml = sample_pack_toml("duck", false);
        let sha_v1 = build_tar_file(
            &tar_v1,
            &[
                ("quack-sound-packs-v2.5/", tar::EntryType::Directory, &[], None),
                ("quack-sound-packs-v2.5/ATTRIBUTION.md", tar::EntryType::Regular, b"v2.5\n", None),
                ("quack-sound-packs-v2.5/duck/pack.toml", tar::EntryType::Regular, duck_toml.as_bytes(), None),
                ("quack-sound-packs-v2.5/duck/photos/photo_1.webp", tar::EntryType::Regular, b"old-v25", None),
                ("quack-sound-packs-v2.5/duck/takes/take_1.ogg", tar::EntryType::Regular, b"take", None),
                ("quack-sound-packs-v2.5/duck/thumb.webp", tar::EntryType::Regular, b"thumb", None),
            ],
        );
        let sha_v2 = build_tar_file(
            &tar_v2,
            &[
                ("ATTRIBUTION.md", tar::EntryType::Regular, b"v3.0\n", None),
                ("duck/pack.toml", tar::EntryType::Regular, duck_toml.as_bytes(), None),
                ("duck/photos/photo_1.webp", tar::EntryType::Regular, b"new-v30", None),
                ("duck/takes/take_1.ogg", tar::EntryType::Regular, b"take", None),
                ("duck/thumb.webp", tar::EntryType::Regular, b"thumb", None),
            ],
        );

        let r1 = sync_stock_packs(&StockPacksSyncConfig {
            packs_dir: packs_dir.clone(),
            version: "v2.5".into(),
            url: STOCK_PACKS_RELEASE_URL.into(),
            sha256: sha_v1,
            local_tar: Some(tar_v1),
            force: false,
            allow_http_for_tests: false,
        })
        .await
        .expect("v2.5 install succeeds");
        assert_eq!(r1.installed_packs, 1);
        assert_eq!(fs::read(packs_dir.join("duck/photos/photo_1.webp")).unwrap(), b"old-v25");

        // Upgrading to v3.0 atomically swaps the existing stock pack without --force.
        let r2 = sync_stock_packs(&StockPacksSyncConfig {
            packs_dir: packs_dir.clone(),
            version: STOCK_PACKS_VERSION.into(),
            url: STOCK_PACKS_RELEASE_URL.into(),
            sha256: sha_v2,
            local_tar: Some(tar_v2),
            force: false,
            allow_http_for_tests: false,
        })
        .await
        .expect("v3.0 upgrade succeeds");
        assert_eq!(r2.installed_packs, 0);
        assert_eq!(r2.updated_packs, 1);
        assert_eq!(fs::read(packs_dir.join("duck/photos/photo_1.webp")).unwrap(), b"new-v30");
        assert_eq!(fs::read_to_string(packs_dir.join("ATTRIBUTION.md")).unwrap(), "v3.0\n");
    }

    fn mark_generated(packs: &Path, id: &str) {
        let dir = packs.join(id);
        fs::create_dir_all(dir.join("photos")).unwrap();
        fs::create_dir_all(dir.join("takes")).unwrap();
        fs::write(dir.join("pack.toml"), sample_pack_toml(id, true)).unwrap();
        fs::write(dir.join("thumb.webp"), b"thumbnail").unwrap();
        fs::write(dir.join("photos/photo_1.webp"), b"photo").unwrap();
        fs::write(dir.join("takes/take_1.ogg"), b"audio").unwrap();
    }

    #[test]
    fn record_shadowed_stock_pack_updates_stamp_for_upgraded_stock_pack_and_ignores_new_user_pack() {
        let tmp = tempdir().unwrap();
        let packs = tmp.path();
        write_stock_inventory(packs, &["car", "goat"]);
        fs::write(packs.join("ATTRIBUTION.md"), "Stock attribution").unwrap();
        let record = |id| record_shadowed_stock_pack(packs, id);
        assert!(!record("car").unwrap());
        stamp_local_stock_packs(packs, STOCK_PACKS_VERSION, STOCK_PACKS_SHA256, STOCK_PACKS_COUNT)
            .unwrap();

        mark_generated(packs, "bunuelo");
        assert!(!record("bunuelo").unwrap());
        mark_generated(packs, "goat");
        // A count deficit alone cannot establish which ID previously occupied a stock slot.
        assert!(!record("bunuelo").unwrap());
        assert!(record("goat").unwrap());
        assert!(!record("goat").unwrap());
        mark_generated(packs, "car");
        assert!(record("car").unwrap());
        let stamp = read_stamp(packs).unwrap();
        assert_eq!(stamp.pack_count, STOCK_PACKS_COUNT - 2);
        assert_eq!(stamp.shadowed_user_generated, ["car", "goat"]);
        assert_eq!(stock_packs_status(packs)["synced"], true);
        assert!(record("../escape").is_err());
        fs::remove_dir_all(packs.join("duck")).unwrap();
        assert!(!record("bunuelo").unwrap());
        assert_eq!(read_stamp(packs).unwrap(), stamp);
        assert_eq!(stock_packs_status(packs)["synced"], false);
    }

    #[test]
    fn pinned_v3_ids_digest_blocks_forged_shadow_on_legacy_stamp() {
        assert_eq!(hash_pack_id_set(STOCK_PACKS_V3_IDS), STOCK_PACKS_IDS_SHA256);

        // Reproduce legacy re-stamping attack: 286 stock (missing `goat`) + unrelated generated
        // `family` + pre-digest legacy stamp must reject `--shadowed family`.
        let tmp = tempdir().unwrap();
        let packs = tmp.path();
        write_stock_inventory(packs, &[]);
        fs::write(packs.join("ATTRIBUTION.md"), "Stock attribution").unwrap();
        write_stamp(
            packs,
            &StockPacksStamp {
                version: STOCK_PACKS_VERSION.into(),
                sha256: STOCK_PACKS_SHA256.into(),
                source: "local_tar".into(),
                synced_at_unix: 1,
                pack_count: STOCK_PACKS_COUNT,
                stock_ids_sha256: None,
                shadowed_user_generated: Vec::new(),
            },
        )
        .unwrap();
        fs::remove_dir_all(packs.join("goat")).unwrap();
        mark_generated(packs, "family");

        assert!(stamp_local_stock_packs_with_shadowed(
            packs,
            STOCK_PACKS_VERSION,
            STOCK_PACKS_SHA256,
            STOCK_PACKS_COUNT,
            &["family".to_string()],
        )
        .is_err());
        assert_eq!(stock_packs_status(packs)["synced"], false);

        // Kitchen-shaped fixture: submitting `car,fly,family0` first must fail closed without
        // locking out the legitimate `car,fly,goat` stamp afterward.
        mark_generated(packs, "car");
        mark_generated(packs, "fly");
        mark_generated(packs, "goat");
        mark_generated(packs, "family0");
        assert!(stamp_local_stock_packs_with_shadowed(
            packs,
            STOCK_PACKS_VERSION,
            STOCK_PACKS_SHA256,
            STOCK_PACKS_COUNT,
            &["car".into(), "fly".into(), "family0".into()],
        )
        .is_err());
        let ok = stamp_local_stock_packs_with_shadowed(
            packs,
            STOCK_PACKS_VERSION,
            STOCK_PACKS_SHA256,
            STOCK_PACKS_COUNT,
            &["car".into(), "fly".into(), "goat".into()],
        )
        .expect("exact canonical shadowed IDs must succeed");
        assert_eq!(ok.installed_packs, 284);
        assert_eq!(stock_packs_status(packs)["synced"], true);

        // Tampering a shadowed pack's canonical ID (`goat` -> `family`) must fail sync & stamp
        // while keeping overwrite protection (`user_generated` classification) intact.
        let goat_toml = packs.join("goat/pack.toml");
        let valid_goat = fs::read_to_string(&goat_toml).unwrap();
        fs::write(&goat_toml, sample_pack_toml("family", true)).unwrap();
        assert!(is_pack_user_generated(&packs.join("goat")));
        assert_eq!(stock_packs_status(packs)["synced"], false);
        assert!(stamp_local_stock_packs_with_shadowed(
            packs,
            STOCK_PACKS_VERSION,
            STOCK_PACKS_SHA256,
            STOCK_PACKS_COUNT,
            &["car".into(), "fly".into(), "goat".into()],
        )
        .is_err());
        fs::write(&goat_toml, valid_goat).unwrap();
        assert_eq!(stock_packs_status(packs)["synced"], true);

        // Deleting a shadowed pack's sole audio file must likewise report synced=false and fail
        // re-stamping while still protecting the user-generated directory from overwrite.
        let goat_audio = packs.join("goat/takes/take_1.ogg");
        fs::remove_file(&goat_audio).unwrap();
        assert!(is_pack_user_generated(&packs.join("goat")));
        assert_eq!(stock_packs_status(packs)["synced"], false);
        assert!(stamp_local_stock_packs_with_shadowed(
            packs,
            STOCK_PACKS_VERSION,
            STOCK_PACKS_SHA256,
            STOCK_PACKS_COUNT,
            &["car".into(), "fly".into(), "goat".into()],
        )
        .is_err());
        fs::write(&goat_audio, b"audio").unwrap();
        assert_eq!(stock_packs_status(packs)["synced"], true);
    }

    #[test]
    fn stamp_local_stock_packs_with_shadowed_validates_strictly_and_detects_later_removal() {
        let tmp = tempdir().unwrap();
        let packs = tmp.path();
        write_stock_inventory(packs, &["car", "fly", "goat"]);
        for id in ["car", "fly", "goat", "bunuelo"] {
            mark_generated(packs, id);
        }
        let stamp = |ids: &[&str], count, sha| {
            let shadowed = ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
            stamp_local_stock_packs_with_shadowed(packs, STOCK_PACKS_VERSION, sha, count, &shadowed)
        };
        let ids = ["goat", "car", "fly"];
        assert!(stamp(&ids, STOCK_PACKS_COUNT, STOCK_PACKS_SHA256).is_err());
        fs::write(packs.join("ATTRIBUTION.md"), "Stock attribution").unwrap();
        for bad in ["missing", "duck", "car", "../fly", ""] {
            assert!(stamp(&["goat", "car", bad], STOCK_PACKS_COUNT, STOCK_PACKS_SHA256).is_err());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(packs.join("fly"), packs.join("alias")).unwrap();
            assert!(stamp(&["car", "goat", "alias"], STOCK_PACKS_COUNT, STOCK_PACKS_SHA256).is_err());
        }
        assert!(stamp(&ids[..2], STOCK_PACKS_COUNT, STOCK_PACKS_SHA256).is_err());
        assert!(stamp(&ids[..2], STOCK_PACKS_COUNT - 1, STOCK_PACKS_SHA256).is_err());
        let wrong_sha = "a".repeat(64);
        assert!(stamp(&ids, STOCK_PACKS_COUNT, &wrong_sha).is_err());
        assert!(read_stamp(packs).is_none());

        let report = stamp(&ids, STOCK_PACKS_COUNT, STOCK_PACKS_SHA256).unwrap();
        assert_eq!(report.installed_packs, 284);
        let status = stock_packs_status(packs);
        assert_eq!(status["synced"], true);
        assert_eq!(status["stamp"]["pack_count"], 284);
        assert_eq!(status["stamp"]["shadowed_user_generated"], json!(["car", "fly", "goat"]));
        assert!(stamp(&["car", "fly", "bunuelo"], STOCK_PACKS_COUNT, STOCK_PACKS_SHA256).is_err());
        assert_eq!(stock_packs_status(packs)["stamp"], status["stamp"]);
        for id in ["duck", "fly"] {
            fs::rename(packs.join(id), packs.join(".removed")).unwrap();
            assert_eq!(stock_packs_status(packs)["synced"], false);
            fs::rename(packs.join(".removed"), packs.join(id)).unwrap();
        }
    }

    #[tokio::test]
    async fn v3_inventory_requires_the_full_stock_count_and_assets() {
        let tmp = tempdir().unwrap();
        let packs_dir = tmp.path().join("packs");
        write_stock_inventory(&packs_dir, &[]);
        assert!(stamp_local_stock_packs(
            &packs_dir, STOCK_PACKS_VERSION, STOCK_PACKS_SHA256, STOCK_PACKS_COUNT,
        ).is_err(), "attribution is required");

        fs::write(packs_dir.join("ATTRIBUTION.md"), b"Stock attribution").unwrap();
        let stamped = stamp_local_stock_packs(
            &packs_dir, STOCK_PACKS_VERSION, STOCK_PACKS_SHA256, STOCK_PACKS_COUNT,
        ).expect("complete v3.0 stock inventory can be stamped");
        assert_eq!(stamped.installed_packs, STOCK_PACKS_COUNT);
        assert_eq!(stock_packs_status(&packs_dir)["synced"], true);

        let mut cfg = StockPacksSyncConfig::default_for(packs_dir.clone());
        cfg.local_tar = Some(tmp.path().join("missing.tar"));
        assert_eq!(sync_stock_packs(&cfg).await.unwrap().status, "already_synced");

        let copied_stamp = tmp.path().join("partial");
        fs::create_dir(&copied_stamp).unwrap();
        fs::copy(packs_dir.join(STOCK_PACKS_STAMP_FILE), copied_stamp.join(STOCK_PACKS_STAMP_FILE)).unwrap();
        fs::copy(packs_dir.join("ATTRIBUTION.md"), copied_stamp.join("ATTRIBUTION.md")).unwrap();
        fs::rename(packs_dir.join("accordion"), copied_stamp.join("accordion")).unwrap();
        assert_eq!(stock_packs_status(&copied_stamp)["synced"], false);
        assert!(stamp_local_stock_packs(
            &copied_stamp, STOCK_PACKS_VERSION, STOCK_PACKS_SHA256, 1,
        ).is_err());

        fs::rename(copied_stamp.join("accordion"), packs_dir.join("accordion")).unwrap();
        fs::remove_file(packs_dir.join("airplane/takes/take_1.ogg")).unwrap();
        assert_eq!(stock_packs_status(&packs_dir)["synced"], false);
        assert!(sync_stock_packs(&cfg).await.is_err(), "a missing take triggers a repair");
    }

    #[tokio::test]
    async fn downgrade_requires_force_even_if_the_newer_install_is_partial() {
        let tmp = tempdir().unwrap();
        let packs_dir = tmp.path().join("packs");
        fs::create_dir(&packs_dir).unwrap();
        let obsolete = packs_dir.join("obsolete");
        fs::create_dir_all(obsolete.join("photos")).unwrap();
        fs::create_dir_all(obsolete.join("takes")).unwrap();
        fs::write(obsolete.join("pack.toml"), sample_pack_toml("obsolete", false)).unwrap();
        for file in ["thumb.webp", "photos/photo_1.webp", "takes/take_1.ogg"] {
            fs::write(obsolete.join(file), b"media").unwrap();
        }
        write_stamp(&packs_dir, &StockPacksStamp {
            version: "v3.10.1".into(),
            sha256: STOCK_PACKS_SHA256.into(),
            source: "release".into(),
            synced_at_unix: 1,
            pack_count: STOCK_PACKS_COUNT,
            stock_ids_sha256: None,
            shadowed_user_generated: Vec::new(),
        }).unwrap();
        let tar_path = tmp.path().join("previous.tar");
        let sha256 = make_standard_two_pack_tar(&tar_path);
        let mut cfg = StockPacksSyncConfig::default_for(packs_dir.clone());
        cfg.version = "v2.5".into();
        cfg.sha256 = sha256;
        cfg.local_tar = Some(tar_path);
        assert!(sync_stock_packs(&cfg).await.unwrap_err().contains("--force"));
        assert_eq!(read_stamp(&packs_dir).unwrap().version, "v3.10.1");
        cfg.force = true;
        assert_eq!(sync_stock_packs(&cfg).await.unwrap().status, "synced");
        assert_eq!(read_stamp(&packs_dir).unwrap().version, "v2.5");
        assert!(!obsolete.exists());
    }

    #[tokio::test]
    async fn shadowed_user_generated_packs_preserve_synced_state_and_detect_removal() {
        let tmp = tempdir().unwrap();
        let packs_dir = tmp.path().join("packs");
        let tar_path = tmp.path().join("stock.tar");
        let sha = make_standard_two_pack_tar(&tar_path);

        // User-generated `duck` shadows a stock pack ID; `knock-on-door` is a non-stock user pack.
        for id in ["duck", "knock-on-door"] {
            let dir = packs_dir.join(id);
            fs::create_dir_all(dir.join("photos")).unwrap();
            fs::create_dir_all(dir.join("takes")).unwrap();
            fs::write(dir.join("pack.toml"), sample_pack_toml(id, true)).unwrap();
            fs::write(dir.join("thumb.webp"), b"user-thumb").unwrap();
            fs::write(dir.join("photos/photo_1.webp"), b"user-photo").unwrap();
            fs::write(dir.join("takes/take_1.ogg"), b"user-take").unwrap();
        }

        let cfg = StockPacksSyncConfig {
            packs_dir: packs_dir.clone(),
            version: STOCK_PACKS_VERSION.into(),
            url: STOCK_PACKS_RELEASE_URL.into(),
            sha256: sha,
            local_tar: Some(tar_path.clone()),
            force: false,
            allow_http_for_tests: false,
        };
        let first = sync_stock_packs(&cfg).await.expect("sync with shadowed pack succeeds");
        assert_eq!(first.installed_packs, 1);
        assert_eq!(first.skipped_user_generated, 1);
        let stamp = read_stamp(&packs_dir).expect("stamp written");
        assert_eq!(stamp.pack_count, 1);
        assert_eq!(stamp.shadowed_user_generated, vec!["duck".to_string()]);

        // Retry short-circuits without touching the archive.
        let retry_cfg = StockPacksSyncConfig {
            local_tar: Some(tmp.path().join("missing.tar")),
            ..cfg.clone()
        };
        assert_eq!(sync_stock_packs(&retry_cfg).await.unwrap().status, "already_synced");

        // Deleting the shadowed user-generated pack invalidates the stamp so sync restores stock `duck`.
        fs::remove_dir_all(packs_dir.join("duck")).unwrap();
        assert!(sync_stock_packs(&retry_cfg).await.is_err());
        let repaired = sync_stock_packs(&cfg).await.expect("sync restores stock duck");
        assert_eq!(repaired.installed_packs, 1);
        assert_eq!(repaired.skipped_user_generated, 0);
        assert!(!is_pack_user_generated(&packs_dir.join("duck")));
        assert!(read_stamp(&packs_dir).unwrap().shadowed_user_generated.is_empty());

        // Verify pinned v3.0 status accepts exact stock + shadowed coverage (285 + 2 == 287).
        let v3_dir = tmp.path().join("v3-packs");
        fs::create_dir_all(&v3_dir).unwrap();
        fs::write(v3_dir.join("ATTRIBUTION.md"), b"Stock attribution").unwrap();
        write_stock_inventory(&v3_dir, &[]);
        mark_generated(&v3_dir, "car");
        mark_generated(&v3_dir, "fly");
        write_stamp(
            &v3_dir,
            &StockPacksStamp {
                version: STOCK_PACKS_VERSION.into(),
                sha256: STOCK_PACKS_SHA256.into(),
                source: "local_tar".into(),
                synced_at_unix: 1,
                pack_count: STOCK_PACKS_COUNT - 2,
                stock_ids_sha256: None,
                shadowed_user_generated: vec!["car".into(), "fly".into()],
            },
        )
        .unwrap();
        let status = stock_packs_status(&v3_dir);
        assert_eq!(status["synced"], true);
        assert_eq!(status["stock_pack_count"], STOCK_PACKS_COUNT - 2);
        assert_eq!(status["user_generated_pack_count"], 2);

        // Removing a shadowed pack or forging duplicate shadowed IDs must report synced=false.
        fs::remove_dir_all(v3_dir.join("car")).unwrap();
        assert_eq!(stock_packs_status(&v3_dir)["synced"], false);
    }
}
