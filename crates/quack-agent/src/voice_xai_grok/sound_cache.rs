// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Self-populating per-voice LRU cache of verified live Grok sound-introduction
//! 24 kHz PCM16 clips, optionally persisted atomically under
//! `<state_dir>/grok-sound-intros/<voice>/<sha256(canonical_words)>.pcm24`.
//!
//! Only clips verified by `sound::Introduction::finish()` (`release == true`)
//! may enter this cache, so repeat sound turns replay the exact selected Grok
//! voice at 0 ms provider latency without switching speakers or risking
//! unverified speech.

use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::SystemTime;

pub(super) const MAX_PCM_BYTES: usize = super::sound::MAX_PCM_BYTES;
pub(super) const MAX_CACHE_ENTRIES: usize = 256;
const CACHE_DIR_NAME: &str = "grok-sound-intros";

type CacheKey = (&'static str, String);

struct LruEntries {
    map: HashMap<CacheKey, Vec<u8>>,
    order: VecDeque<CacheKey>,
    max_entries: usize,
}

impl LruEntries {
    fn new(max_entries: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            max_entries: max_entries.max(1),
        }
    }

    fn touch(&mut self, key: &CacheKey) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
    }

    fn get(&mut self, key: &CacheKey) -> Option<Vec<u8>> {
        let pcm = self.map.get(key)?.clone();
        self.touch(key);
        Some(pcm)
    }

    fn insert(&mut self, key: CacheKey, pcm: Vec<u8>) {
        if self.map.contains_key(&key) {
            self.map.insert(key.clone(), pcm);
            self.touch(&key);
            return;
        }
        while self.map.len() >= self.max_entries {
            if let Some(evicted) = self.order.pop_front() {
                self.map.remove(&evicted);
            } else {
                break;
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, pcm);
    }
}

pub(super) struct GrokSoundIntroCache {
    state_dir: Option<PathBuf>,
    max_entries: usize,
    memory: StdMutex<LruEntries>,
}

fn is_valid_pcm(pcm: &[u8]) -> bool {
    !pcm.is_empty() && pcm.len() % 2 == 0 && pcm.len() <= MAX_PCM_BYTES
}

fn sha256_hex(canonical_words: &str) -> String {
    let digest = Sha256::digest(canonical_words.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

impl GrokSoundIntroCache {
    /// Fresh isolated in-memory-only cache (used for `connect_with_client_secret` and tests).
    pub(super) fn in_memory() -> Arc<Self> {
        Arc::new(Self::with_options(None, MAX_CACHE_ENTRIES))
    }

    /// Process-shared cache for a canonical `state_dir`, persisted atomically under
    /// `<state_dir>/grok-sound-intros/<voice>/<sha256>.pcm24`.
    pub(super) fn for_state_dir(state_dir: &Path) -> Arc<Self> {
        static CACHES: OnceLock<StdMutex<HashMap<PathBuf, Arc<GrokSoundIntroCache>>>> =
            OnceLock::new();
        let canonical_dir =
            std::fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
        let map = CACHES.get_or_init(|| StdMutex::new(HashMap::new()));
        let mut guard = map.lock().unwrap();
        Arc::clone(
            guard
                .entry(canonical_dir.clone())
                .or_insert_with(|| Arc::new(Self::with_options(Some(canonical_dir), MAX_CACHE_ENTRIES))),
        )
    }

    fn with_options(state_dir: Option<PathBuf>, max_entries: usize) -> Self {
        Self {
            state_dir,
            max_entries: max_entries.max(1),
            memory: StdMutex::new(LruEntries::new(max_entries)),
        }
    }

    fn root_dir(&self) -> Option<PathBuf> {
        self.state_dir.as_ref().map(|d| d.join(CACHE_DIR_NAME))
    }

    fn clip_path(&self, voice: &'static str, canonical_words: &str) -> Option<PathBuf> {
        let root = self.root_dir()?;
        Some(root.join(voice).join(format!("{}.pcm24", sha256_hex(canonical_words))))
    }

    /// Look up verified 24 kHz PCM16 audio for `(voice, script)`.
    pub(super) fn get(&self, voice: &str, script: &str) -> Option<Vec<u8>> {
        let norm_voice = super::resolve_xai_live_voice(voice);
        let canonical = super::sound::words(script);
        if canonical.is_empty() {
            return None;
        }
        let key = (norm_voice, canonical);
        if let Some(pcm) = self.memory.lock().unwrap().get(&key) {
            return Some(pcm);
        }
        let root = self.root_dir()?;
        if !std::fs::symlink_metadata(&root).is_ok_and(|m| m.file_type().is_dir()) {
            return None;
        }
        let voice_dir = root.join(norm_voice);
        if !std::fs::symlink_metadata(&voice_dir).is_ok_and(|m| m.file_type().is_dir()) {
            return None;
        }
        let path = voice_dir.join(format!("{}.pcm24", sha256_hex(&key.1)));
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        let len = meta.len();
        if len == 0 || len % 2 != 0 || len > MAX_PCM_BYTES as u64 {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        if !is_valid_pcm(&bytes) {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        self.memory.lock().unwrap().insert(key, bytes.clone());
        Some(bytes)
    }

    /// Store a verified 24 kHz PCM16 clip keyed by `(normalized_voice, canonical_words)`.
    pub(super) fn put_canonical(&self, voice: &str, canonical_words: &str, pcm: Vec<u8>) -> bool {
        if canonical_words.is_empty() || !is_valid_pcm(&pcm) {
            return false;
        }
        let norm_voice = super::resolve_xai_live_voice(voice);
        let disk_bytes = self.state_dir.is_some().then(|| pcm.clone());
        let key = (norm_voice, canonical_words.to_owned());
        self.memory.lock().unwrap().insert(key, pcm);

        if let (Some(bytes), Some(final_path), Some(root_dir)) = (
            disk_bytes,
            self.clip_path(norm_voice, canonical_words),
            self.root_dir(),
        ) {
            let max_entries = self.max_entries;
            let persist = move || {
                if let Err(err) = write_atomic_and_prune(&final_path, &root_dir, max_entries, &bytes)
                {
                    log::warn!(
                        event = "xai_grok_sound_cache_write_failed",
                        voice = norm_voice;
                        "Failed to persist verified Grok sound intro clip: {err}"
                    );
                }
            };
            // Offload filesystem write + directory prune off the async WS event loop when inside
            // a Tokio runtime; synchronous unit tests persist directly so reads see it immediately.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(persist);
            } else {
                persist();
            }
        }
        true
    }

    #[cfg(test)]
    pub(super) fn put(&self, voice: &str, script: &str, pcm: Vec<u8>) -> bool {
        self.put_canonical(voice, &super::sound::words(script), pcm)
    }
}

fn write_atomic_and_prune(
    final_path: &Path,
    root_dir: &Path,
    max_entries: usize,
    bytes: &[u8],
) -> std::io::Result<()> {
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = final_path
        .parent()
        .ok_or_else(|| std::io::Error::other("missing sound cache parent directory"))?;
    std::fs::create_dir_all(parent)?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let tmp_name = format!(".tmp.{}.{seq}.{nanos:x}", std::process::id());
    let tmp_path = parent.join(tmp_name);
    let write_res = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp_path, final_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    prune_disk_entries(root_dir, max_entries);
    Ok(())
}

fn prune_disk_entries(root: &Path, max_entries: usize) {
    let Ok(voice_dirs) = std::fs::read_dir(root) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    for voice_entry in voice_dirs.flatten() {
        let voice_path = voice_entry.path();
        if std::fs::symlink_metadata(&voice_path)
            .map_or(true, |m| !m.file_type().is_dir())
        {
            continue;
        }
        let Ok(clips) = std::fs::read_dir(&voice_path) else {
            continue;
        };
        for clip in clips.flatten() {
            let path = clip.path();
            if path.extension().and_then(|e| e.to_str()) != Some("pcm24") {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            files.push((mtime, path));
        }
    }
    if files.len() <= max_entries {
        return;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let to_remove = files.len() - max_entries;
    for (_, path) in files.into_iter().take(to_remove) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_cache_keys_by_voice_and_canonical_words_and_rejects_invalid_pcm() {
        let cache = GrokSoundIntroCache::in_memory();
        let duck_pcm = vec![1, 2, 3, 4];

        // Reject invalid lengths (empty, odd, oversized) and empty scripts.
        assert!(!cache.put("ara", "Here's a duck.", vec![]));
        assert!(!cache.put("ara", "Here's a duck.", vec![1, 2, 3]));
        assert!(!cache.put("ara", "Here's a duck.", vec![0; MAX_PCM_BYTES + 2]));
        assert!(!cache.put("ara", "   ", duck_pcm.clone()));
        assert!(cache.get("ara", "Here's a duck.").is_none());

        // Valid write hits across punctuation/curly-apostrophe/case normalization,
        // and misses on a different voice.
        assert!(cache.put("ARA", "Here's a duck.", duck_pcm.clone()));
        assert_eq!(cache.get("ara", "Here’s a duck!"), Some(duck_pcm.clone()));
        assert!(cache.get("rex", "Here's a duck.").is_none());
    }

    #[test]
    fn sound_cache_persists_atomically_with_zero_pii_filenames_and_bounds_entries() {
        let dir = tempfile::tempdir().unwrap();
        let cache = GrokSoundIntroCache::with_options(Some(dir.path().to_path_buf()), 3);

        for (idx, script) in [
            "Here's a duck.",
            "Here's a cow.",
            "Here's a lion.",
            "Here's an owl.",
        ]
        .into_iter()
        .enumerate()
        {
            assert!(cache.put("ara", script, vec![idx as u8 + 1; 8]));
            // Ensure distinct mtimes on filesystems with coarse timestamp granularity.
            std::thread::sleep(std::time::Duration::from_millis(15));
        }

        // Verify disk files use SHA-256 hex only (zero script words in filenames) and stay <= 3.
        let voice_dir = dir.path().join(CACHE_DIR_NAME).join("ara");
        let files: Vec<String> = std::fs::read_dir(&voice_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files.len(), 3, "disk cache must prune to max_entries=3: {files:?}");
        for name in &files {
            assert!(name.ends_with(".pcm24"), "{name}");
            let stem = name.trim_end_matches(".pcm24");
            assert_eq!(stem.len(), 64, "filename stem must be 64-char sha256 hex: {name}");
            assert!(stem.bytes().all(|b| b.is_ascii_hexdigit()), "{name}");
            assert!(!name.contains("duck") && !name.contains("owl"), "{name}");
        }

        // Fresh cache instance pointing at the same dir reloads persisted clips from disk,
        // while corrupt disk files are ignored and deleted.
        let reloaded = GrokSoundIntroCache::with_options(Some(dir.path().to_path_buf()), 3);
        assert_eq!(reloaded.get("ara", "Here's an owl."), Some(vec![4; 8]));
        assert!(reloaded.get("rex", "Here's an owl.").is_none());

        let corrupt_path = voice_dir.join(format!("{}.pcm24", sha256_hex("here's a dog")));
        std::fs::write(&corrupt_path, [1u8, 2, 3]).unwrap(); // odd byte count
        assert!(reloaded.get("ara", "Here's a dog.").is_none());
        assert!(!corrupt_path.exists());

        #[cfg(unix)]
        {
            let target = dir.path().join("outside.bin");
            std::fs::write(&target, [9u8; 8]).unwrap();
            let link_path = voice_dir.join(format!("{}.pcm24", sha256_hex("here's a cat")));
            std::os::unix::fs::symlink(&target, &link_path).unwrap();
            assert!(
                reloaded.get("ara", "Here's a cat.").is_none(),
                "cache read must refuse symlinks"
            );
            assert!(target.exists(), "refused symlink must never delete target");
        }
    }
}
