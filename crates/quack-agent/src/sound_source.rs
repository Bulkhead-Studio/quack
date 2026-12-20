// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Decide which recordings may supply a Sound Pack, including game clues.
//! One bad source disqualifies all encodings of that recording. A different
//! take from the same pack is still eligible for local playback.

use std::path::Path;

use crate::security::sha256_hex;
use crate::state::SoundTake;

pub(crate) const MARMOT: &[u8] = include_bytes!("../assets/sounds/marmot.wav");
pub(crate) const MARMOT_SOURCE: &str =
    "wikimedia:https://commons.wikimedia.org/wiki/File:Adult_marmot_whistling.ogv";

// Public dictionary recording, previously mastered PCM, and verified human-imitation
// stock takes. Match exact bytes even if a legacy restore loses source provenance.
const SPOKEN: &str = include_str!("../assets/sounds/spoken.sha256");

fn is_known_spoken_size(len: u64) -> bool {
    matches!(
        len,
        16_141 | 105_884 | 9_201 | 25_668 | 19_064 | 36_410 | 44_663
    )
}

const BLOCKED_FREESOUND_IDS: &[u64] = &[171_151, 547_525, 571_287, 678_971, 570_721];

pub(crate) fn is_blocked_freesound_id(id: u64) -> bool {
    BLOCKED_FREESOUND_IDS.contains(&id)
}

fn contains_blocked_freesound_url(decoded_lower: &str) -> bool {
    if !decoded_lower.contains("freesound.org/") {
        return false;
    }
    let bytes = decoded_lower.as_bytes();
    for id in BLOCKED_FREESOUND_IDS {
        let needle = format!("/{id}");
        let mut start = 0usize;
        while let Some(rel) = decoded_lower[start..].find(&needle) {
            let idx = start + rel;
            let end = idx + needle.len();
            if end == bytes.len() || !bytes[end].is_ascii_digit() {
                return true;
            }
            start = idx + 1;
        }
    }
    false
}

pub(crate) fn known_spoken(bytes: &[u8]) -> bool {
    if !is_known_spoken_size(bytes.len() as u64) {
        return false;
    }
    let hash = sha256_hex(bytes);
    SPOKEN
        .lines()
        .any(|line| line.split_whitespace().next() == Some(&hash))
}

pub(crate) fn pronunciation(raw: &str) -> bool {
    let decoded = crate::companion::percent_decode_component(raw).to_lowercase();
    let text = decoded.replace(['_', '-'], " ");
    if contains_blocked_freesound_url(&decoded) {
        return true;
    }
    // /wikipedia/commons/ is also the normal path for genuine field recordings.
    if [
        "pronunci",
        "wiktionary",
        "lingua libre",
        "lingualibre",
        "aussprache",
        "произношен",
        "prononciation",
        "uitspraak",
        "הגייה",
        "spoken word",
        "spoken by",
        "human speech",
        "human imitation",
        "vocal imitation",
        "voice imitation",
        "mouth sound",
        "mouth sfx",
        "imitating",
        "imitates",
        "mimicking",
        "audiobook",
        "voiceover",
        "voice over",
    ]
    .iter()
    .any(|term| text.contains(term))
    {
        return true;
    }
    // Commons pronunciation files use language prefixes such as Nl- or
    // En-us- or use a Lingua Libre recording ID. Inspect original names
    // inside transcode paths and File: titles, including encoded separators.
    let language = |item: &str| {
        let name = item.rsplit(':').next().unwrap_or(item).trim();
        if ["hi-hat", "hi_hat", "lo-fi", "lo_fi", "wi-fi", "cc-by"]
            .iter()
            .any(|word| name.starts_with(word))
        {
            return false;
        }
        let b = name.as_bytes();
        name.starts_with("ll-q")
            || name.starts_with("ll_q")
            || (b.len() > 3
                && b[0].is_ascii_alphabetic()
                && b[1].is_ascii_alphabetic()
                && matches!(b[2], b'-' | b'_')
                && !b[3].is_ascii_digit())
    };
    let mut parts = decoded.split(['?', '#']);
    let path = parts.next().unwrap_or_default();
    language(path.rsplit('/').next().unwrap_or(path))
        || path
            .split('/')
            .any(|s| is_audio(Path::new(s)) && language(s))
        || parts.flat_map(|part| part.split('&')).any(|param| {
            param.split_once('=').is_some_and(|(k, v)| {
                (matches!(k, "title" | "filename" | "file") || v.starts_with("file:"))
                    && language(v)
            })
        })
}

fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "wav" | "ogg" | "opus" | "oga" | "mp3" | "flac"
            )
        })
}

pub(crate) fn blocked_file_name(path: &Path) -> bool {
    is_audio(path)
        && path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(pronunciation)
}

pub(crate) fn file_allowed(path: &Path) -> bool {
    if blocked_file_name(path) {
        return false;
    }
    // Only known blocked recording sizes need a read on a library scan.
    match path.metadata() {
        Ok(meta) if is_known_spoken_size(meta.len()) => {
            std::fs::read(path).is_ok_and(|bytes| !known_spoken(&bytes))
        }
        Ok(meta) => meta.is_file(),
        Err(_) => false,
    }
}

pub(crate) fn allowed(take: &SoundTake) -> bool {
    !take.provenance.as_deref().is_some_and(pronunciation) && file_allowed(Path::new(&take.path))
}

/// No network or generator is needed for this positively identified species.
/// Other requested variations continue through normal provider selection.
pub(crate) fn marmot(subject: &str, qualifier: Option<&str>) -> bool {
    qualifier.is_none_or(|q| q.trim().is_empty())
        && matches!(
            subject.trim().to_lowercase().as_str(),
            "marmot" | "מרמיטה" | "сурок"
        )
}

/// Publication and transfer are all-or-nothing. A rejected secondary take
/// must never travel with a playable primary one.
pub(crate) fn verify_takes(dir: &Path, takes: &[SoundTake]) -> Result<(), String> {
    for take in takes {
        let path = crate::sounds_pipeline::resolve_safe_stage_path(dir, &take.path)?;
        if take.provenance.as_deref().is_some_and(pronunciation) || !file_allowed(&path) {
            return Err("rejected Sound Pack recording".into());
        }
    }
    // Directory swaps copy all files, including aliases left by old versions.
    // Inspect those too, without ever following a directory symlink.
    let mut pending = vec![dir.to_path_buf()];
    while let Some(folder) = pending.pop() {
        for item in std::fs::read_dir(folder).map_err(|_| "read pack directory")? {
            let item = item.map_err(|_| "read pack entry")?;
            let kind = item.file_type().map_err(|_| "read pack file type")?;
            let path = item.path();
            if kind.is_dir() {
                pending.push(path);
            } else if is_audio(&path) && (!kind.is_file() || !file_allowed(&path)) {
                return Err("rejected Sound Pack recording".into());
            }
        }
    }
    Ok(())
}

/// Upgrade a previously generated pack in place, only when both the source
/// and the exact recording match. Backups live outside discoverable packs.
/// The new recording is published first. If interrupted, the old provenance
/// still excludes it until the next pass updates the manifest.
pub(crate) fn repair_installed(root: &Path) -> Result<(), String> {
    let dir = root.join("marmot");
    if !is_directory(root) || !is_directory(&dir) || !eligible_manifest(&dir) {
        return Ok(());
    }
    let _lock = crate::stock_packs::lock_stock_packs_dir(root)?;
    if repair_copy(&dir, Some(root))?.is_some() {
        log::info!(event="sounds_spoken_recording_replaced"; "Restored verified field recording");
    }
    Ok(())
}

fn is_directory(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

fn eligible_manifest(dir: &Path) -> bool {
    let path = dir.join("pack.toml");
    std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= 1024 * 1024)
        && std::fs::read_to_string(&path).is_ok_and(|s| s.contains("/Nl-grijze_marmot.ogg"))
}

/// Return the original primary audio digest for archive verification. On
/// rehydration only the private working copy changes, never the archive.
pub(crate) fn repair_copy(
    dir: &Path,
    backup_root: Option<&Path>,
) -> Result<Option<String>, String> {
    use crate::backup::write_file_atomic_durable;
    use std::fs;
    let manifest = dir.join("pack.toml");
    let wav = dir.join("audio.wav");
    if !is_directory(dir)
        || !eligible_manifest(dir)
        || !fs::symlink_metadata(&wav).is_ok_and(|m| {
            m.is_file() && (matches!(m.len(), 16_141 | 105_884) || m.len() == MARMOT.len() as u64)
        })
    {
        return Ok(None);
    }
    let raw = fs::read_to_string(&manifest).map_err(|_| "read manifest")?;
    let mut doc = toml::from_str::<toml::Table>(&raw).map_err(|_| "parse manifest")?;
    if doc.get("id").and_then(|v| v.as_str()) != Some("marmot")
        || doc.get("generated").and_then(|v| v.as_bool()) != Some(true)
    {
        return Ok(None);
    }
    let Some(take) = doc
        .get_mut("takes")
        .and_then(|v| v.as_array_mut())
        .and_then(|entries| entries.first_mut())
        .and_then(|v| v.as_table_mut())
    else {
        return Ok(None);
    };
    if take.get("path").and_then(|v| v.as_str()) != Some("audio.wav")
        || !take
            .get("provenance")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.ends_with("/Nl-grijze_marmot.ogg"))
    {
        return Ok(None);
    }
    let audio = fs::read(&wav).map_err(|_| "read recording")?;
    if !known_spoken(&audio) && audio != MARMOT {
        return Ok(None);
    }
    let write =
        |p: &Path, b: &[u8]| write_file_atomic_durable(p, b, 0o600).map_err(|_| "write repair");
    if audio != MARMOT {
        if let Some(root) = backup_root {
            let cache = root.join(".cache");
            if !cache.exists() {
                fs::create_dir(&cache).map_err(|_| "create backup directory")?;
            }
            if !is_directory(&cache) {
                return Err("invalid backup directory".into());
            }
            write(&cache.join("marmot-pronunciation.pcm.bak"), &audio)?;
            write(&cache.join("marmot-pronunciation.toml.bak"), raw.as_bytes())?;
        }
        write(&wav, MARMOT)?;
    }
    take.insert("provenance".into(), MARMOT_SOURCE.into());
    take.insert("generated".into(), false.into());
    take.insert("duration_ms".into(), 1200_i64.into());
    take.insert("sha256".into(), sha256_hex(MARMOT).into());
    take.insert("sample_rate".into(), 24000_i64.into());
    take.insert("bytes".into(), (MARMOT.len() as i64).into());
    let text = toml::to_string(&doc).map_err(|_| "serialize manifest")?;
    write(&manifest, text.as_bytes())?;
    Ok(Some(sha256_hex(&audio)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_preserves_unrelated_clips_and_resumes_after_audio_commit() {
        use std::fs;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("marmot");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("pack.toml");
        let raw = r#"id="marmot"
generated=true
favorite=true
[[images]]
path="art.jpg"
[[takes]]
path="audio.wav"
provenance="openverse:https://example.org/Nl-grijze_marmot.ogg"
image_id="original"
"#;
        fs::write(&file, raw).unwrap();
        fs::write(dir.join("art.jpg"), b"original picture").unwrap();
        let wav = dir.join("audio.wav");
        fs::write(&wav, vec![1; 105884]).unwrap();
        repair_installed(tmp.path()).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), raw);
        assert_eq!(fs::read(&wav).unwrap(), vec![1; 105884]);
        fs::write(&wav, MARMOT).unwrap();
        repair_installed(tmp.path()).unwrap();
        let applied = fs::read_to_string(&file).unwrap();
        let doc = applied.parse::<toml::Table>().unwrap();
        assert_eq!(doc["favorite"].as_bool(), Some(true));
        assert_eq!(fs::read(dir.join("art.jpg")).unwrap(), b"original picture");
        let entry = crate::state::SoundPackEntry::from_pack_dir(&dir).unwrap();
        assert_eq!(entry.takes[0].image_id.as_deref(), Some("original"));
        assert_eq!(entry.takes[0].provenance.as_deref(), Some(MARMOT_SOURCE));
        repair_installed(tmp.path()).unwrap();
        assert_eq!(fs::read_to_string(file).unwrap(), applied);
        for subject in ["Marmot", "מרמיטה", "Сурок"] {
            assert!(marmot(subject, None));
            assert!(!marmot(subject, Some("different")));
        }
        assert!(!marmot("marmot song", None));
    }

    #[test]
    fn invalidated_manifest_retires_the_cached_take_and_replay() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("owl");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("visual.jpg"), b"photo").unwrap();
        std::fs::write(dir.join("audio.wav"), b"clip").unwrap();
        let file = dir.join("pack.toml");
        let raw = "id=\"owl\"\n[[takes]]\npath=\"audio.wav\"\n";
        std::fs::write(&file, raw).unwrap();
        let catalog = crate::state::SoundsCatalog::empty();
        let index = crate::pack_index::PackIndex::open_in_memory().unwrap();
        index.sync_disk_packs(temp.path(), &catalog).unwrap();
        let pack = catalog.get_pack("owl").unwrap();
        catalog
            .play_pack_entry_with_options(1, pack, "en", "clock", true)
            .unwrap();
        std::fs::write(
            &file,
            format!("{raw}source_url=\"https://example.org/File:En-us-owl.ogg\"\n"),
        )
        .unwrap();
        index.sync_disk_packs(temp.path(), &catalog).unwrap();
        assert!(catalog.get_pack("owl").is_none());
        assert!(
            index
                .get("owl")
                .unwrap()
                .is_none_or(|r| r.local_path.is_none())
        );
        assert!(catalog.replay(2).is_err());
    }

    #[test]
    fn audio_source_distinguishes_language_tags_from_field_recordings() {
        for bad in [
            "openverse:File:Nl-grijze_marmot.ogg",
            "Nl-grijze_marmot.ogg",
            "File:En-us-otter.oga",
            "Ll-Q3232-a.wav",
            "https://example.org/transcoded/He-%D7%93%D7%95%D7%91.oga/preview.ogg",
            "https://example.org/wiki/File%3ANl%2Dgrijze_marmot.ogg",
            "https://example.org/w/index.php?title=File:Ru_сурок.ogg",
            "https://example.org/File%3ANl%2Dmarmot.wav/preview.mp3",
            "Dictionary pronunciation",
            "Lingua Libre",
            "File:De-Aussprache.ogg",
            "https://freesound.org/people/esperar/sounds/171151",
            "https://cdn.freesound.org/previews/171/171151_123-hq.ogg",
            "https://freesound.org/people/Alexadiaz12/sounds/547525",
            "https://freesound.org/people/Bonniefan2004/sounds/571287",
            "https://freesound.org/people/bowlingballout/sounds/678971",
            "https://freesound.org/people/szymalix/sounds/570721",
            "Comedic vocal imitation of a sheep",
            "Human imitation mouth sound",
        ] {
            assert!(pronunciation(bad), "{bad}");
        }
        for ok in [
            MARMOT_SOURCE,
            "marmot",
            "hi-hat",
            "File:Hi-hat.ogg",
            "https://example.org/CC-BY-SA/whistle.ogg?region=us-east-1",
            "https://freesound.org/people/michaelperfect/sounds/710297",
            "https://freesound.org/people/mrrap4food/sounds/618980",
            "duck_flock.ogg",
            "animal vocalizations",
            "https://upload.wikimedia.org/wikipedia/commons/0/a6/Wolf_howl.ogg",
            "fal-ai/elevenlabs/sound-effects/v3",
            "Field recording in the Alps",
            "take_1.ogg",
        ] {
            assert!(!pronunciation(ok), "{ok}");
        }
        assert_eq!(
            sha256_hex(MARMOT),
            "8ad31f7998452280516afb94833a331b53b61e373bbd92a8e889434c8e1d9bfd"
        );
        assert!(!known_spoken(MARMOT));
        let info = crate::sounds_pipeline::validate_audio_bytes(MARMOT).unwrap();
        assert_eq!(
            (info.duration_ms, info.channels, info.sample_rate),
            (1200, 1, 24000)
        );
    }
}
