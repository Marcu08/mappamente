//! Shared map-action tool layer used by the in-app AI assistant and the MCP
//! server.
//!
//! Keeping the action model, execution engine and schema catalogue in one
//! crate means both interfaces validate and apply the same edits with the same
//! limits, and adding an action only requires updating one registry.

#![forbid(unsafe_code)]

pub mod action;
pub mod registry;

pub use action::{
    ActionError, ActionNode, ApplySummary, MAX_ACTIONS_PER_PLAN, MAX_DELETIONS_PER_PLAN,
    MAX_MARKDOWN_CHARS, MAX_NODES_PER_PLAN, MAX_SUBTREE_DELETE_NODES, MAX_TEXT_CHARS, MapAction,
    Plan, PlanPreview, PreviewChange, apply_action, apply_actions, build_preview, parse_plan,
};
pub use registry::{
    ACTION_SPECS, ActionSpec, MAP_TOOL_DESCRIPTION, MAP_TOOL_NAME, map_tool_schema, prompt_actions,
};
