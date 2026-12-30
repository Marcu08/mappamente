//! Deterministic synthetic datasets for the M5 benchmarks.
//!
//! The generators build `MindMap` values directly with stable ids and
//! timestamps, so the same specification always produces byte-identical JSON.
//! They are intentionally kept dependency-free and are not used at runtime by
//! the application.

use crate::model::{Link, MindMap, Node};

/// Shape of the generated tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// Even branching, a few levels deep.
    Balanced,
    /// A root with all remaining nodes as children.
    Wide,
    /// A single chain, the deepest valid structure.
    Deep,
    /// Balanced tree with long labels and notes.
    TextHeavy,
    /// Balanced tree with many valid cross links.
    ManyLinks,
}

impl Shape {
    /// Stable name used in benchmark identifiers and reports.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::Wide => "wide",
            Self::Deep => "deep",
            Self::TextHeavy => "text_heavy",
            Self::ManyLinks => "many_links",
        }
    }

    /// All shapes used by the benchmark suite.
    pub const ALL: [Self; 5] = [
        Self::Balanced,
        Self::Wide,
        Self::Deep,
        Self::TextHeavy,
        Self::ManyLinks,
    ];
}

/// Deterministic dataset description.
#[derive(Clone, Copy, Debug)]
pub struct DatasetSpec {
    /// Requested number of nodes.
    pub nodes: usize,
    /// Tree shape.
    pub shape: Shape,
    /// Seed for label and link choices.
    pub seed: u64,
}

impl DatasetSpec {
    #[must_use]
    pub const fn new(nodes: usize, shape: Shape) -> Self {
        Self {
            nodes,
            shape,
            seed: 0x5eed_1234,
        }
    }
}

/// Measured properties of a generated document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatasetStats {
    pub nodes: usize,
    pub links: usize,
    pub max_depth: usize,
    pub json_bytes: usize,
    pub average_text_chars: usize,
    pub max_text_chars: usize,
}

/// Builds a deterministic document.
#[must_use]
pub fn generate(spec: DatasetSpec) -> MindMap {
    let mut map = MindMap::new("Benchmark", "Root");
    // `MindMap::new` uses random ids and the clock; replace them so repeated
    // runs of the benchmark operate on exactly the same document.
    map.id = "m_benchmark".to_owned();
    map.created_at = 1_700_000_000_000;
    map.modified_at = 1_700_000_000_000;
    map.root.id = node_id(0);
    map.root.text = "Root".to_owned();
    map.root.note.clear();

    match spec.shape {
        Shape::Wide => {
            for index in 0..spec.nodes.saturating_sub(1) {
                map.root.children.push(leaf(index + 1, spec));
            }
        }
        Shape::Deep => {
            let mut current = &mut map.root;
            for index in 1..spec.nodes {
                current.children.push(leaf(index, spec));
                current = &mut current.children[0];
            }
        }
        _ => {
            let mut next = 1;
            fill_balanced(
                &mut map.root,
                spec,
                1,
                spec.nodes.saturating_sub(1),
                &mut next,
            );
        }
    }

    if spec.shape == Shape::ManyLinks {
        add_links(&mut map, spec);
    }
    map
}

fn node_id(index: usize) -> String {
    format!("n_{index:08x}")
}

fn leaf(index: usize, spec: DatasetSpec) -> Node {
    let text = if spec.shape == Shape::TextHeavy {
        labeled_text("Topic", index, spec.seed, 600)
    } else {
        labeled_text("Topic", index, spec.seed, 18)
    };
    let note = if spec.shape == Shape::TextHeavy {
        labeled_text("Note", index, spec.seed ^ 0x9e37_79b9, 900)
    } else {
        String::new()
    };
    Node {
        id: node_id(index),
        text,
        note,
        link: None,
        color: None,
        collapsed: false,
        pos: None,
        children: Vec::new(),
    }
}

fn labeled_text(prefix: &str, index: usize, seed: u64, length: usize) -> String {
    let mut out = format!("{prefix} {index}: ");
    let mut state = seed
        .wrapping_add(index as u64)
        .wrapping_mul(6364136223846793005)
        | 1;
    while out.len() < length {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        let digit = b'0' + ((state >> 33) % 10) as u8;
        out.push(char::from(digit));
    }
    out
}

/// Distributes `budget` nodes among the children of `node`, breadth first in
/// the sense that each subtree receives an equal share before recursing.
fn fill_balanced(
    node: &mut Node,
    spec: DatasetSpec,
    depth: usize,
    budget: usize,
    next: &mut usize,
) {
    if budget == 0 || *next >= spec.nodes {
        return;
    }
    let branching = if depth <= 2 { 6 } else { 3 };
    let count = branching.min(budget);
    let base = budget / count;
    let extra = budget % count;
    for index_in_level in 0..count {
        let share = base + usize::from(index_in_level < extra);
        if share == 0 {
            continue;
        }
        let index = *next;
        *next += 1;
        let position = node.children.len();
        node.children.push(leaf(index, spec));
        fill_balanced(
            &mut node.children[position],
            spec,
            depth + 1,
            share - 1,
            next,
        );
    }
}

fn add_links(map: &mut MindMap, spec: DatasetSpec) {
    let ids: Vec<String> = collect_ids(&map.root);
    let count = (spec.nodes / 10).min(2_000);
    let mut state = spec.seed ^ 0xdead_beef;
    for _ in 0..count {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        let from = (state >> 32) as usize % ids.len();
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        let to = (state >> 32) as usize % ids.len();
        if from == to {
            continue;
        }
        map.links.push(Link {
            from: ids[from].clone(),
            to: ids[to].clone(),
            label: None,
        });
    }
}

fn collect_ids(node: &Node) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![node];
    while let Some(node) = stack.pop() {
        out.push(node.id.clone());
        stack.extend(node.children.iter());
    }
    out
}

/// Builds a deterministic balanced document with CJK labels.
///
/// The labels include common Han characters and Greek letters so the benchmark
/// exercises both the preloaded primary family and file-backed fallback faces.
#[must_use]
pub fn generate_cjk(nodes: usize) -> MindMap {
    relabel_balanced(
        generate(DatasetSpec::new(nodes, Shape::Balanced)),
        "CJK benchmark",
        &cjk_label,
    )
}

/// Builds a deterministic balanced document with Greek labels.
#[must_use]
pub fn generate_greek(nodes: usize) -> MindMap {
    relabel_balanced(
        generate(DatasetSpec::new(nodes, Shape::Balanced)),
        "Greek benchmark",
        &|index| format!("Ελληνικά {index}: Καλημέρα κόσμε"),
    )
}

/// Builds a deterministic balanced document with mixed Latin/Greek/CJK labels.
#[must_use]
pub fn generate_mixed(nodes: usize) -> MindMap {
    relabel_balanced(
        generate(DatasetSpec::new(nodes, Shape::Balanced)),
        "Mixed-script benchmark",
        &mixed_label,
    )
}

/// Builds a text-heavy document whose labels mix scripts.
#[must_use]
pub fn generate_mixed_text_heavy(nodes: usize) -> MindMap {
    relabel_balanced(
        generate(DatasetSpec::new(nodes, Shape::Balanced)),
        "Mixed text-heavy benchmark",
        &|index| {
            format!(
                "{} — {}",
                mixed_label(index),
                "Кириллица Ελληνικά 日本語 한국어 节点 Città àèìòù ".repeat(2)
            )
        },
    )
}

fn relabel_balanced(mut map: MindMap, title: &str, label: &dyn Fn(usize) -> String) -> MindMap {
    map.title = title.to_owned();
    map.root.text = label(0);
    let mut next = 1;
    relabel_children(&mut map.root, &mut next, label);
    map
}

fn relabel_children(node: &mut Node, next: &mut usize, label: &dyn Fn(usize) -> String) {
    for child in &mut node.children {
        child.text = label(*next);
        *next += 1;
        relabel_children(child, next, label);
    }
}

fn mixed_label(index: usize) -> String {
    match index % 6 {
        0 => format!("Topic {index}: Città àèìòù"),
        1 => format!("Ελληνικά {index}: Καλημέρα κόσμε"),
        2 => format!("日本語 {index}: 地図データ"),
        3 => format!("한국어 {index}: 지도 데이터"),
        4 => format!("节点 {index}：地图数据测试"),
        _ => format!("Punctuation {index}: «test» — (dash), 100%!"),
    }
}

fn cjk_label(index: usize) -> String {
    format!("节点 {index}：地图数据测试 αβγ")
}

/// Computes the documented properties of a dataset.
#[must_use]
pub fn stats(map: &MindMap) -> DatasetStats {
    let mut text_chars = 0;
    let mut max_depth = 0;
    let mut max_text = 0;
    let mut stack = vec![(&map.root, 1usize)];
    while let Some((node, depth)) = stack.pop() {
        let length = node.text.chars().count();
        text_chars += length;
        max_text = max_text.max(length);
        max_depth = max_depth.max(depth);
        stack.extend(node.children.iter().map(|child| (child, depth + 1)));
    }
    let nodes = map.node_count();
    use serde::Serialize;
    let mut bytes = Vec::new();
    let mut serializer = serde_json::Serializer::new(&mut bytes);
    map.serialize(serde_stacker::Serializer::new(&mut serializer))
        .expect("benchmark dataset is serializable");
    let json_len = bytes.len();
    DatasetStats {
        nodes,
        links: map.links.len(),
        max_depth,
        json_bytes: json_len,
        average_text_chars: text_chars / nodes.max(1),
        max_text_chars: max_text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_is_deterministic_for_every_shape() {
        for shape in Shape::ALL {
            let first = generate(DatasetSpec::new(100, shape));
            let second = generate(DatasetSpec::new(100, shape));
            assert_eq!(first, second, "{:?}", shape);
            assert!(first.validate().is_ok(), "{:?}", shape);
        }
    }

    #[test]
    fn requested_sizes_and_limits_are_respected() {
        for nodes in [100, 500, 1_000, 5_000] {
            for shape in Shape::ALL {
                let map = generate(DatasetSpec::new(nodes, shape));
                let stats = stats(&map);
                assert_eq!(stats.nodes, nodes, "{shape:?}");
                assert!(stats.links <= 2_000);
                assert!(map.validate().is_ok(), "{shape:?}");
            }
        }
    }

    #[test]
    fn cjk_generation_is_deterministic_and_valid() {
        let first = generate_cjk(100);
        let second = generate_cjk(100);
        assert_eq!(first, second);
        assert!(first.validate().is_ok());
        assert_eq!(stats(&first).nodes, 100);
        assert!(
            first
                .root
                .text
                .chars()
                .any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))
        );
    }

    #[test]
    fn script_generators_are_deterministic_and_valid() {
        for map in [
            generate_cjk(100),
            generate_greek(100),
            generate_mixed(100),
            generate_mixed_text_heavy(50),
        ] {
            let second = map.clone();
            assert_eq!(map, second);
            assert!(map.validate().is_ok());
            assert!(map.title.contains("benchmark"));
        }
    }

    #[test]
    fn deep_shape_reaches_the_requested_depth() {
        let map = generate(DatasetSpec::new(1_000, Shape::Deep));
        assert_eq!(stats(&map).max_depth, 1_000);
        assert_eq!(map.depth_of(&node_id(999)), Some(999));
    }
}
