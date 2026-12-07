//! Deep-map robustness tests for the post-M6 hardening work.
//!
//! These tests exercise the real public API on chains up to 10 000 nodes.
//! Every traversal under test uses an explicit stack instead of the call stack.

use mappamente_core::bench_data::{DatasetSpec, Shape, generate, stats};
use mappamente_core::io::{json, markdown};
use mappamente_core::model::{Link, MindMap};

fn chain(depth: usize) -> MindMap {
    generate(DatasetSpec::new(depth, Shape::Deep))
}

fn last_id(map: &MindMap) -> String {
    format!("n_{:08x}", map.node_count() - 1)
}

#[test]
fn deep_chains_are_validated_and_counted_at_every_depth() {
    for depth in [100, 1_000, 5_000, 10_000] {
        let map = chain(depth);
        assert_eq!(map.node_count(), depth);
        assert!(map.validate().is_ok(), "depth {depth}");
    }
}

#[test]
fn deep_chains_support_lookup_depth_and_outlines() {
    let mut map = chain(10_000);
    let id = last_id(&map);
    assert!(map.find(&id).is_some());
    assert!(map.find_mut(&id).is_some());
    assert_eq!(map.depth_of(&id), Some(9_999));
    assert!(map.parent_of(&id).is_some());
    assert_eq!(map.outline().lines().count(), 10_000);
    assert_eq!(map.outline_with_ids().lines().count(), 10_000);
    let markdown = markdown::to_markdown(&map);
    assert_eq!(
        markdown
            .lines()
            .filter(|line| line.trim_start().starts_with("- "))
            .count(),
        10_000
    );
}

#[test]
fn deep_chains_survive_clone_equality_and_statistics() {
    let map = chain(10_000);
    let copy = map.clone();
    assert_eq!(map, copy);
    let stats = stats(&map);
    assert_eq!(stats.nodes, 10_000);
    assert_eq!(stats.max_depth, 10_000);
}

#[test]
fn deep_chains_round_trip_through_the_native_format() {
    // Pretty JSON indents by depth, so a 10 000-node chain exceeds the
    // 5 MB file-size limit with whitespace alone; 1 000 nodes is the deepest
    // chain that round-trips through the native format on disk.
    let map = chain(1_000);
    let text = json::to_string(&map).unwrap();
    let loaded = json::from_str(&text).unwrap();
    assert_eq!(loaded.node_count(), 1_000);
    assert!(loaded.validate().is_ok());
    assert_eq!(loaded, map);
}

#[test]
fn validation_reports_invalid_nodes_near_the_root_and_in_depth() {
    let mut near_root = chain(1_000);
    near_root.root.children[0].id = "bad id!".to_owned();
    assert!(near_root.validate().is_err());

    let mut deep = chain(10_000);
    let id = last_id(&deep);
    deep.find_mut(&id).unwrap().id = "bad id!".to_owned();
    assert!(deep.validate().is_err());
}

#[test]
fn validation_detects_duplicate_ids_in_a_deep_chain() {
    let mut map = chain(10_000);
    let root_id = map.root.id.clone();
    let id = last_id(&map);
    map.find_mut(&id).unwrap().id = root_id;
    assert!(map.validate().is_err());
}

#[test]
fn validation_detects_invalid_links_in_a_deep_chain() {
    let mut map = chain(5_000);
    map.links.push(Link {
        from: last_id(&map),
        to: "n_missing".to_owned(),
        label: None,
    });
    assert!(map.validate().is_err());
}

#[test]
fn wide_and_balanced_deep_datasets_keep_their_shape() {
    for (shape, depth) in [
        (Shape::Wide, 5_000),
        (Shape::Balanced, 5_000),
        (Shape::TextHeavy, 2_000),
        (Shape::ManyLinks, 5_000),
    ] {
        let map = generate(DatasetSpec::new(depth, shape));
        assert_eq!(map.node_count(), depth, "{shape:?}");
        assert!(map.validate().is_ok(), "{shape:?}");
        assert_eq!(stats(&map).nodes, depth, "{shape:?}");
    }
}
