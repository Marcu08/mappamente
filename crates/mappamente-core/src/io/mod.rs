//! Reading and writing map files.

pub mod draft;
pub mod freemind;
pub mod json;
pub mod lock;
pub mod markdown;
pub mod opml;
pub mod recovery;
pub(crate) mod xml;

use std::fs;
use std::io::Read;
use std::path::Path;

use crate::error::{Error, Result};
use crate::io::lock::FileLock;
use crate::model::MindMap;

/// Maximum size of a map file accepted by [`load_path`] and
/// [`json::load`]. Keeps a malformed or hostile path from exhausting memory.
pub const MAX_MAP_FILE_BYTES: u64 = 5 * 1024 * 1024;

/// Rejects files larger than [`MAX_MAP_FILE_BYTES`] before reading them.
pub(crate) fn ensure_file_size(path: &Path) -> Result<()> {
    let size = fs::metadata(path)?.len();
    if size > MAX_MAP_FILE_BYTES {
        return Err(Error::FileTooLarge {
            size,
            limit: MAX_MAP_FILE_BYTES,
        });
    }
    Ok(())
}

/// Loads a map, choosing the format from the file extension.
///
/// Supported inputs: `.mappa`/`.json` (native), `.md`/`.markdown` (outline),
/// `.opml` (OPML 2.0) and `.mm` (FreeMind).
pub fn load_path(path: &Path) -> Result<MindMap> {
    load_path_with_revision(path).map(|(map, _)| map)
}

/// Loads a map together with the revision of the exact content it came from.
///
/// Native maps use their `modified_at` revision. Imported text formats
/// (Markdown, OPML, FreeMind) are read once; the same bytes are hashed and
/// parsed, so a concurrent write cannot attach the hash of one version to the
/// map of another.
pub fn load_path_with_revision(path: &Path) -> Result<(MindMap, u64)> {
    ensure_file_size(path)?;
    match extension(path).as_deref() {
        Some("mappa" | "json") => {
            let map = json::load(path)?;
            let revision = map.modified_at;
            Ok((map, revision))
        }
        Some(kind @ ("md" | "markdown" | "opml" | "mm")) => {
            let (bytes, revision) = read_bounded(path)?;
            let map = match kind {
                "md" | "markdown" => markdown_from_bytes(&bytes)?,
                "opml" => opml::from_opml(utf8_text(&bytes)?)?,
                _ => freemind::from_freemind(utf8_text(&bytes)?)?,
            };
            Ok((map, revision))
        }
        Some("svg") => Err(Error::Parse(
            "SVG is an export format; use a .mappa, .md, .opml or .mm file as input".to_owned(),
        )),
        Some(other) => Err(Error::Parse(format!(
            "unsupported input format: .{other} (expected .mappa, .json, .md, .markdown, .opml or .mm)"
        ))),
        None => Err(Error::Parse(
            "the input file has no extension; use .mappa, .json, .md, .markdown, .opml or .mm"
                .to_owned(),
        )),
    }
}

/// Returns the content revision of a file without parsing it.
///
/// The read is bounded to [`MAX_MAP_FILE_BYTES`] so a growing file cannot
/// bypass the limit between the metadata check and the read.
pub fn content_revision(path: &Path) -> Result<u64> {
    read_bounded(path).map(|(_, revision)| revision)
}

/// Reads at most one byte beyond the limit, then rejects the file. The extra
/// byte distinguishes an exact-limit file from one that grew during the read.
fn read_bounded(path: &Path) -> Result<(Vec<u8>, u64)> {
    let file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    if size > MAX_MAP_FILE_BYTES {
        return Err(Error::FileTooLarge {
            size,
            limit: MAX_MAP_FILE_BYTES,
        });
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(MAX_MAP_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MAP_FILE_BYTES {
        return Err(Error::FileTooLarge {
            size: bytes.len() as u64,
            limit: MAX_MAP_FILE_BYTES,
        });
    }
    let revision = content_hash(&bytes);
    Ok((bytes, revision))
}

/// Parses Markdown from the exact byte slice that was hashed by the caller.
fn markdown_from_bytes(bytes: &[u8]) -> Result<MindMap> {
    let text = std::str::from_utf8(bytes)
        .map_err(|error| Error::Parse(format!("Markdown is not valid UTF-8: {error}")))?;
    markdown::from_markdown(text)
}

fn utf8_text(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes)
        .map_err(|error| Error::Parse(format!("the document is not valid UTF-8: {error}")))
}

/// FNV-1a over the loaded bytes. The revision only has to be stable for the
/// lifetime of the process; it is never written to disk.
fn content_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

/// Saves a map, choosing the format from the file extension.
///
/// Supported outputs: `.mappa`/`.json` (native), `.md`/`.markdown` (lossy
/// outline), `.opml` (OPML 2.0) and `.mm` (FreeMind). SVG output is produced
/// by [`crate::export::svg`].
pub fn save_path(path: &Path, map: &MindMap) -> Result<()> {
    map.validate()?;
    let _lock = FileLock::exclusive(path)?;
    match extension(path).as_deref() {
        Some("mappa" | "json") => json::save_unlocked(path, map),
        Some("md" | "markdown") => {
            let text = markdown::to_markdown(map);
            json::write_atomic(path, text.as_bytes())
        }
        Some("opml") => {
            let text = opml::to_opml(map);
            json::write_atomic(path, text.as_bytes())
        }
        Some("mm") => {
            let text = freemind::to_freemind(map);
            json::write_atomic(path, text.as_bytes())
        }
        Some("svg") => Err(Error::Parse(
            "use `mappamente render` (or export::svg) to write SVG files".to_owned(),
        )),
        Some(other) => Err(Error::Parse(format!(
            "unsupported output format: .{other} (expected .mappa, .json, .md, .markdown, .opml or .mm)"
        ))),
        None => Err(Error::Parse(
            "the output file has no extension; use .mappa, .json, .md, .markdown, .opml or .mm"
                .to_owned(),
        )),
    }
}

/// Whether the extension is a readable map format.
#[must_use]
pub fn is_supported_map_file(path: &Path) -> bool {
    matches!(
        extension(path).as_deref(),
        Some("mappa" | "json" | "md" | "markdown" | "opml" | "mm")
    )
}

/// Lowercase extension without the dot.
#[must_use]
pub fn extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_directory(label: &str) -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-io-{label}-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn loads_and_saves_both_formats() {
        let directory = temporary_directory("formats");
        let mut map = MindMap::new("Formats", "Root");
        map.add_child(&map.root.id.clone(), "Child").unwrap();

        for name in ["map.mappa", "map.md"] {
            let path = directory.join(name);
            save_path(&path, &map).unwrap();
            let loaded = load_path(&path).unwrap();
            assert_eq!(loaded.outline(), map.outline(), "failed for {name}");
        }

        let markdown = fs::read_to_string(directory.join("map.md")).unwrap();
        assert!(markdown.starts_with("# Formats"));

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn unsupported_extensions_are_reported() {
        let directory = temporary_directory("unsupported");
        let path = directory.join("map.txt");
        let map = MindMap::new("Test", "Root");
        assert!(save_path(&path, &map).is_err());
        assert!(load_path(&path).is_err());
        assert!(!is_supported_map_file(&path));
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn svg_has_a_dedicated_hint() {
        let directory = temporary_directory("svg-hint");
        let map = MindMap::new("Test", "Root");
        let error = save_path(&directory.join("out.svg"), &map).unwrap_err();
        assert!(error.to_string().contains("mappamente render"));
        assert!(load_path(&directory.join("in.svg")).is_err());
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn detects_supported_files() {
        for path in ["a.mappa", "b.JSON", "c.md", "d.MARKDOWN", "e.opml", "f.mm"] {
            assert!(is_supported_map_file(Path::new(path)), "{path}");
        }
        assert!(!is_supported_map_file(Path::new("g.svg")));
        assert!(!is_supported_map_file(Path::new("h")));
    }

    #[test]
    fn opml_and_freemind_load_save_and_use_content_revisions() {
        let directory = temporary_directory("xml-formats");
        let source_md = directory.join("source.md");
        fs::write(&source_md, "- Root\n  - Child\n").unwrap();
        let map = load_path(&source_md).unwrap();

        for name in ["map.opml", "map.mm"] {
            let path = directory.join(name);
            save_path(&path, &map).unwrap();
            let (loaded, revision) = load_path_with_revision(&path).unwrap();
            assert_eq!(loaded.root.text, "Root", "{name}");
            assert_eq!(loaded.root.children[0].text, "Child", "{name}");
            assert_eq!(revision, content_revision(&path).unwrap(), "{name}");
        }
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn oversized_files_are_rejected_by_load_path() {
        let directory = temporary_directory("large");
        let path = directory.join("large.mappa");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_MAP_FILE_BYTES + 1).unwrap();
        drop(file);

        assert!(matches!(
            load_path(&path),
            Err(Error::FileTooLarge { size, limit })
                if size == MAX_MAP_FILE_BYTES + 1 && limit == MAX_MAP_FILE_BYTES
        ));

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn markdown_load_revision_matches_the_loaded_bytes() {
        let directory = temporary_directory("markdown-revision");
        let path = directory.join("map.md");
        fs::write(&path, "- Root\n  - Child\n").unwrap();

        let (map, revision) = load_path_with_revision(&path).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(revision, content_hash(&bytes));
        assert_eq!(map.root.text, "Root");
        assert_eq!(map.root.children[0].text, "Child");

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn markdown_parse_uses_the_exact_bytes_that_were_hashed() {
        let bytes = b"- Root\n  - From bytes\n";
        let revision = content_hash(bytes);

        let map = markdown_from_bytes(bytes).unwrap();

        assert_eq!(revision, content_hash(bytes));
        assert_eq!(map.root.children[0].text, "From bytes");
    }

    #[test]
    fn empty_markdown_is_rejected() {
        let directory = temporary_directory("empty-markdown");
        let path = directory.join("empty.md");
        fs::write(&path, "").unwrap();

        let error = load_path_with_revision(&path).unwrap_err();
        assert!(
            error.to_string().contains("outline is empty"),
            "unexpected error: {error}"
        );

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn invalid_utf8_markdown_is_rejected() {
        let directory = temporary_directory("invalid-utf8");
        let path = directory.join("invalid.md");
        fs::write(&path, [0xff, 0xfe]).unwrap();

        let error = load_path_with_revision(&path).unwrap_err();
        assert!(
            error.to_string().contains("UTF-8"),
            "unexpected error: {error}"
        );

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn oversized_markdown_is_rejected_by_load_path_with_revision() {
        let directory = temporary_directory("large-markdown");
        let path = directory.join("large.md");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_MAP_FILE_BYTES + 1).unwrap();
        drop(file);

        assert!(matches!(
            load_path_with_revision(&path),
            Err(Error::FileTooLarge { size, limit })
                if size == MAX_MAP_FILE_BYTES + 1 && limit == MAX_MAP_FILE_BYTES
        ));

        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn native_load_revision_is_the_document_modified_at() {
        let directory = temporary_directory("native-revision");
        let path = directory.join("map.mappa");
        let map = MindMap::new("Native", "Root");
        json::save(&path, &map).unwrap();

        let (loaded, revision) = load_path_with_revision(&path).unwrap();
        assert_eq!(revision, loaded.modified_at);

        fs::remove_dir_all(&directory).unwrap();
    }
}
