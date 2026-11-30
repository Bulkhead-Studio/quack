// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Bounded local summaries. The runtime supplies the effective scope.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::backup::write_file_atomic_durable;
use crate::policy::sanitize_text;

const MAX_PEOPLE: usize = 16;
const ENTRIES_PER_KIND: usize = 24;
const RECENT_TURNS: usize = 8;
const LONGER_TURNS: usize = 32;
const ALIAS_COUNT: usize = 8;
const ALIAS_CHARS: usize = 96;
const SUMMARY_CHARS: usize = 240;
const SOURCE_CHARS: usize = 96;
const TURN_CHARS: usize = 600;
const LOOKUP_ENTRIES: usize = 12;
const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
const FORMAT_VERSION: u32 = 1;

// Several runtime handles in one process can open the same notebook.
static TRANSACTION: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy)]
pub enum NotebookScope<'a> {
    Household,
    Personal(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotebookKind {
    Fact,
    Favorite,
    Listening,
    Mention,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotebookEntry {
    pub kind: NotebookKind,
    pub summary_he: String,
    pub aliases: Vec<String>,
    pub source: String,
    pub unix_time: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotebookTurn {
    pub text: String,
    pub source: String,
    pub unix_time: i64,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct TurnWindows {
    pub recent: Vec<NotebookTurn>,
    pub longer: Vec<NotebookTurn>,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct NotebookLookup {
    pub entries: Vec<NotebookEntry>,
    pub turns: Vec<NotebookTurn>,
}

#[derive(Debug, Error)]
pub enum NotebookError {
    #[error("notebook input or stored data is invalid")]
    Invalid,
    #[error("notebook storage limit reached")]
    Full,
    #[error("notebook file must be a private regular file")]
    Permissions,
    #[error("notebook storage is unavailable")]
    Storage(#[from] io::Error),
}

#[derive(Debug)]
pub struct Notebook {
    path: PathBuf,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Shelf {
    entries: Vec<NotebookEntry>,
    turns: Vec<NotebookTurn>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Store {
    version: u32,
    household: Shelf,
    personal: BTreeMap<String, Shelf>,
}

impl Notebook {
    pub fn open(path: &Path) -> Result<Self, NotebookError> {
        let notebook = Self { path: path.into() };
        notebook.read(NotebookScope::Household, |_| ())?;
        Ok(notebook)
    }

    /// Upserts within a category. Playing or mentioning a favorite never
    /// changes the favorite or displaces it from the bounded notebook.
    pub fn record(
        &self,
        scope: NotebookScope<'_>,
        entry: NotebookEntry,
    ) -> Result<(), NotebookError> {
        validate_entry(&entry)?;
        self.update(scope, true, |shelf| {
            insert(shelf, entry);
        })
    }

    /// Newest first.
    pub fn entries(&self, scope: NotebookScope<'_>) -> Result<Vec<NotebookEntry>, NotebookError> {
        self.read(scope, |shelf| {
            shelf.map_or_else(Vec::new, |shelf| shelf.entries.clone())
        })
    }

    /// Recent distinct listening subjects, for repeat avoidance independent of favorites.
    pub fn recent_listening(
        &self,
        scope: NotebookScope<'_>,
    ) -> Result<Vec<NotebookEntry>, NotebookError> {
        self.read(scope, |shelf| {
            shelf
                .into_iter()
                .flat_map(|shelf| &shelf.entries)
                .filter(|entry| entry.kind == NotebookKind::Listening)
                .cloned()
                .collect()
        })
    }

    pub fn forget(&self, scope: NotebookScope<'_>, alias: &str) -> Result<usize, NotebookError> {
        self.update(scope, false, |shelf| remove(shelf, alias))?
    }

    pub fn correct(
        &self,
        scope: NotebookScope<'_>,
        alias: &str,
        replacement: NotebookEntry,
    ) -> Result<bool, NotebookError> {
        validate_entry(&replacement)?;
        self.update(scope, false, |shelf| {
            let existed = remove(shelf, alias)? != 0;
            if existed {
                insert(shelf, replacement);
            }
            Ok(existed)
        })?
    }

    pub fn record_turn(
        &self,
        scope: NotebookScope<'_>,
        turn: NotebookTurn,
    ) -> Result<(), NotebookError> {
        validate_turn(&turn)?;
        self.update(scope, true, |shelf| {
            if let Some(previous) = shelf
                .turns
                .iter()
                .find(|previous| previous.source == turn.source)
            {
                return if previous.text == turn.text {
                    Ok(())
                } else {
                    Err(NotebookError::Invalid)
                };
            }
            shelf.turns.insert(0, turn);
            shelf.turns.truncate(RECENT_TURNS + LONGER_TURNS);
            Ok(())
        })?
    }

    pub fn windows(&self, scope: NotebookScope<'_>) -> Result<TurnWindows, NotebookError> {
        self.read(scope, |shelf| {
            let Some(shelf) = shelf else {
                return TurnWindows::default();
            };
            let (recent, longer) = shelf.turns.split_at(shelf.turns.len().min(RECENT_TURNS));
            TurnWindows {
                recent: recent.to_vec(),
                longer: longer.to_vec(),
            }
        })
    }

    /// Match whole words across multilingual aliases, summaries, and authorized conversation.
    /// Requesting recency permits a recent-turn lookup without search terms.
    pub fn lookup(
        &self,
        scope: NotebookScope<'_>,
        terms: &[String],
        recent: bool,
    ) -> Result<NotebookLookup, NotebookError> {
        if terms.len() > ALIAS_COUNT {
            return Err(NotebookError::Invalid);
        }
        let mut keys = HashSet::new();
        for term in terms {
            keys.insert(search_key(term)?);
        }
        let includes = |value: &str| {
            let words = format!(" {} ", alias_key(value));
            keys.iter().any(|key| words.contains(key))
        };
        self.read(scope, |shelf| {
            let Some(shelf) = shelf else {
                return NotebookLookup::default();
            };
            let entries = shelf.entries.iter().filter(|entry| {
                includes(&entry.summary_he) || entry.aliases.iter().any(|alias| includes(alias))
            });
            let turns = shelf
                .turns
                .iter()
                .take(if recent {
                    RECENT_TURNS
                } else {
                    RECENT_TURNS + LONGER_TURNS
                })
                .filter(|turn| (recent && keys.is_empty()) || includes(&turn.text));
            NotebookLookup {
                entries: entries.take(LOOKUP_ENTRIES).cloned().collect(),
                turns: turns.take(RECENT_TURNS).cloned().collect(),
            }
        })
    }

    fn read<T>(
        &self,
        scope: NotebookScope<'_>,
        operation: impl FnOnce(Option<&Shelf>) -> T,
    ) -> Result<T, NotebookError> {
        let _transaction = TRANSACTION.lock().map_err(|_| NotebookError::Invalid)?;
        let store = load(&self.path)?;
        let shelf = match scope {
            NotebookScope::Household => Some(&store.household),
            NotebookScope::Personal(person) => {
                validate_person(person)?;
                store.personal.get(person)
            }
        };
        Ok(operation(shelf))
    }

    fn update<T>(
        &self,
        scope: NotebookScope<'_>,
        create: bool,
        operation: impl FnOnce(&mut Shelf) -> T,
    ) -> Result<T, NotebookError> {
        let _transaction = TRANSACTION.lock().map_err(|_| NotebookError::Invalid)?;
        let mut store = load(&self.path)?;
        let shelf = match scope {
            NotebookScope::Household => &mut store.household,
            NotebookScope::Personal(person) => {
                validate_person(person)?;
                if !store.personal.contains_key(person) {
                    if !create {
                        return Ok(operation(&mut Shelf::default()));
                    }
                    if store.personal.len() >= MAX_PEOPLE {
                        return Err(NotebookError::Full);
                    }
                }
                store.personal.entry(person.into()).or_default()
            }
        };
        let before = shelf.clone();
        let result = operation(shelf);
        if before != *shelf {
            if let NotebookScope::Personal(person) = scope {
                if shelf.entries.is_empty() && shelf.turns.is_empty() {
                    store.personal.remove(person);
                }
            }
            persist(&self.path, &store)?;
        }
        Ok(result)
    }
}

fn insert(shelf: &mut Shelf, mut new: NotebookEntry) {
    let mut aliases: HashSet<_> = new.aliases.iter().map(|alias| alias_key(alias)).collect();
    shelf.entries.retain(|previous| {
        if previous.kind != new.kind
            || !previous
                .aliases
                .iter()
                .any(|alias| aliases.contains(&alias_key(alias)))
        {
            return true;
        }
        for alias in &previous.aliases {
            if new.aliases.len() < ALIAS_COUNT && aliases.insert(alias_key(alias)) {
                new.aliases.push(alias.clone());
            }
        }
        false
    });
    shelf.entries.insert(0, new);
    let kind = shelf.entries[0].kind;
    let mut count = 0;
    shelf.entries.retain(|entry| {
        if entry.kind != kind {
            return true;
        }
        count += 1;
        count <= ENTRIES_PER_KIND
    });
}

fn remove(shelf: &mut Shelf, alias: &str) -> Result<usize, NotebookError> {
    let mut aliases = HashSet::from([search_key(alias)?]);
    let mut sources = HashSet::new();
    let original_len = shelf.entries.len();
    loop {
        let previous_len = shelf.entries.len();
        shelf.entries.retain(|entry| {
            let keys: Vec<_> = entry
                .aliases
                .iter()
                .map(|candidate| format!(" {} ", alias_key(candidate)))
                .collect();
            if !keys.iter().any(|key| aliases.contains(key)) {
                return true;
            }
            sources.insert(entry.source.clone());
            aliases.extend(keys);
            false
        });
        if previous_len == shelf.entries.len() {
            break;
        }
    }
    let before_turns = shelf.turns.len();
    shelf.turns.retain(|turn| {
        let words = format!(" {} ", alias_key(&turn.text));
        !sources.contains(&turn.source) && !aliases.iter().any(|alias| words.contains(alias))
    });
    Ok(original_len - shelf.entries.len() + before_turns - shelf.turns.len())
}

fn alias_key(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !matches!(*ch, '\u{0591}'..='\u{05bd}' | '\u{05bf}' | '\u{05c1}'..='\u{05c2}' | '\u{05c4}'..='\u{05c5}' | '\u{05c7}'))
        .flat_map(char::to_lowercase)
        .map(|ch| if ch.is_alphanumeric() { ch } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn search_key(value: &str) -> Result<String, NotebookError> {
    validate_text(value, ALIAS_CHARS)?;
    let key = alias_key(value);
    if key.is_empty() {
        return Err(NotebookError::Invalid);
    }
    Ok(format!(" {key} "))
}

fn validate_text(value: &str, limit: usize) -> Result<(), NotebookError> {
    if value.trim().is_empty()
        || value.chars().any(char::is_control)
        || sanitize_text(value, limit) != value
    {
        return Err(NotebookError::Invalid);
    }
    Ok(())
}

fn validate_summary(summary: &str) -> Result<(), NotebookError> {
    validate_text(summary, SUMMARY_CHARS)?;
    if !summary
        .chars()
        .any(|ch| matches!(ch, '\u{05d0}'..='\u{05ea}'))
    {
        return Err(NotebookError::Invalid);
    }
    Ok(())
}

fn validate_entry(entry: &NotebookEntry) -> Result<(), NotebookError> {
    validate_summary(&entry.summary_he)?;
    validate_text(&entry.source, SOURCE_CHARS)?;
    if entry.aliases.is_empty() || entry.aliases.len() > ALIAS_COUNT {
        return Err(NotebookError::Invalid);
    }
    let mut keys = HashSet::new();
    for alias in &entry.aliases {
        validate_text(alias, ALIAS_CHARS)?;
        let key = alias_key(alias);
        if key.is_empty() || !keys.insert(key) {
            return Err(NotebookError::Invalid);
        }
    }
    Ok(())
}

fn validate_turn(turn: &NotebookTurn) -> Result<(), NotebookError> {
    validate_text(&turn.text, TURN_CHARS)?;
    validate_text(&turn.source, SOURCE_CHARS)
}

fn validate_person(person: &str) -> Result<(), NotebookError> {
    if person.is_empty()
        || person.len() > 64
        || !person
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(NotebookError::Invalid);
    }
    Ok(())
}

fn validate_shelf(shelf: &Shelf) -> Result<(), NotebookError> {
    let mut categories = std::collections::HashMap::new();
    let mut aliases = HashSet::new();
    for entry in &shelf.entries {
        validate_entry(entry)?;
        for alias in &entry.aliases {
            if !aliases.insert((entry.kind, alias_key(alias))) {
                return Err(NotebookError::Invalid);
            }
        }
        let count = categories.entry(entry.kind).or_insert(0);
        *count += 1;
        if *count > ENTRIES_PER_KIND {
            return Err(NotebookError::Full);
        }
    }
    if shelf.turns.len() > RECENT_TURNS + LONGER_TURNS {
        return Err(NotebookError::Full);
    }
    let mut sources = HashSet::new();
    for turn in &shelf.turns {
        validate_turn(turn)?;
        if !sources.insert(&turn.source) {
            return Err(NotebookError::Invalid);
        }
    }
    Ok(())
}

fn load(path: &Path) -> Result<Store, NotebookError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Store {
                version: FORMAT_VERSION,
                household: Shelf::default(),
                personal: BTreeMap::new(),
            });
        }
        Err(error) => return Err(error.into()),
    };
    check_file(&metadata)?;
    let file = File::open(path)?;
    let opened = file.metadata()?;
    check_file(&opened)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if opened.dev() != metadata.dev() || opened.ino() != metadata.ino() {
            return Err(NotebookError::Permissions);
        }
    }
    if opened.len() > MAX_FILE_BYTES as u64 {
        return Err(NotebookError::Full);
    }
    let mut bytes = Vec::new();
    file.take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(NotebookError::Full);
    }
    let store: Store = serde_json::from_slice(&bytes).map_err(|_| NotebookError::Invalid)?;
    if store.version != FORMAT_VERSION {
        return Err(NotebookError::Invalid);
    }
    if store.personal.len() > MAX_PEOPLE {
        return Err(NotebookError::Full);
    }
    validate_shelf(&store.household)?;
    for (person, shelf) in &store.personal {
        validate_person(person)?;
        validate_shelf(shelf)?;
    }
    Ok(store)
}

fn check_file(metadata: &fs::Metadata) -> Result<(), NotebookError> {
    if !metadata.is_file() {
        return Err(NotebookError::Permissions);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o777 != 0o600 || metadata.nlink() != 1 {
            return Err(NotebookError::Permissions);
        }
    }
    Ok(())
}

fn persist(path: &Path, store: &Store) -> Result<(), NotebookError> {
    let bytes = serde_json::to_vec(store).map_err(|_| NotebookError::Invalid)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(NotebookError::Full);
    }
    write_file_atomic_durable(path, &bytes, 0o600)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALPHA: NotebookScope<'_> = NotebookScope::Personal("profile-alpha");
    const BETA: NotebookScope<'_> = NotebookScope::Personal("profile-beta");

    fn entry(kind: NotebookKind, aliases: &[&str], source: &str) -> NotebookEntry {
        NotebookEntry {
            kind,
            summary_he: "רשומה לדוגמה".into(),
            aliases: aliases.iter().map(|alias| (*alias).into()).collect(),
            source: source.into(),
            unix_time: -1,
        }
    }

    fn turn(text: &str, source: &str) -> NotebookTurn {
        NotebookTurn {
            text: text.into(),
            source: source.into(),
            unix_time: 1,
        }
    }

    #[test]
    fn scope_isolation_survives_reopen_and_blocks_cross_scope_mutation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.json");
        let notebook = Notebook::open(&path).unwrap();
        notebook
            .record(ALPHA, entry(NotebookKind::Fact, &["mango"], "private-turn"))
            .unwrap();
        notebook
            .record_turn(ALPHA, turn("private original", "private-turn"))
            .unwrap();
        notebook
            .record(
                NotebookScope::Household,
                entry(NotebookKind::Fact, &["mango"], "shared-turn"),
            )
            .unwrap();

        let reopened = Notebook::open(&path).unwrap();
        assert_eq!(reopened.forget(BETA, "mango").unwrap(), 0);
        assert!(
            !reopened
                .correct(
                    BETA,
                    "mango",
                    entry(NotebookKind::Fact, &["mango"], "wrong")
                )
                .unwrap()
        );
        assert!(reopened.entries(BETA).unwrap().is_empty());
        assert!(reopened.windows(BETA).unwrap().recent.is_empty());
        assert!(
            reopened
                .windows(NotebookScope::Household)
                .unwrap()
                .recent
                .is_empty()
        );
        assert_eq!(
            reopened.entries(NotebookScope::Household).unwrap()[0].source,
            "shared-turn"
        );
        let result = reopened.lookup(ALPHA, &["mango".into()], false).unwrap();
        assert_eq!(result.entries[0].source, "private-turn");
        assert_eq!(result.entries[0].unix_time, -1);
        assert_eq!(
            reopened.lookup(ALPHA, &[], true).unwrap().turns[0].text,
            "private original"
        );
    }

    #[test]
    fn corrections_erase_original_quotes_and_multilingual_alias_chains() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.json");
        let notebook = Notebook::open(&path).unwrap();
        notebook
            .record(
                ALPHA,
                entry(NotebookKind::Favorite, &["מָנְגּוֹ", "mango"], "confirmed"),
            )
            .unwrap();
        notebook
            .record(
                ALPHA,
                entry(NotebookKind::Listening, &["манго", "mango"], "listened"),
            )
            .unwrap();
        notebook
            .record_turn(ALPHA, turn("old description without the name", "confirmed"))
            .unwrap();
        notebook
            .record_turn(ALPHA, turn("Еще манго", "conversation"))
            .unwrap();
        notebook
            .record_turn(
                ALPHA,
                turn("The word mangosteen is different.", "unrelated"),
            )
            .unwrap();
        assert_eq!(
            notebook
                .lookup(ALPHA, &["מנגו".into()], false)
                .unwrap()
                .entries
                .len(),
            1
        );
        assert!(
            notebook
                .correct(
                    ALPHA,
                    "מנגו",
                    entry(NotebookKind::Favorite, &["pear", "אגס"], "corrected")
                )
                .unwrap()
        );
        let reopened = Notebook::open(&path).unwrap();
        assert_eq!(
            reopened
                .entries(ALPHA)
                .unwrap()
                .iter()
                .map(|item| item.source.as_str())
                .collect::<Vec<_>>(),
            ["corrected"]
        );
        assert_eq!(
            reopened.windows(ALPHA).unwrap().recent,
            [turn("The word mangosteen is different.", "unrelated")]
        );
        assert_eq!(reopened.forget(ALPHA, "PEAR").unwrap(), 1);
        assert!(
            reopened
                .lookup(
                    ALPHA,
                    &["агруша".into(), "mango".into(), "אגס".into()],
                    false
                )
                .unwrap()
                .entries
                .is_empty()
        );
    }

    #[test]
    fn listening_diversity_and_scope_bounds_survive_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.json");
        let notebook = Notebook::open(&path).unwrap();
        notebook
            .record(
                ALPHA,
                entry(NotebookKind::Favorite, &["subject 0"], "favorite"),
            )
            .unwrap();
        notebook
            .record(
                ALPHA,
                entry(NotebookKind::Mention, &["subject 0"], "ordinary"),
            )
            .unwrap();
        for index in 0..=ENTRIES_PER_KIND {
            let subject = format!("subject {index}");
            notebook
                .record(
                    ALPHA,
                    entry(NotebookKind::Listening, &[&subject], "listened"),
                )
                .unwrap();
        }
        let newest = format!("subject {ENTRIES_PER_KIND}");
        notebook
            .record(
                ALPHA,
                entry(NotebookKind::Listening, &[&newest, "חדש"], "replay"),
            )
            .unwrap();
        for index in 0..RECENT_TURNS + LONGER_TURNS + 4 {
            let source = format!("turn-{index}");
            notebook
                .record_turn(ALPHA, turn("original", &source))
                .unwrap();
        }

        let reopened = Notebook::open(&path).unwrap();
        let listening = reopened.recent_listening(ALPHA).unwrap();
        assert_eq!(listening.len(), ENTRIES_PER_KIND);
        assert_eq!(listening[0].source, "replay");
        assert!(listening.iter().all(|item| item.aliases != ["subject 0"]));
        let same_subject = reopened
            .lookup(ALPHA, &["subject 0".into()], false)
            .unwrap();
        assert_eq!(same_subject.entries.len(), 2);
        assert!(
            same_subject
                .entries
                .iter()
                .any(|item| item.kind == NotebookKind::Favorite)
        );
        let windows = reopened.windows(ALPHA).unwrap();
        assert_eq!(windows.recent.len(), RECENT_TURNS);
        assert_eq!(windows.longer.len(), LONGER_TURNS);
        assert_eq!(windows.longer.last().unwrap().source, "turn-4");
        assert!(
            reopened
                .lookup(ALPHA, &["orig".into()], false)
                .unwrap()
                .turns
                .is_empty()
        );
    }

    #[test]
    fn duplicate_sources_cannot_rewrite_original_text() {
        let directory = tempfile::tempdir().unwrap();
        let notebook = Notebook::open(&directory.path().join("memory.json")).unwrap();
        let original = turn("Original wording", "turn-1");
        notebook.record_turn(ALPHA, original.clone()).unwrap();
        assert!(matches!(
            notebook.record_turn(ALPHA, turn("New wording", "turn-1")),
            Err(NotebookError::Invalid)
        ));
        notebook.record_turn(ALPHA, original.clone()).unwrap();
        assert_eq!(notebook.windows(ALPHA).unwrap().recent, [original]);
    }

    #[test]
    fn invalid_input_and_corrupt_restore_fail_closed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.json");
        let notebook = Notebook::open(&path).unwrap();
        let mut invalid = entry(NotebookKind::Fact, &["mango"], "source");
        invalid.summary_he = "Only English".into();
        assert!(matches!(
            notebook.record(ALPHA, invalid),
            Err(NotebookError::Invalid)
        ));
        assert!(matches!(
            notebook.record_turn(ALPHA, turn("abc\u{202e}xyz", "source")),
            Err(NotebookError::Invalid)
        ));
        assert!(matches!(
            notebook.entries(NotebookScope::Personal("../household")),
            Err(NotebookError::Invalid)
        ));
        assert!(!path.exists());
        let corrupt = br#"{"version":4,"household":{"entries":[],"turns":[]},"personal":{}}"#;
        write_file_atomic_durable(&path, corrupt, 0o600).unwrap();
        assert!(matches!(Notebook::open(&path), Err(NotebookError::Invalid)));
        assert!(
            notebook
                .record(ALPHA, entry(NotebookKind::Fact, &["mango"], "source"))
                .is_err()
        );
        assert_eq!(fs::read(path).unwrap(), corrupt);
    }

    #[cfg(unix)]
    #[test]
    fn notebook_uses_private_mode_and_rejects_links_and_public_restore() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.json");
        let link = directory.path().join("link");
        let hard_link = directory.path().join("hard-link");
        let notebook = Notebook::open(&path).unwrap();
        notebook.record_turn(ALPHA, turn("test", "turn-1")).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        symlink(&path, &link).unwrap();
        assert!(matches!(
            Notebook::open(&link),
            Err(NotebookError::Permissions)
        ));
        fs::hard_link(&path, &hard_link).unwrap();
        assert!(matches!(
            Notebook::open(&path),
            Err(NotebookError::Permissions)
        ));
        fs::remove_file(&hard_link).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            Notebook::open(&path),
            Err(NotebookError::Permissions)
        ));
    }
}
