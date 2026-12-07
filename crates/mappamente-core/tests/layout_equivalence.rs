//! Geometry equivalence: the iterative layout must match the recursive
//! implementation captured in `layout_golden.txt` before conversion.

use mappamente_core::bench_data::{DatasetSpec, Shape, generate};
use mappamente_core::model::LayoutKind;
use mappamente_core::{Layout, LayoutOptions, Metrics, MindMap};

const GOLDEN: &str = include_str!("layout_golden.txt");

fn single() -> MindMap {
    let mut map = MindMap::new("Snapshot", "Only root");
    map.id = "m_snapshot".to_owned();
    map.created_at = 1;
    map.modified_at = 1;
    map.root.id = "n_00000000".to_owned();
    map
}

fn mixed() -> MindMap {
    let mut map = generate(DatasetSpec::new(100, Shape::Balanced));
    map.root.children[0].pos = Some([12.5, -4.0]);
    if let Some(child) = map.root.children.get_mut(1) {
        child.collapsed = true;
    }
    map
}

fn snapshot() -> String {
    let cases: Vec<(&str, MindMap)> = vec![
        ("single", single()),
        (
            "balanced_100",
            generate(DatasetSpec::new(100, Shape::Balanced)),
        ),
        ("wide_100", generate(DatasetSpec::new(100, Shape::Wide))),
        ("deep_50", generate(DatasetSpec::new(50, Shape::Deep))),
        ("text_30", generate(DatasetSpec::new(30, Shape::TextHeavy))),
        ("mixed_100", mixed()),
    ];
    let mut out = String::new();
    for (name, map) in cases {
        for kind in [
            LayoutKind::Tree,
            LayoutKind::Radial,
            LayoutKind::Logical,
            LayoutKind::Down,
        ] {
            let layout =
                Layout::compute_with(&map, kind, Metrics::default(), LayoutOptions::default());
            let bounds = layout.bounds;
            out.push_str(&format!(
                "BOUNDS|{name}|{kind:?}|{:.3}|{:.3}|{:.3}|{:.3}\n",
                bounds.x, bounds.y, bounds.w, bounds.h
            ));
            for node in &layout.nodes {
                out.push_str(&format!(
                    "NODE|{name}|{kind:?}|{}|{:.3}|{:.3}|{:.3}|{:.3}|{}|{}|{:?}|{}|{}\n",
                    node.id,
                    node.rect.x,
                    node.rect.y,
                    node.rect.w,
                    node.rect.h,
                    node.depth,
                    node.parent.as_deref().unwrap_or("-"),
                    node.side,
                    node.collapsed,
                    node.lines.join("~")
                ));
            }
        }
    }
    out
}

#[test]
fn layout_geometry_matches_the_recorded_baseline() {
    assert_eq!(snapshot(), GOLDEN);
}
