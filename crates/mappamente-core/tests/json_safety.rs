//! Size and depth safety for the native JSON format and recovery snapshots.

use std::fs;
use std::path::PathBuf;

use mappamente_core::bench_data::{DatasetSpec, Shape, generate};
use mappamente_core::io::{self, json, recovery};
use mappamente_core::{Error, MindMap};

fn temp_dir(label: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "mappamente-json-safety-{label}-{}-{}",
        std::process::id(),
        fastrand::u64(..)
    ));
    fs::create_dir_all(&directory).unwrap();
    directory
}

#[test]
fn save_if_current_rejects_an_oversized_file_before_reading_it() {
    let directory = temp_dir("oversized-save");
    let path = directory.join("map.mappa");
    let map = MindMap::new("Small", "Root");
    let text = json::to_string(&map).unwrap();
    fs::write(
        &path,
        format!("{text}{}", " ".repeat(io::MAX_MAP_FILE_BYTES as usize + 1)),
    )
    .unwrap();

    let result = json::save_if_current(&path, &map, None);

    assert!(matches!(result, Err(Error::FileTooLarge { .. })));
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn recovery_read_rejects_an_oversized_snapshot() {
    let directory = temp_dir("oversized-recovery");
    let target = directory.join("map.mappa");
    let map = MindMap::new("Small", "Root");
    let map_text = json::to_string(&map).unwrap();
    let snapshot = format!(
        "{{\"version\":1,\"original_path\":{:?},\"saved_modified_at\":1,\"recovered_at\":2,\"map\":{}}}{}",
        target.to_string_lossy().as_ref(),
        map_text,
        " ".repeat(io::MAX_MAP_FILE_BYTES as usize + 1)
    );
    fs::write(recovery::recovery_path(&target), snapshot).unwrap();

    let result = recovery::read_recovery(&target);

    assert!(matches!(result, Err(Error::FileTooLarge { .. })));
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn deep_recovery_snapshots_round_trip() {
    let directory = temp_dir("deep-recovery");
    let target = directory.join("map.mappa");
    let map = generate(DatasetSpec::new(1_000, Shape::Deep));

    recovery::write_recovery(&target, &map).unwrap();
    let candidate = recovery::read_recovery(&target).unwrap().unwrap();

    assert_eq!(candidate.map.node_count(), 1_000);
    assert!(candidate.map.validate().is_ok());
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn revision_peek_works_on_deep_documents() {
    let directory = temp_dir("deep-revision");
    let path = directory.join("map.mappa");
    // Pretty JSON grows quadratically with depth; stay under the 5 MB limit.
    let map = generate(DatasetSpec::new(500, Shape::Deep));
    fs::write(&path, json::to_string(&map).unwrap()).unwrap();
    assert!(fs::metadata(&path).unwrap().len() <= io::MAX_MAP_FILE_BYTES);

    assert_eq!(json::modified_at(&path).unwrap(), map.modified_at);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn malformed_and_extreme_json_inputs_return_errors() {
    assert!(json::from_str("").is_err());
    assert!(json::from_str("{").is_err());
    assert!(json::from_str("[]").is_err());
    assert!(json::from_str("{\"version\":1}").is_err());
    assert!(json::from_str("{\"version\":1,\"modified_at\":\"wrong\"}").is_err());
}
