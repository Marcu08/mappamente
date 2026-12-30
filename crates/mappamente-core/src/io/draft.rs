//! Draft snapshots for untitled documents.
//!
//! A new map has no path until the user saves it, so the sibling recovery
//! snapshot used for saved documents cannot protect it. While an untitled
//! document is dirty the GUI writes a single draft file in the user config
//! directory. It is only read on startup to offer a restore; it is never
//! written next to map files.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::io;
use crate::io::json;
use crate::model::MindMap;

/// File name of the single untitled draft inside the config directory.
pub const DRAFT_FILE_NAME: &str = "draft.mappa";

/// Returns the draft path inside `config_dir`.
#[must_use]
pub fn draft_path(config_dir: &Path) -> PathBuf {
    config_dir.join(DRAFT_FILE_NAME)
}

/// Writes `map` atomically as the current untitled draft.
///
/// The config directory is created on demand. The native format validation
/// runs before anything is written, so a corrupt draft is never produced.
pub fn write_draft(config_dir: &Path, map: &MindMap) -> Result<()> {
    fs::create_dir_all(config_dir)?;
    let text = json::to_string(map)?;
    json::write_atomic(&draft_path(config_dir), text.as_bytes())
}

/// Reads the untitled draft, if any.
///
/// A missing, oversized, malformed or invalid draft is ignored (`Ok(None)`) so
/// a damaged file cannot prevent startup or block a newer draft.
pub fn read_draft(config_dir: &Path) -> Result<Option<MindMap>> {
    let path = draft_path(config_dir);
    match fs::metadata(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    if io::ensure_file_size(&path).is_err() {
        return Ok(None);
    }
    let Ok(text) = fs::read_to_string(&path) else {
        return Ok(None);
    };
    match json::from_str(&text) {
        Ok(map) => Ok(Some(map)),
        Err(_) => Ok(None),
    }
}

/// Removes the untitled draft, if present.
pub fn cleanup_draft(config_dir: &Path) -> Result<()> {
    match fs::remove_file(draft_path(config_dir)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MindMap;

    fn temp_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "mappamente-draft-{label}-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn draft_round_trip_and_cleanup() {
        let dir = temp_dir("roundtrip");
        assert_eq!(read_draft(&dir).unwrap(), None);

        let mut map = MindMap::new("Draft", "Root");
        let root = map.root.id.clone();
        map.add_child(&root, "Unsaved branch").unwrap();
        write_draft(&dir, &map).unwrap();

        assert_eq!(read_draft(&dir).unwrap(), Some(map));
        cleanup_draft(&dir).unwrap();
        assert_eq!(read_draft(&dir).unwrap(), None);
        // Removing an absent draft is not an error.
        cleanup_draft(&dir).unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn draft_creates_a_missing_config_directory() {
        let parent = temp_dir("missing-parent");
        let dir = parent.join("nested").join("config");
        let map = MindMap::new("Draft", "Root");
        write_draft(&dir, &map).unwrap();
        assert_eq!(read_draft(&dir).unwrap(), Some(map));
        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn invalid_or_oversized_draft_is_ignored() {
        let dir = temp_dir("invalid");
        let path = draft_path(&dir);

        fs::write(&path, "not json").unwrap();
        assert_eq!(read_draft(&dir).unwrap(), None);

        fs::write(&path, r#"{"version": 99}"#).unwrap();
        assert_eq!(read_draft(&dir).unwrap(), None);

        let file = fs::File::create(&path).unwrap();
        file.set_len(io::MAX_MAP_FILE_BYTES + 1).unwrap();
        drop(file);
        assert_eq!(read_draft(&dir).unwrap(), None);

        let _ = fs::remove_dir_all(&dir);
    }
}
