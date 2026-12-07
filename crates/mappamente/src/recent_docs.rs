//! User-local list of recently opened maps.
//!
//! Like `ui_prefs.rs`, this stores only small UI state in the platform config
//! directory: paths, titles and access times. It never stores map data or API
//! keys, and it never writes next to `.mappa` files. Removing an entry here
//! only edits the list: the map on disk is left untouched.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::ConfigDir;
use crate::file_watch::same_path;

/// Maximum number of documents kept in the launcher list.
pub const MAX_RECENT_DOCS: usize = 12;

/// One entry in the recent-documents list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentDoc {
    /// Absolute path of the document.
    #[serde(with = "path_as_string")]
    pub path: PathBuf,
    /// Document title captured when it was opened or saved.
    pub title: String,
    /// Unix timestamp in milliseconds of the last open/save.
    pub opened_at: u64,
}

impl RecentDoc {
    /// Whether the document still exists and is a regular file. A missing or
    /// unreadable path stays in the list so the user can remove it explicitly.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.path.is_file()
    }
}

/// Persisted recent documents, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecentDocs {
    entries: Vec<RecentDoc>,
}

impl RecentDocs {
    /// Loads the list from `config`, falling back to an empty one on any error.
    #[must_use]
    pub fn load_in(config: Option<&ConfigDir>) -> Self {
        let Some(path) = config.map(|dir| dir.file("recent.json")) else {
            return Self::default();
        };
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut docs = Self::from_json(&text).unwrap_or_default();
        docs.normalize();
        docs
    }

    /// Saves the list to `config`. Filesystem errors are intentionally ignored:
    /// the launcher must never block because of a config directory problem.
    pub fn save_in(&self, config: Option<&ConfigDir>) {
        let Some(path) = config.map(|dir| dir.file("recent.json")) else {
            return;
        };
        if let Some(parent) = path.parent()
            && fs::create_dir_all(parent).is_err()
        {
            return;
        }
        let _ = fs::write(path, self.to_json());
    }

    /// Number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the list is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Entry at `index`, if present.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&RecentDoc> {
        self.entries.get(index)
    }

    /// Records `path` as the most recent document, replacing any earlier entry
    /// for the same file and updating its title. Returns whether it changed.
    pub fn remember(&mut self, path: &Path, title: &str) -> bool {
        let Some(path) = absolute(path) else {
            return false;
        };
        let before = self.entries.clone();
        self.entries.retain(|entry| !same_path(&entry.path, &path));
        self.entries.insert(
            0,
            RecentDoc {
                path,
                title: title.to_owned(),
                opened_at: now_ms(),
            },
        );
        self.trim();
        self.entries != before
    }

    /// Forgets `path` without touching the document on disk.
    pub fn forget(&mut self, path: &Path) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| !same_path(&entry.path, path));
        before != self.entries.len()
    }

    /// Removes the entry at `index` without touching the document on disk.
    pub fn remove(&mut self, index: usize) -> bool {
        if index >= self.entries.len() {
            return false;
        }
        self.entries.remove(index);
        true
    }

    fn trim(&mut self) {
        self.entries.truncate(MAX_RECENT_DOCS);
    }

    /// Restores ordering, removes duplicates and enforces the cap after load.
    /// Entries loaded from a hand-edited or older file may still be relative;
    /// they are made absolute here so they work from any working directory.
    fn normalize(&mut self) {
        let mut entries = std::mem::take(&mut self.entries);
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.opened_at));
        let mut unique = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some(path) = absolute(&entry.path) else {
                continue;
            };
            if unique
                .iter()
                .any(|kept: &RecentDoc| same_path(&kept.path, &path))
            {
                continue;
            }
            unique.push(RecentDoc { path, ..entry });
        }
        unique.truncate(MAX_RECENT_DOCS);
        self.entries = unique;
    }

    fn to_json(&self) -> String {
        serde_json::to_string_pretty(&self.entries).unwrap_or_default()
    }

    fn from_json(text: &str) -> Option<Self> {
        let entries: Vec<RecentDoc> = serde_json::from_str(text).ok()?;
        Some(Self { entries })
    }

    #[cfg(test)]
    fn get_mut_for_test(&mut self, index: usize) -> &mut RecentDoc {
        &mut self.entries[index]
    }
}

/// Converts a path to an absolute one, so entries stay valid regardless of the
/// working directory Mappamente was launched from.
fn absolute(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() {
        return None;
    }
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    std::env::current_dir().ok().map(|dir| dir.join(path))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

/// Paths are stored as strings so a non-UTF-8 path degrades to a lossy entry
/// instead of making the whole file fail to serialize.
mod path_as_string {
    use std::path::{Path, PathBuf};

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(path: &Path, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&path.to_string_lossy())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<PathBuf, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        Ok(PathBuf::from(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_directory(label: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-recent-{label}-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn touch(directory: &Path, name: &str) -> PathBuf {
        let path = directory.join(name);
        fs::write(&path, "{}").unwrap();
        path
    }

    #[test]
    fn remember_dedupes_and_moves_to_front() {
        let directory = temporary_directory("remember");
        let first = touch(&directory, "first.mappa");
        let second = touch(&directory, "second.mappa");

        let mut docs = RecentDocs::default();
        assert!(docs.remember(&first, "First"));
        assert!(docs.remember(&second, "Second"));
        assert_eq!(docs.len(), 2);
        assert_eq!(docs.get(0).unwrap().path, second);
        assert!(docs.remember(&first, "Renamed"));
        assert_eq!(docs.len(), 2);
        assert_eq!(docs.get(0).unwrap().path, first);
        assert_eq!(docs.get(0).unwrap().title, "Renamed");

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn cap_is_enforced() {
        let directory = temporary_directory("cap");
        let mut docs = RecentDocs::default();
        for index in 0..MAX_RECENT_DOCS + 3 {
            let path = touch(&directory, &format!("map-{index}.mappa"));
            docs.remember(&path, "Ignored title");
            fs::remove_file(&path).unwrap();
        }
        assert_eq!(docs.len(), MAX_RECENT_DOCS);
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn forget_and_remove_leave_the_file_untouched() {
        let directory = temporary_directory("remove");
        let first = touch(&directory, "first.mappa");
        let second = touch(&directory, "second.mappa");
        let mut docs = RecentDocs::default();
        docs.remember(&first, "First");
        docs.remember(&second, "Second");

        assert!(docs.forget(&first));
        assert!(!docs.forget(&second.with_file_name("missing.mappa")));
        assert_eq!(docs.len(), 1);
        assert_eq!(docs.get(0).unwrap().path, second);
        assert!(first.is_file());

        assert!(docs.remove(0));
        assert!(docs.is_empty());
        assert!(!docs.remove(0));
        assert!(second.is_file());

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn save_as_replaces_the_old_path_without_duplicates() {
        let directory = temporary_directory("save-as");
        let old = touch(&directory, "old.mappa");
        let new = touch(&directory, "new.mappa");
        let mut docs = RecentDocs::default();
        docs.remember(&old, "Map");

        // Mirrors `on_save_success` when Save As writes to a different path.
        assert!(docs.forget(&old));
        assert!(docs.remember(&new, "Map"));
        assert_eq!(docs.len(), 1);
        assert_eq!(docs.get(0).unwrap().path, new);
        assert!(old.is_file());

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn availability_follows_the_disk() {
        let directory = temporary_directory("available");
        let path = touch(&directory, "map.mappa");
        let mut docs = RecentDocs::default();
        docs.remember(&path, "Map");
        assert!(docs.get(0).unwrap().is_available());
        fs::remove_file(&path).unwrap();
        assert!(!docs.get(0).unwrap().is_available());
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn json_round_trip_and_normalization() {
        let directory = temporary_directory("json");
        let first = touch(&directory, "first.mappa");
        let second = touch(&directory, "with spaces ü.mappa");

        let mut docs = RecentDocs::default();
        docs.remember(&first, "First");
        // Force a deterministic ordering for the round-trip check.
        docs.get_mut_for_test(0).opened_at = 1;
        docs.remember(&second, "Second");
        let text = docs.to_json();
        let loaded = RecentDocs::from_json(&text).unwrap();
        assert_eq!(loaded, docs);

        // A duplicated path is collapsed, newest wins.
        let duplicated = format!(
            "[{},{},{}]",
            serde_json::to_string(docs.get(0).unwrap()).unwrap(),
            serde_json::to_string(docs.get(1).unwrap()).unwrap(),
            serde_json::to_string(docs.get(0).unwrap()).unwrap()
        );
        let mut loaded = RecentDocs::from_json(&duplicated).unwrap();
        loaded.normalize();
        assert_eq!(loaded.len(), 2);

        assert!(RecentDocs::from_json("not json").is_none());
        assert!(RecentDocs::from_json("[]").unwrap().is_empty());
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn recent_docs_round_trip_in_an_explicit_directory() {
        let directory = temporary_directory("config-roundtrip");
        let map = touch(&directory, "map.mappa");
        let config = ConfigDir::new(&directory);
        let mut docs = RecentDocs::default();
        assert!(docs.remember(&map, "Map"));

        docs.save_in(Some(&config));
        let loaded = RecentDocs::load_in(Some(&config));

        assert_eq!(loaded, docs);
        assert!(directory.join("recent.json").is_file());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn missing_config_directory_yields_an_empty_list() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-recent-missing-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        let config = ConfigDir::new(&directory);
        assert!(RecentDocs::load_in(Some(&config)).is_empty());
        assert!(!directory.exists());
        assert!(RecentDocs::load_in(None).is_empty());
    }

    #[test]
    fn relative_paths_become_absolute() {
        // `remember` resolves against the working directory of the process
        // that opened the file (CLI cwd, or the path Explorer passed as argv).
        let cwd = std::env::current_dir().unwrap();
        let mut docs = RecentDocs::default();
        assert!(docs.remember(Path::new("map.mappa"), "Relative"));
        assert_eq!(docs.get(0).unwrap().path, cwd.join("map.mappa"));
        assert!(!docs.remember(Path::new(""), "Empty"));
    }

    #[test]
    fn loading_resolves_relative_paths_from_the_current_directory_without_duplicates() {
        // A hand-edited or older list can hold relative spellings. On load they
        // are resolved from the launch directory and collapsed into one entry.
        let cwd = std::env::current_dir().unwrap();
        let text = serde_json::to_string(&[
            RecentDoc {
                path: PathBuf::from("map.mappa"),
                title: "Old".to_owned(),
                opened_at: 1,
            },
            RecentDoc {
                path: PathBuf::from("./map.mappa"),
                title: "Alias".to_owned(),
                opened_at: 2,
            },
        ])
        .unwrap();
        let mut docs = RecentDocs::from_json(&text).unwrap();
        docs.normalize();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs.get(0).unwrap().path, cwd.join("map.mappa"));
        assert_eq!(docs.get(0).unwrap().title, "Alias");
    }

    #[test]
    fn absolute_paths_survive_loading_verbatim() {
        // An absolute path is stored as-is, so it stays valid after a restart
        // from any working directory.
        let directory = temporary_directory("absolute");
        let path = touch(&directory, "map.mappa");
        let text = serde_json::to_string(&[RecentDoc {
            path: path.clone(),
            title: "Map".to_owned(),
            opened_at: 7,
        }])
        .unwrap();
        let mut docs = RecentDocs::from_json(&text).unwrap();
        docs.normalize();
        assert_eq!(docs.get(0).unwrap().path, path);
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn moved_file_is_unavailable_removable_and_never_duplicated() {
        let directory = temporary_directory("moved");
        let old = touch(&directory, "before.mappa");
        let moved = directory.join("after.mappa");
        let mut docs = RecentDocs::default();
        assert!(docs.remember(&old, "Map"));
        assert!(docs.get(0).unwrap().is_available());

        // Explorer-style move: the old path is gone, the document is not.
        fs::rename(&old, &moved).unwrap();
        assert!(!docs.get(0).unwrap().is_available());
        assert!(moved.is_file());

        // Opening the moved copy adds one entry, not a duplicate of the old one.
        assert!(docs.remember(&moved, "Map"));
        assert_eq!(docs.len(), 2);
        assert_eq!(docs.get(0).unwrap().path, moved);
        assert_eq!(docs.get(1).unwrap().path, old);

        // The stale entry can be removed without deleting the moved document.
        assert!(docs.forget(&old));
        assert_eq!(docs.len(), 1);
        assert!(
            docs.entries
                .iter()
                .all(|entry| !same_path(&entry.path, &old))
        );
        assert!(moved.is_file());

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn loading_normalizes_relative_duplicates_and_enforces_the_cap() {
        let directory = temporary_directory("normalize");
        let cwd = std::env::current_dir().unwrap();
        let newest = (MAX_RECENT_DOCS + 4) as u64;
        let mut entries: Vec<RecentDoc> = (0..=newest)
            .map(|index| RecentDoc {
                path: directory.join(format!("map-{index}.mappa")),
                title: format!("Map {index}"),
                opened_at: index,
            })
            .collect();
        // A relative spelling of an existing entry must collapse into it, with
        // the newest timestamp winning. An empty path is dropped entirely.
        entries.push(RecentDoc {
            path: PathBuf::new(),
            title: "Empty".to_owned(),
            opened_at: u64::MAX,
        });
        entries.push(RecentDoc {
            path: PathBuf::from("map.mappa"),
            title: "Relative".to_owned(),
            opened_at: newest + 1,
        });
        entries.push(RecentDoc {
            path: cwd.join("map.mappa"),
            title: "Absolute".to_owned(),
            opened_at: newest,
        });
        let text = serde_json::to_string(&entries).unwrap();
        let mut loaded = RecentDocs::from_json(&text).unwrap();
        loaded.normalize();

        assert_eq!(loaded.len(), MAX_RECENT_DOCS);
        assert_eq!(loaded.get(0).unwrap().path, cwd.join("map.mappa"));
        assert_eq!(loaded.get(0).unwrap().title, "Relative");
        assert!(
            loaded
                .entries
                .iter()
                .all(|entry| !same_path(&entry.path, &PathBuf::new()))
        );
        fs::remove_dir_all(&directory).unwrap();
    }
}
