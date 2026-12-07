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

/// Snapshot numbers are printed with three decimal places. The layout uses
/// `f32` trigonometry, so macOS and Windows/Linux can differ by a few ULP and
/// occasionally round the last printed digit differently. Allow one rounding
/// step on numeric fields while keeping labels, ids, structure and larger
/// geometry changes exact.
const NUMERIC_TOLERANCE: f32 = 1.5e-3;

fn assert_snapshot_equivalent(actual: &str, expected: &str) {
    let actual_lines: Vec<&str> = actual.lines().collect();
    let expected_lines: Vec<&str> = expected.lines().collect();
    assert_eq!(
        actual_lines.len(),
        expected_lines.len(),
        "snapshot line count differs"
    );

    for (line_index, (actual_line, expected_line)) in
        actual_lines.iter().zip(expected_lines.iter()).enumerate()
    {
        let actual_fields: Vec<&str> = actual_line.split('|').collect();
        let expected_fields: Vec<&str> = expected_line.split('|').collect();
        assert_eq!(
            actual_fields.len(),
            expected_fields.len(),
            "snapshot structure differs at line {}",
            line_index + 1
        );

        for (field_index, (actual_field, expected_field)) in
            actual_fields.iter().zip(expected_fields.iter()).enumerate()
        {
            match (actual_field.parse::<f32>(), expected_field.parse::<f32>()) {
                (Ok(actual_number), Ok(expected_number)) => assert!(
                    (actual_number - expected_number).abs() <= NUMERIC_TOLERANCE,
                    "numeric snapshot mismatch at line {}, field {}: actual={} expected={}",
                    line_index + 1,
                    field_index,
                    actual_field,
                    expected_field
                ),
                _ => assert_eq!(
                    actual_field,
                    expected_field,
                    "text snapshot mismatch at line {}, field {}",
                    line_index + 1,
                    field_index
                ),
            }
        }
    }
}

#[test]
fn layout_geometry_matches_the_recorded_baseline() {
    assert_snapshot_equivalent(&snapshot(), GOLDEN);
}
