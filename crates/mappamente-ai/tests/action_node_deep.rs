//! Deep ActionNode trees: traversal, cloning, equality, destruction and apply.
//!
//! The structures are built in memory because serde_json's default recursion
//! limit rejects deeply nested JSON before the plan reaches these code paths.

use mappamente_ai::{ActionNode, MapAction, Plan, apply_actions, build_preview};
use mappamente_core::Editor;

fn node(text: &str, children: Vec<ActionNode>) -> ActionNode {
    ActionNode {
        text: text.to_owned(),
        note: None,
        color: None,
        collapsed: None,
        children,
    }
}

fn chain(depth: usize) -> ActionNode {
    let mut current = node("leaf", Vec::new());
    for _ in 1..depth {
        current = node("n", vec![current]);
    }
    current
}

fn plan(parent: &str, tree: ActionNode) -> Plan {
    Plan {
        reply: String::new(),
        actions: vec![MapAction::AddTree {
            parent_id: parent.to_owned(),
            node: tree,
            index: None,
            temp_id: None,
        }],
    }
}

#[test]
fn deep_trees_survive_preview_clone_equality_and_drop() {
    for depth in [100, 1_000, 5_000, 10_000] {
        let tree = chain(depth);
        let map = mappamente_core::MindMap::new("Probe", "Root");
        let root = map.root.id.clone();
        let original = plan(&root, tree);
        let copy = original.clone();
        assert_eq!(original, copy);
        assert_eq!(copy.actions.len(), 1);

        let preview = build_preview(&map, &original);
        if depth <= mappamente_ai::MAX_NODES_PER_PLAN {
            assert_eq!(preview.unwrap().plan, original);
        } else {
            // The domain budget rejects oversized plans after a complete,
            // non-recursive traversal.
            assert!(preview.is_err());
        }
        assert_eq!(map.node_count(), 1);
        map.validate().unwrap();
    }
}

#[test]
fn deep_trees_apply_without_recursion_and_keep_the_budget() {
    let mut map = mappamente_core::MindMap::new("Probe", "Root");
    let root = map.root.id.clone();

    let allowed = plan(&root, chain(1_000));
    let summary = apply_actions(&mut map, &allowed.actions).unwrap();
    assert_eq!(summary.applied, 1);
    assert_eq!(map.node_count(), 1_001);

    let rejected = plan(&root, chain(5_000));
    let before = map.clone();
    assert!(apply_actions(&mut map, &rejected.actions).is_err());
    assert_eq!(map, before);
}

#[test]
fn mixed_tree_preserves_child_order() {
    let tree = node(
        "root",
        vec![
            node("first", vec![node("first-a", Vec::new())]),
            node("second", Vec::new()),
            node(
                "third",
                vec![node("third-a", Vec::new()), node("third-b", Vec::new())],
            ),
        ],
    );
    let mut map = mappamente_core::MindMap::new("Probe", "Root");
    let root = map.root.id.clone();
    let plan = plan(&root, tree);
    apply_actions(&mut map, &plan.actions).unwrap();

    let inserted = &map.find(&root).unwrap().children[0];
    let labels: Vec<_> = inserted
        .children
        .iter()
        .map(|child| child.text.as_str())
        .collect();
    assert_eq!(labels, ["first", "second", "third"]);
    assert_eq!(inserted.children[0].children[0].text, "first-a");
    assert_eq!(inserted.children[2].children[1].text, "third-b");
}

#[test]
fn errors_in_nested_children_roll_back_the_whole_tree() {
    let mut invalid_child = node("bad", Vec::new());
    invalid_child.color = Some("not-a-color".to_owned());
    let tree = node("root", vec![node("good", Vec::new()), invalid_child]);
    let mut map = mappamente_core::MindMap::new("Probe", "Root");
    let root = map.root.id.clone();
    let plan = plan(&root, tree);
    let before = map.clone();

    // Production always wraps the plan in a transactional edit.
    assert!(
        map.edit(|draft| apply_actions(draft, &plan.actions))
            .is_err()
    );
    assert_eq!(map, before);
}

#[test]
fn single_undo_reverts_the_whole_action_tree() {
    let map = mappamente_core::MindMap::new("Probe", "Root");
    let root = map.root.id.clone();
    let plan = plan(
        &root,
        node("root", vec![node("a", vec![node("b", Vec::new())])]),
    );
    let mut editor = Editor::new(map);
    editor
        .apply("AI edit", |draft| apply_actions(draft, &plan.actions))
        .unwrap();
    assert_eq!(editor.map().node_count(), 4);
    assert_eq!(editor.undo_depth(), 1);
    assert!(editor.undo());
    assert_eq!(editor.map().node_count(), 1);
    assert!(editor.redo());
    assert_eq!(editor.map().node_count(), 4);
}

#[test]
fn deeply_nested_json_is_rejected_by_the_parser() {
    let mut nested = "{\"text\":\"n\",\"children\":[]}".to_owned();
    for _ in 0..500 {
        nested = format!("{{\"text\":\"n\",\"children\":[{nested}]}}");
    }
    let raw = format!(
        "{{\"reply\":\"\",\"actions\":[{{\"op\":\"add_tree\",\"parent_id\":\"x\",\"node\":{nested}}}]}}"
    );
    // serde_json's default recursion limit stops the parse before any action
    // traversal; this must be an error rather than a stack overflow.
    assert!(mappamente_ai::parse_plan(&raw).is_err());
}
