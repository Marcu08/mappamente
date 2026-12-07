//! Crash-recovery snapshots for `.mappa` documents.
//!
//! While the user is editing, a recovery file is written periodically and after
//! significant changes. If the application closes unexpectedly, the next open
//! can detect a newer recovery snapshot and offer to restore it.
//!
//! Recovery files are siblings of the original document so they stay associated
//! with it and are easy to locate. They are written atomically and removed
//! after a successful save.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::io::json;
use crate::model::MindMap;

/// Version of the recovery envelope. Independent of the map file version.
const RECOVERY_VERSION: u32 = 1;

/// Metadata + document stored in a recovery file.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Recovery {
    /// Envelope version.
    pub version: u32,
    /// Path of the document this recovery belongs to.
    pub original_path: PathBuf,
    /// `modified_at` of the document when the recovery snapshot was taken.
    pub saved_modified_at: u64,
    /// Content revision of the original source captured by the caller.
    ///
    /// Markdown outlines have a content-hash revision instead of a reliable
    /// `modified_at`. Snapshots without this value are native or unverifiable;
    /// unverifiable Markdown snapshots are never offered for restoration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<u64>,
    /// Unix timestamp in milliseconds when the recovery file was written.
    pub recovered_at: u64,
    /// The recovered document.
    pub map: MindMap,
}

/// A recovery candidate together with the saved file it belongs to.
#[derive(Clone, Debug)]
pub struct RecoveryCandidate {
    /// Path of the recovery file.
    pub recovery_path: PathBuf,
    /// Path of the original document.
    pub original_path: PathBuf,
    /// Document stored in the recovery file.
    pub map: MindMap,
    /// `modified_at` recorded in the recovery file.
    pub saved_modified_at: u64,
    /// Revision of the original native file when this candidate was read.
    /// `None` means the file was missing at that time or the source is a
    /// Markdown outline, whose revision is stored in [`Self::source_revision`].
    pub disk_modified_at: Option<u64>,
    /// Content revision of the Markdown source captured in the recovery.
    /// `None` for native documents and unverifiable snapshots.
    pub source_revision: Option<u64>,
    /// When the recovery file was written.
    pub recovered_at: u64,
}

/// Returns the recovery-file path for a given document path.
#[must_use]
pub fn recovery_path(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("map");
    parent.join(format!(".{name}.mappamente-recovery"))
}

/// Writes a recovery snapshot for `path` without a source revision.
///
/// This preserves the native format and is suitable for `.mappa` documents.
/// Markdown callers should use [`write_recovery_with_source_revision`], because
/// a Markdown snapshot without its source content revision cannot be verified
/// and will not be offered by [`read_recovery`].
pub fn write_recovery(path: &Path, map: &MindMap) -> Result<()> {
    write_recovery_with_source_revision(path, map, None)
}

/// Writes a recovery snapshot together with the revision of the source it was
/// based on.
///
/// For Markdown the revision must be the content hash of the source at the
/// time the in-memory document was based on it. For native documents callers
/// pass `None`; native recovery keeps using `saved_modified_at`.
pub fn write_recovery_with_source_revision(
    path: &Path,
    map: &MindMap,
    source_revision: Option<u64>,
) -> Result<()> {
    let recovery = recovery_path(path);
    let candidate = Recovery {
        version: RECOVERY_VERSION,
        original_path: path.to_path_buf(),
        saved_modified_at: map.modified_at,
        source_revision,
        recovered_at: crate::model::now_ms(),
        map: map.clone(),
    };
    let text = json::to_string_deep(&candidate)?;
    json::write_atomic(&recovery, text.as_bytes())
}

/// Reads and validates a recovery file.
///
/// Native snapshots are offered only when `saved_modified_at` is newer than
/// the saved file. Markdown snapshots are offered only when their recorded
/// source content revision matches the current source; a missing source is
/// accepted because the snapshot may be the only remaining copy. Malformed or
/// unverifiable snapshots return `Ok(None)`.
pub fn read_recovery(path: &Path) -> Result<Option<RecoveryCandidate>> {
    let recovery = recovery_path(path);
    if !recovery.exists() {
        return Ok(None);
    }

    let markdown = is_markdown_path(path);
    // Native uses the saved `modified_at`, read under the shared advisory lock.
    // Markdown is validated by its content revision after the envelope is
    // parsed. A missing native file is treated as zero by the historical code.
    let saved_modified_at = if !markdown && path.exists() {
        json::modified_at(path).unwrap_or(0)
    } else {
        0
    };
    let disk_modified_at = if !markdown && path.exists() {
        Some(saved_modified_at)
    } else {
        None
    };

    // A recovery snapshot embeds a full document: apply the same size bound as
    // the native format before reading it into memory.
    crate::io::ensure_file_size(&recovery)?;
    let text = fs::read_to_string(&recovery)?;
    // Deep documents are valid here too, so use the heap-backed deserializer
    // instead of serde_json's default 128-level recursion limit.
    let candidate: Recovery = match json::from_str_deep(&text) {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    if candidate.version != RECOVERY_VERSION {
        return Ok(None);
    }
    if candidate.original_path != path {
        return Ok(None);
    }
    candidate.map.validate()?;

    if markdown {
        let Some(snapshot_revision) = candidate.source_revision else {
            // A Markdown snapshot without a content revision cannot be proven
            // current. Ignoring it avoids presenting stale content as newer.
            return Ok(None);
        };
        match crate::io::content_revision(path) {
            Ok(current) if current == snapshot_revision => {}
            Ok(_) => return Ok(None),
            Err(crate::error::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            }
            Err(_) => return Ok(None),
        }
    } else if candidate.saved_modified_at <= saved_modified_at {
        return Ok(None);
    }

    Ok(Some(RecoveryCandidate {
        recovery_path: recovery,
        original_path: path.to_path_buf(),
        map: candidate.map,
        saved_modified_at: candidate.saved_modified_at,
        disk_modified_at,
        source_revision: candidate.source_revision,
        recovered_at: candidate.recovered_at,
    }))
}

fn is_markdown_path(path: &Path) -> bool {
    matches!(
        crate::io::extension(path).as_deref(),
        Some("md" | "markdown")
    )
}

/// Removes the recovery file for `path`, if any.
pub fn cleanup_recovery(path: &Path) -> Result<()> {
    let recovery = recovery_path(path);
    if recovery.exists() {
        fs::remove_file(&recovery)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MindMap;

    fn temp_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "mappamente-recovery-{label}-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn recovery_path_is_a_sibling() {
        let path = Path::new("/tmp/maps/ideas.mappa");
        assert_eq!(
            recovery_path(path),
            Path::new("/tmp/maps/.ideas.mappa.mappamente-recovery")
        );
    }

    #[test]
    fn write_and_read_recovery() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("map.mappa");
        let mut map = MindMap::new("Test", "Root");
        let root = map.root.id.clone();
        map.add_child(&root, "Child").unwrap();
        json::save(&path, &map).unwrap();

        let mut edited = map.clone();
        edited
            .edit(|draft| {
                draft.title = "Changed".to_owned();
                draft.add_child(&root, "Another").map(|_| ())
            })
            .unwrap();

        write_recovery(&path, &edited).unwrap();
        let candidate = read_recovery(&path)
            .unwrap()
            .expect("recovery should exist");
        assert_eq!(candidate.map, edited);
        assert_eq!(candidate.saved_modified_at, edited.modified_at);
        assert_eq!(candidate.source_revision, None);

        cleanup_recovery(&path).unwrap();
        assert!(read_recovery(&path).unwrap().is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn outdated_recovery_is_ignored() {
        let dir = temp_dir("outdated");
        let path = dir.join("map.mappa");
        let mut map = MindMap::new("Test", "Root");
        map.add_child(&map.root.id.clone(), "Child").unwrap();
        json::save(&path, &map).unwrap();

        // Recovery of the exact same document is not newer.
        write_recovery(&path, &map).unwrap();
        assert!(read_recovery(&path).unwrap().is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_newer_than_saved_file_is_detected() {
        let dir = temp_dir("newer");
        let path = dir.join("map.mappa");
        let mut map = MindMap::new("Test", "Root");
        map.add_child(&map.root.id.clone(), "Child").unwrap();
        json::save(&path, &map).unwrap();

        let mut edited = map.clone();
        edited
            .edit(|draft| {
                draft.title = "Changed".to_owned();
                Ok(())
            })
            .unwrap();
        write_recovery(&path, &edited).unwrap();

        let candidate = read_recovery(&path)
            .unwrap()
            .expect("recovery should be newer");
        assert_eq!(candidate.map, edited);

        // After the saved file catches up, the recovery is no longer offered.
        json::save(&path, &edited).unwrap();
        assert!(read_recovery(&path).unwrap().is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_is_offered_when_the_saved_file_is_missing() {
        let dir = temp_dir("missing-saved");
        let path = dir.join("map.mappa");
        let mut map = MindMap::new("Test", "Root");
        map.add_child(&map.root.id.clone(), "Child").unwrap();
        json::save(&path, &map).unwrap();

        let mut edited = map.clone();
        edited
            .edit(|draft| {
                draft.title = "Changed".to_owned();
                Ok(())
            })
            .unwrap();
        write_recovery(&path, &edited).unwrap();

        fs::remove_file(&path).unwrap();
        let candidate = read_recovery(&path)
            .unwrap()
            .expect("recovery should exist");
        assert_eq!(candidate.map, edited);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_recovery_is_ignored() {
        let dir = temp_dir("invalid");
        let path = dir.join("map.mappa");
        fs::write(&path, "{}").unwrap();
        let recovery = recovery_path(&path);
        fs::write(&recovery, "not json").unwrap();
        assert!(read_recovery(&path).unwrap().is_none());

        fs::write(&recovery, r#"{"version": 99}"#).unwrap();
        assert!(read_recovery(&path).unwrap().is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_with_trailing_data_is_ignored() {
        let dir = temp_dir("trailing");
        let path = dir.join("map.mappa");
        let mut map = MindMap::new("Test", "Root");
        map.add_child(&map.root.id.clone(), "Child").unwrap();
        json::save(&path, &map).unwrap();

        let mut edited = map.clone();
        edited
            .edit(|draft| {
                draft.title = "Changed".to_owned();
                Ok(())
            })
            .unwrap();
        write_recovery(&path, &edited).unwrap();

        let recovery = recovery_path(&path);
        let text = fs::read_to_string(&recovery).unwrap();
        fs::write(&recovery, format!("{text} garbage")).unwrap();

        // The public API must not expose a snapshot whose JSON has trailing data.
        assert!(read_recovery(&path).unwrap().is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn markdown_recovery_is_offered_when_source_revision_matches() {
        let dir = temp_dir("markdown-current");
        let path = dir.join("map.md");
        fs::write(&path, "- Root\n  - Child\n").unwrap();
        let source_revision = crate::io::content_revision(&path).unwrap();
        let recovered = MindMap::new("Recovered", "Root");

        write_recovery_with_source_revision(&path, &recovered, Some(source_revision)).unwrap();

        let candidate = read_recovery(&path)
            .unwrap()
            .expect("the unchanged Markdown source should accept the snapshot");
        assert_eq!(candidate.map, recovered);
        assert_eq!(candidate.source_revision, Some(source_revision));
        assert_eq!(candidate.disk_modified_at, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn markdown_recovery_is_ignored_after_source_changes() {
        let dir = temp_dir("markdown-changed");
        let path = dir.join("map.md");
        fs::write(&path, "- Root\n  - Original\n").unwrap();
        let source_revision = crate::io::content_revision(&path).unwrap();
        let recovered = MindMap::new("Recovered", "Root");

        write_recovery_with_source_revision(&path, &recovered, Some(source_revision)).unwrap();
        fs::write(&path, "- Root\n  - Changed externally\n").unwrap();

        assert!(read_recovery(&path).unwrap().is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn markdown_recovery_is_offered_when_the_source_is_missing() {
        let dir = temp_dir("markdown-missing");
        let path = dir.join("map.md");
        fs::write(&path, "- Root\n  - Original\n").unwrap();
        let source_revision = crate::io::content_revision(&path).unwrap();
        let recovered = MindMap::new("Recovered", "Root");

        write_recovery_with_source_revision(&path, &recovered, Some(source_revision)).unwrap();
        fs::remove_file(&path).unwrap();

        let candidate = read_recovery(&path)
            .unwrap()
            .expect("a missing source must not discard the recovery");
        assert_eq!(candidate.source_revision, Some(source_revision));
        assert_eq!(candidate.disk_modified_at, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn markdown_recovery_without_source_revision_is_ignored() {
        let dir = temp_dir("markdown-unverifiable");
        let path = dir.join("map.md");
        fs::write(&path, "- Root\n  - Child\n").unwrap();
        let recovered = MindMap::new("Recovered", "Root");

        // The old two-argument writer leaves the Markdown revision unknown.
        write_recovery(&path, &recovered).unwrap();

        assert!(read_recovery(&path).unwrap().is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
