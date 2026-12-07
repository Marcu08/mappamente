//! Isolated probe for deep ActionNode trees, used by the hardening audit.
//!
//! `cargo run -p mappamente-ai --example action_node_probe -- <depth> <op>`

use mappamente_ai::{ActionNode, MapAction, Plan, apply_actions};
use mappamente_core::MindMap;

fn chain(depth: usize) -> ActionNode {
    let mut node = ActionNode {
        text: "n".to_owned(),
        note: None,
        color: None,
        collapsed: None,
        children: Vec::new(),
    };
    for _ in 1..depth {
        node = ActionNode {
            text: "n".to_owned(),
            note: None,
            color: None,
            collapsed: None,
            children: vec![node],
        };
    }
    node
}

fn plan_with(parent: String, node: ActionNode) -> Plan {
    Plan {
        reply: String::new(),
        actions: vec![MapAction::AddTree {
            parent_id: parent,
            node,
            index: None,
            temp_id: None,
        }],
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let depth: usize = args.next().expect("depth").parse().expect("number");
    let op = args.next().expect("operation");
    match op.as_str() {
        "apply" => {
            let mut map = MindMap::new("Probe", "Root");
            let root = map.root.id.clone();
            let plan = plan_with(root, chain(depth));
            let result = apply_actions(&mut map, &plan.actions);
            println!(
                "apply depth={depth} result={} nodes={}",
                result.is_ok(),
                map.node_count()
            );
        }
        "clone" => {
            let plan = plan_with(String::new(), chain(depth));
            let copy = plan.clone();
            println!("clone depth={depth} actions={}", copy.actions.len());
        }
        "eq" => {
            let left = plan_with(String::new(), chain(depth));
            let right = plan_with(String::new(), chain(depth));
            println!("eq depth={depth} equal={}", left == right);
        }
        "drop" => {
            let plan = plan_with(String::new(), chain(depth));
            drop(plan);
            println!("drop depth={depth} ok");
        }
        other => panic!("unknown operation {other}"),
    }
}
