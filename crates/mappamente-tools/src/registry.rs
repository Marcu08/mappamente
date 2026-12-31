//! Single catalogue of map actions used by the AI prompt, native tool schema
//! and MCP `apply_actions` tool.
//!
//! Adding or changing an action starts here; [`ActionSpec`] entries drive the
//! model-facing prompt examples and the JSON schema offered to providers.

use serde_json::{Value, json};

/// Name of the native map-planning tool offered to AI providers.
pub const MAP_TOOL_NAME: &str = "apply_map_plan";

/// Description sent with the native AI tool and used in provider requests.
pub const MAP_TOOL_DESCRIPTION: &str = "Apply the requested changes to the live mind map. Return a short reply and the ordered list of map actions. Use an empty actions list for questions or when no change is needed. Prefer add_tree for a new multi-node branch; add_node with temp_id lets later actions refer to the new node. update_node changes at least one field. set_node_link attaches an external URL/local path; add_cross_link/remove_cross_link/set_cross_link_label manage connectors between two branches (labels up to 500 characters). Colors use #RRGGBB or #RRGGBBAA. Layouts are radial, logical, tree or down. delete_node is destructive and limited to explicitly requested removals.";

/// Metadata for one map action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionSpec {
    /// Wire name (`op` value).
    pub op: &'static str,
    /// Short explanation used in the native tool schema.
    pub description: &'static str,
    /// Valid JSON example shown to the model in the system prompt.
    pub example: &'static str,
}

/// Complete action catalogue in prompt order.
pub const ACTION_SPECS: &[ActionSpec] = &[
    ActionSpec {
        op: "add_node",
        description: "Add one child node, optionally with note, color, collapsed state and a temp_id alias.",
        example: r##"{"op":"add_node","parent_id":"<id|temp>","text":"...","index":0,"temp_id":"new1","note":"...","color":"#RRGGBB","collapsed":false}"##,
    },
    ActionSpec {
        op: "add_tree",
        description: "Add a nested subtree under a parent.",
        example: r##"{"op":"add_tree","parent_id":"<id|temp>","node":{"text":"...","note":"...","color":"#RRGGBB","collapsed":false,"children":[{"text":"..."}]},"index":0,"temp_id":"new2"}"##,
    },
    ActionSpec {
        op: "add_subtree_from_markdown",
        description: "Parse a Markdown outline and insert its bullets as children of a parent.",
        example: r##"{"op":"add_subtree_from_markdown","parent_id":"<id|temp>","markdown":"- Heading\n  - Child","index":0}"##,
    },
    ActionSpec {
        op: "update_node",
        description: "Change text, note, color and/or collapsed state of a node; supply at least one field.",
        example: r##"{"op":"update_node","node_id":"<id|temp>","text":"...","note":"...","color":"#RRGGBB","collapsed":true}"##,
    },
    ActionSpec {
        op: "set_node_link",
        description: "Set or clear the external URL/local path attached to a node.",
        example: r##"{"op":"set_node_link","node_id":"<id|temp>","link":"https://example.com or local path"}"##,
    },
    ActionSpec {
        op: "add_cross_link",
        description: "Add a labelled connector between two distinct branches.",
        example: r##"{"op":"add_cross_link","from_id":"<id|temp>","to_id":"<id|temp>","label":"..."}"##,
    },
    ActionSpec {
        op: "remove_cross_link",
        description: "Remove the connector between two branches.",
        example: r##"{"op":"remove_cross_link","from_id":"<id|temp>","to_id":"<id|temp>"}"##,
    },
    ActionSpec {
        op: "set_cross_link_label",
        description: "Change or clear the label of an existing cross-link.",
        example: r##"{"op":"set_cross_link_label","from_id":"<id|temp>","to_id":"<id|temp>","label":"..."}"##,
    },
    ActionSpec {
        op: "move_node",
        description: "Reparent a node at an optional child index.",
        example: r##"{"op":"move_node","node_id":"<id|temp>","new_parent_id":"<id|temp>","index":0}"##,
    },
    ActionSpec {
        op: "delete_node",
        description: "Remove a node and its subtree; destructive and limited to explicit requests.",
        example: r##"{"op":"delete_node","node_id":"<id|temp>"}"##,
    },
    ActionSpec {
        op: "set_layout",
        description: "Change the layout algorithm: radial, logical, tree or down.",
        example: r##"{"op":"set_layout","layout":"radial|logical|tree|down"}"##,
    },
    ActionSpec {
        op: "set_title",
        description: "Change the document title.",
        example: r##"{"op":"set_title","title":"..."}"##,
    },
    ActionSpec {
        op: "set_theme",
        description: "Change the theme: dark, light, paper or ocean.",
        example: r##"{"op":"set_theme","theme":"dark|light|paper|ocean"}"##,
    },
];

/// Renders the action example lines for the system prompt.
#[must_use]
pub fn prompt_actions() -> String {
    ACTION_SPECS
        .iter()
        .map(|spec| spec.example)
        .collect::<Vec<_>>()
        .join("\n")
}

/// JSON schema for the single native map-planning tool and MCP action batches.
#[must_use]
pub fn map_tool_schema() -> Value {
    let ops: Vec<&str> = ACTION_SPECS.iter().map(|spec| spec.op).collect();
    let descriptions = ACTION_SPECS
        .iter()
        .map(|spec| format!("{}: {}", spec.op, spec.description))
        .collect::<Vec<_>>()
        .join("; ");
    json!({
        "type": "object",
        "properties": {
            "reply": {
                "type": "string",
                "description": "Short answer for the user."
            },
            "actions": {
                "type": "array",
                "description": "Ordered map actions; empty when no change is needed.",
                "items": {
                    "type": "object",
                    "description": descriptions,
                    "properties": {
                        "op": {
                            "type": "string",
                            "enum": ops
                        },
                        "parent_id": { "type": "string" },
                        "node_id": { "type": "string" },
                        "from_id": { "type": "string" },
                        "to_id": { "type": "string" },
                        "new_parent_id": { "type": "string" },
                        "text": { "type": "string" },
                        "note": { "type": "string" },
                        "link": { "type": "string" },
                        "label": { "type": "string" },
                        "color": { "type": "string" },
                        "collapsed": { "type": "boolean" },
                        "index": { "type": "integer", "minimum": 0 },
                        "temp_id": { "type": "string" },
                        "node": { "type": "object" },
                        "markdown": { "type": "string" },
                        "layout": { "type": "string" },
                        "title": { "type": "string" },
                        "theme": { "type": "string" }
                    },
                    "required": ["op"]
                }
            }
        },
        "required": ["actions"]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::{Plan, parse_plan};

    #[test]
    fn schema_lists_every_registered_action() {
        let schema = map_tool_schema();
        let ops = schema["properties"]["actions"]["items"]["properties"]["op"]["enum"]
            .as_array()
            .unwrap();
        let names: Vec<&str> = ops.iter().map(|value| value.as_str().unwrap()).collect();
        let specs: Vec<&str> = ACTION_SPECS.iter().map(|spec| spec.op).collect();
        assert_eq!(names, specs);
        for op in [
            "add_node",
            "add_tree",
            "add_subtree_from_markdown",
            "update_node",
            "set_node_link",
            "add_cross_link",
            "remove_cross_link",
            "set_cross_link_label",
            "move_node",
            "delete_node",
            "set_layout",
            "set_title",
            "set_theme",
        ] {
            assert!(names.contains(&op), "missing action {op}");
        }
    }

    #[test]
    fn every_prompt_example_deserializes_to_its_action() {
        let prompt = prompt_actions();
        for spec in ACTION_SPECS {
            assert!(prompt.contains(spec.example));
            let wrapper = format!(r#"{{"reply":"","actions":[{}]}}"#, spec.example);
            let plan: Plan = parse_plan(&wrapper)
                .unwrap_or_else(|error| panic!("{} example failed: {error}", spec.op));
            assert_eq!(plan.actions.len(), 1);
            let value = serde_json::to_value(&plan.actions[0]).unwrap();
            assert_eq!(value["op"], spec.op);
        }
    }
}
