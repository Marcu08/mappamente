//! AI-facing wrapper around the shared [`mappamente_tools`] action protocol.
//!
//! The types and execution engine live in `mappamente-tools` so the AI panel
//! and the MCP server validate and apply the exact same map actions.

use mappamente_core::MindMap;
use mappamente_tools::ActionError;

use crate::error::{AiError, Result as AiResult};

pub use mappamente_tools::{
    ActionNode, ApplySummary, MAX_ACTIONS_PER_PLAN, MAX_DELETIONS_PER_PLAN, MAX_MARKDOWN_CHARS,
    MAX_NODES_PER_PLAN, MAX_SUBTREE_DELETE_NODES, MAX_TEXT_CHARS, MapAction, Plan, PlanPreview,
    PreviewChange, apply_actions,
};

fn to_ai_error(error: ActionError) -> AiError {
    match error {
        ActionError::InvalidAction(message) => AiError::InvalidAction(message),
        ActionError::InvalidResponse(message) => AiError::InvalidResponse(message),
    }
}

/// Builds a faithful preview by applying `plan` to a clone of `map`.
///
/// # Errors
/// Returns [`AiError::InvalidAction`] when the plan cannot be applied or the
/// resulting document fails validation. No partial preview is returned.
pub fn build_preview(map: &MindMap, plan: &Plan) -> AiResult<PlanPreview> {
    mappamente_tools::build_preview(map, plan).map_err(to_ai_error)
}

/// Parses a model response into a [`Plan`].
///
/// Accepts plain JSON, a fenced code block, JSON surrounded by prose, and a
/// bare array of actions (treated as a plan with an empty reply).
pub fn parse_plan(raw: &str) -> AiResult<Plan> {
    mappamente_tools::parse_plan(raw).map_err(to_ai_error)
}
