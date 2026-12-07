//! Deep-layout robustness: every algorithm must handle long chains without
//! relying on the native call stack, while producing finite geometry.

use std::collections::HashSet;

use mappamente_core::bench_data::{DatasetSpec, Shape, generate};
use mappamente_core::model::LayoutKind;
use mappamente_core::{Layout, LayoutOptions, Metrics, MindMap};

const KINDS: [LayoutKind; 4] = [
    LayoutKind::Tree,
    LayoutKind::Radial,
    LayoutKind::Logical,
    LayoutKind::Down,
];

fn check(map: &MindMap, kind: LayoutKind) {
    let layout = Layout::compute_with(map, kind, Metrics::default(), LayoutOptions::default());
    assert_eq!(layout.len(), map.node_count(), "{kind:?}");
    let mut ids = HashSet::with_capacity(layout.len());
    for node in &layout.nodes {
        assert!(ids.insert(node.id.as_str()), "duplicate id {}", node.id);
        assert!(
            node.rect.x.is_finite()
                && node.rect.y.is_finite()
                && node.rect.w.is_finite()
                && node.rect.h.is_finite(),
            "non-finite rect for {} in {kind:?}",
            node.id
        );
    }
    assert!(layout.bounds.x.is_finite() && layout.bounds.y.is_finite());
    assert!(layout.bounds.w.is_finite() && layout.bounds.h.is_finite());
}

#[test]
fn every_layout_handles_deep_chains() {
    for kind in KINDS {
        for depth in [100, 1_000, 5_000, 10_000] {
            let map = generate(DatasetSpec::new(depth, Shape::Deep));
            check(&map, kind);
        }
    }
}

#[test]
fn every_layout_handles_wide_balanced_and_mixed_deep_maps() {
    for (shape, nodes) in [
        (Shape::Wide, 5_000),
        (Shape::Balanced, 5_000),
        (Shape::TextHeavy, 2_000),
        (Shape::ManyLinks, 5_000),
    ] {
        let map = generate(DatasetSpec::new(nodes, shape));
        for kind in KINDS {
            check(&map, kind);
        }
    }
}

#[test]
fn svg_export_uses_the_deep_layout_without_recursion() {
    use mappamente_core::export::svg::{SvgOptions, to_svg};

    for (shape, nodes) in [(Shape::Deep, 1_000), (Shape::Balanced, 5_000)] {
        let map = generate(DatasetSpec::new(nodes, shape));
        let markup = to_svg(&map, &SvgOptions::default());
        let document = roxmltree::Document::parse(&markup).unwrap();
        assert_eq!(
            document
                .descendants()
                .filter(|node| node.has_tag_name("rect"))
                .count(),
            nodes + 1
        );
    }
}

#[test]
fn single_node_and_collapsed_branches_stay_correct() {
    let mut map = MindMap::new("Single", "Only root");
    for kind in KINDS {
        check(&map, kind);
    }
    let child = map.add_child(&map.root.id.clone(), "Branch").unwrap();
    map.set_collapsed(&child, true).unwrap();
    for kind in KINDS {
        check(&map, kind);
    }
}
