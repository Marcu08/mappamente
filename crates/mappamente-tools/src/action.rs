//! Map-action protocol shared by the in-app assistant and the MCP server.
//!
//! Both interfaces describe and validate the same ordered list of actions; the
//! GUI applies an AI turn inside one undoable transaction, while MCP tools
//! execute the same individual actions (or an `apply_actions` batch).

use std::collections::HashMap;

use mappamente_core::io::markdown;
use mappamente_core::model::LayoutKind;
use mappamente_core::theme::Palette;
use mappamente_core::{Error, MindMap, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

/// Errors produced while parsing or previewing an assistant plan.
#[derive(Debug, thiserror::Error)]
pub enum ActionError {
    /// An action was structurally valid but could not be applied.
    #[error("invalid AI action: {0}")]
    InvalidAction(String),
    /// The model response was not JSON in the expected shape.
    #[error("the AI response was not valid JSON: {0}")]
    InvalidResponse(String),
}

/// Maximum label/note length, shared with the core and the MCP server.
pub const MAX_TEXT_CHARS: usize = mappamente_core::model::MAX_TEXT_CHARS;

/// Maximum Markdown outline length, shared with the core and the MCP server.
pub const MAX_MARKDOWN_CHARS: usize = mappamente_core::model::MAX_MARKDOWN_CHARS;

/// Defensive budget for one assistant turn. Without it a malformed or hostile
/// response could create thousands of nodes or delete most of the map in a
/// single undo step, freezing the UI or destroying data.
pub const MAX_ACTIONS_PER_PLAN: usize = 100;
pub const MAX_NODES_PER_PLAN: usize = 2_000;
pub const MAX_DELETIONS_PER_PLAN: usize = 8;
/// A single `delete_node` must not remove a large subtree in one step.
pub const MAX_SUBTREE_DELETE_NODES: usize = 64;

/// A single map edit requested by the model or an MCP `apply_actions` call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MapAction {
    /// Adds one node and optionally records a temporary id for later actions.
    AddNode {
        /// Existing id or a temp id created earlier in this plan.
        parent_id: String,
        /// New label.
        text: String,
        /// Child position; omitted appends.
        #[serde(default)]
        index: Option<usize>,
        /// Optional alias usable by later actions in the same plan.
        #[serde(default)]
        temp_id: Option<String>,
        /// Optional note.
        #[serde(default)]
        note: Option<String>,
        /// Optional `#RRGGBB`/`#RRGGBBAA` color.
        #[serde(default)]
        color: Option<String>,
        /// Optional collapsed state.
        #[serde(default)]
        collapsed: Option<bool>,
    },

    /// Adds a nested subtree in one action.
    AddTree {
        /// Existing id or a temp id created earlier in this plan.
        parent_id: String,
        /// Root and descendants of the new subtree.
        node: ActionNode,
        /// Child position; omitted appends.
        #[serde(default)]
        index: Option<usize>,
        /// Optional alias for the new subtree root.
        #[serde(default)]
        temp_id: Option<String>,
    },

    /// Inserts a Markdown outline below a node.
    AddSubtreeFromMarkdown {
        /// Existing id or a temp id created earlier in this plan.
        parent_id: String,
        /// Single-root Markdown outline.
        markdown: String,
        /// Child position; omitted appends.
        #[serde(default)]
        index: Option<usize>,
    },

    /// Changes one or more fields of an existing or newly added node.
    UpdateNode {
        /// Existing id or a temp id created earlier in this plan.
        node_id: String,
        /// New label.
        #[serde(default)]
        text: Option<String>,
        /// New note.
        #[serde(default)]
        note: Option<String>,
        /// New color; an empty string clears it.
        #[serde(default)]
        color: Option<String>,
        /// New collapsed state.
        #[serde(default)]
        collapsed: Option<bool>,
    },

    /// Reparents a node.
    MoveNode {
        /// Node to move.
        node_id: String,
        /// New parent.
        new_parent_id: String,
        /// Position below the new parent; omitted appends.
        #[serde(default)]
        index: Option<usize>,
    },

    /// Removes a node and its subtree.
    DeleteNode {
        /// Node to remove.
        node_id: String,
    },

    /// Sets or clears the external link of a node.
    SetNodeLink {
        /// Existing id or a temp id created earlier in this plan.
        node_id: String,
        /// `http`/`https` URL or local file path; an empty string clears it.
        link: String,
    },

    /// Adds a cross-link between two branches.
    AddCrossLink {
        /// Existing id or a temp id created earlier in this plan.
        from_id: String,
        /// Existing id or a temp id created earlier in this plan.
        to_id: String,
        /// Optional short label.
        #[serde(default)]
        label: Option<String>,
    },

    /// Removes the cross-link between two branches.
    RemoveCrossLink {
        /// Existing id or a temp id created earlier in this plan.
        from_id: String,
        /// Existing id or a temp id created earlier in this plan.
        to_id: String,
    },

    /// Sets or clears the label of an existing cross-link.
    SetCrossLinkLabel {
        /// Existing id or a temp id created earlier in this plan.
        from_id: String,
        /// Existing id or a temp id created earlier in this plan.
        to_id: String,
        /// New label; an empty string clears it.
        #[serde(default)]
        label: Option<String>,
    },

    /// Changes the layout algorithm.
    SetLayout {
        /// `radial`, `logical`, `tree`, or `bilateral`.
        layout: String,
    },

    /// Changes the document title.
    SetTitle {
        /// New title (maximum 10,000 characters).
        title: String,
    },

    /// Changes the theme.
    SetTheme {
        /// `dark`, `light`, `paper`, or `ocean`.
        theme: String,
    },
}

/// A node in an [`MapAction::AddTree`] action.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ActionNode {
    /// Label.
    pub text: String,
    /// Optional note.
    #[serde(default)]
    pub note: Option<String>,
    /// Optional color.
    #[serde(default)]
    pub color: Option<String>,
    /// Optional collapsed state.
    #[serde(default)]
    pub collapsed: Option<bool>,
    /// Child nodes, in display order.
    #[serde(default)]
    pub children: Vec<ActionNode>,
}

impl Clone for ActionNode {
    fn clone(&self) -> Self {
        // Post-order with an explicit stack; deep action trees must not use
        // the native call stack.
        enum Task<'a> {
            Enter(&'a ActionNode),
            Exit(&'a ActionNode, usize),
        }
        let mut stack = vec![Task::Enter(self)];
        let mut done: Vec<ActionNode> = Vec::new();
        while let Some(task) = stack.pop() {
            match task {
                Task::Enter(node) => {
                    stack.push(Task::Exit(node, node.children.len()));
                    for child in node.children.iter().rev() {
                        stack.push(Task::Enter(child));
                    }
                }
                Task::Exit(node, child_count) => {
                    let children = done.split_off(done.len() - child_count);
                    done.push(ActionNode {
                        text: node.text.clone(),
                        note: node.note.clone(),
                        color: node.color.clone(),
                        collapsed: node.collapsed,
                        children,
                    });
                }
            }
        }
        done.pop().expect("the root is always visited")
    }
}

impl PartialEq for ActionNode {
    fn eq(&self, other: &Self) -> bool {
        let mut stack = vec![(self, other)];
        while let Some((left, right)) = stack.pop() {
            if left.text != right.text
                || left.note != right.note
                || left.color != right.color
                || left.collapsed != right.collapsed
                || left.children.len() != right.children.len()
            {
                return false;
            }
            stack.extend(left.children.iter().zip(right.children.iter()));
        }
        true
    }
}

impl Drop for ActionNode {
    fn drop(&mut self) {
        let mut stack = std::mem::take(&mut self.children);
        while let Some(mut node) = stack.pop() {
            stack.extend(std::mem::take(&mut node.children));
        }
    }
}

/// One assistant turn: a reply for the user and optional map edits.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    /// Short response shown in the chat.
    #[serde(default, deserialize_with = "null_as_default")]
    pub reply: String,
    /// Edits to apply in order.
    #[serde(default, deserialize_with = "null_as_default")]
    pub actions: Vec<MapAction>,
}

/// Counts and ids produced by applying a plan.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplySummary {
    /// Number of actions applied.
    pub applied: usize,
    /// Ids created, changed or removed, in execution order.
    pub node_ids: Vec<String>,
}

/// One concrete change shown in an AI preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewChange {
    /// A new node and its parent.
    Added {
        id: String,
        text: String,
        parent: String,
    },
    /// A field of an existing node.
    Updated {
        id: String,
        field: String,
        before: String,
        after: String,
    },
    /// A node moved to another parent or position.
    Moved {
        id: String,
        from_parent: String,
        from_index: usize,
        to_parent: String,
        to_index: usize,
    },
    /// A node and its subtree removed.
    Deleted {
        id: String,
        text: String,
        parent: String,
    },
    /// A cross-link between two branches added.
    LinkAdded {
        from: String,
        to: String,
        label: String,
    },
    /// A cross-link between two branches removed.
    LinkRemoved { from: String, to: String },
    /// The label of a cross-link changed.
    LinkUpdated {
        from: String,
        to: String,
        before: String,
        after: String,
    },
    /// A document-wide property: title, theme, layout or sources.
    Global {
        field: String,
        before: String,
        after: String,
    },
}

impl PreviewChange {
    /// Stable ordering key for the preview list.
    #[must_use]
    fn sort_key(&self) -> (u8, &str, u8) {
        match self {
            Self::Added { id, .. } => (0, id, 0),
            Self::Updated { id, field, .. } => (1, id, field_rank(field)),
            Self::Moved { id, .. } => (2, id, 0),
            Self::Deleted { id, .. } => (3, id, 0),
            Self::LinkAdded { from, .. } | Self::LinkRemoved { from, .. } => (4, from, 0),
            Self::LinkUpdated { from, .. } => (4, from, 1),
            Self::Global { field, .. } => (4, field, 2),
        }
    }
}

/// Stable field order when one node changes more than one property.
fn field_rank(field: &str) -> u8 {
    match field {
        "text" => 0,
        "note" => 1,
        "link" => 2,
        "color" => 3,
        "collapsed" => 4,
        _ => 5,
    }
}

/// Result of simulating a plan on a copy of the document.
#[derive(Clone, Debug, PartialEq)]
pub struct PlanPreview {
    /// Assistant reply to show with the preview.
    pub reply: String,
    /// The plan that produced this preview.
    pub plan: Plan,
    /// Structured changes, in a stable order.
    pub changes: Vec<PreviewChange>,
    /// Snapshot of the source document used to reject stale confirmations.
    /// For document modes this is the live document at response time, even
    /// though `result` was generated from a separate blank template.
    pub expected: MindMap,
    /// The complete document produced by applying the plan to the request base.
    ///
    /// New-document previews use this directly; incremental edits still apply
    /// the action list so they participate in the editor's undo history.
    pub result: MindMap,
}

impl PlanPreview {
    /// Number of destructive operations (deleted nodes) in this preview.
    #[must_use]
    pub fn destructive(&self) -> usize {
        self.changes
            .iter()
            .filter(|change| matches!(change, PreviewChange::Deleted { .. }))
            .count()
    }

    /// Whether the preview contains destructive operations.
    #[must_use]
    pub fn is_destructive(&self) -> bool {
        self.destructive() > 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NodeSnapshot {
    text: String,
    note: String,
    link: Option<String>,
    color: Option<String>,
    collapsed: bool,
    parent: String,
    index: usize,
}

fn snapshot_nodes(map: &MindMap) -> HashMap<String, NodeSnapshot> {
    let mut out = HashMap::with_capacity(map.node_count());
    let mut stack = vec![(&map.root, "", 0usize)];
    while let Some((node, parent, index)) = stack.pop() {
        out.insert(
            node.id.clone(),
            NodeSnapshot {
                text: node.text.clone(),
                note: node.note.clone(),
                link: node.link.clone(),
                color: node.color.clone(),
                collapsed: node.collapsed,
                parent: parent.to_owned(),
                index,
            },
        );
        stack.extend(
            node.children
                .iter()
                .enumerate()
                .rev()
                .map(|(index, child)| (child, node.id.as_str(), index)),
        );
    }
    out
}

/// Compares two documents and describes every concrete difference.
fn diff_maps(map: &MindMap, draft: &MindMap) -> Vec<PreviewChange> {
    let before = snapshot_nodes(map);
    let after = snapshot_nodes(draft);
    let mut changes = Vec::new();

    for (id, current) in &after {
        match before.get(id) {
            None => changes.push(PreviewChange::Added {
                id: id.clone(),
                text: current.text.clone(),
                parent: current.parent.clone(),
            }),
            Some(previous) => {
                if previous.text != current.text {
                    changes.push(PreviewChange::Updated {
                        id: id.clone(),
                        field: "text".to_owned(),
                        before: previous.text.clone(),
                        after: current.text.clone(),
                    });
                }
                if previous.note != current.note {
                    changes.push(PreviewChange::Updated {
                        id: id.clone(),
                        field: "note".to_owned(),
                        before: previous.note.clone(),
                        after: current.note.clone(),
                    });
                }
                if previous.link != current.link {
                    changes.push(PreviewChange::Updated {
                        id: id.clone(),
                        field: "link".to_owned(),
                        before: previous.link.clone().unwrap_or_default(),
                        after: current.link.clone().unwrap_or_default(),
                    });
                }
                if previous.color != current.color {
                    changes.push(PreviewChange::Updated {
                        id: id.clone(),
                        field: "color".to_owned(),
                        before: previous.color.clone().unwrap_or_default(),
                        after: current.color.clone().unwrap_or_default(),
                    });
                }
                if previous.collapsed != current.collapsed {
                    changes.push(PreviewChange::Updated {
                        id: id.clone(),
                        field: "collapsed".to_owned(),
                        before: previous.collapsed.to_string(),
                        after: current.collapsed.to_string(),
                    });
                }
                if previous.parent != current.parent || previous.index != current.index {
                    changes.push(PreviewChange::Moved {
                        id: id.clone(),
                        from_parent: previous.parent.clone(),
                        from_index: previous.index,
                        to_parent: current.parent.clone(),
                        to_index: current.index,
                    });
                }
            }
        }
    }
    for (id, previous) in &before {
        if !after.contains_key(id) {
            changes.push(PreviewChange::Deleted {
                id: id.clone(),
                text: previous.text.clone(),
                parent: previous.parent.clone(),
            });
        }
    }

    let link_key = |link: &mappamente_core::Link| {
        if link.from <= link.to {
            (link.from.clone(), link.to.clone())
        } else {
            (link.to.clone(), link.from.clone())
        }
    };
    let node_text = |id: &str, snapshots: &HashMap<String, NodeSnapshot>| {
        snapshots
            .get(id)
            .map(|node| node.text.clone())
            .unwrap_or_else(|| id.to_owned())
    };
    let before_links: HashMap<(String, String), &mappamente_core::Link> = map
        .links
        .iter()
        .map(|link| (link_key(link), link))
        .collect();
    let after_links: HashMap<(String, String), &mappamente_core::Link> = draft
        .links
        .iter()
        .map(|link| (link_key(link), link))
        .collect();
    for (key, link) in &after_links {
        let from_text = node_text(&link.from, &after);
        let to_text = node_text(&link.to, &after);
        match before_links.get(key) {
            None => changes.push(PreviewChange::LinkAdded {
                from: from_text,
                to: to_text,
                label: link.label.clone().unwrap_or_default(),
            }),
            Some(previous) if previous.label != link.label => {
                changes.push(PreviewChange::LinkUpdated {
                    from: from_text,
                    to: to_text,
                    before: previous.label.clone().unwrap_or_default(),
                    after: link.label.clone().unwrap_or_default(),
                });
            }
            Some(_) => {}
        }
    }
    for (key, link) in &before_links {
        if !after_links.contains_key(key) {
            changes.push(PreviewChange::LinkRemoved {
                from: node_text(&link.from, &before),
                to: node_text(&link.to, &before),
            });
        }
    }

    let globals = [
        ("title", map.title.clone(), draft.title.clone()),
        ("theme", map.theme.clone(), draft.theme.clone()),
        (
            "layout",
            format!("{:?}", map.layout),
            format!("{:?}", draft.layout),
        ),
        (
            "sources",
            format!("{:?}", map.sources),
            format!("{:?}", draft.sources),
        ),
    ];
    for (field, old, new) in globals {
        if old != new {
            changes.push(PreviewChange::Global {
                field: field.to_owned(),
                before: old,
                after: new,
            });
        }
    }
    changes.sort_by(|left, right| left.sort_key().cmp(&right.sort_key()));
    changes
}

/// Builds a faithful preview by applying `plan` to a clone of `map`.
/// The live document is never modified.
///
/// # Errors
/// Returns [`ActionError::InvalidAction`] when the plan cannot be applied or the
/// resulting document fails validation. No partial preview is returned.
pub fn build_preview(map: &MindMap, plan: &Plan) -> std::result::Result<PlanPreview, ActionError> {
    let mut draft = map.clone();
    apply_actions(&mut draft, &plan.actions)
        .map_err(|error| ActionError::InvalidAction(error.to_string()))?;
    draft
        .validate()
        .map_err(|error| ActionError::InvalidAction(format!("validation failed: {error}")))?;

    let changes = diff_maps(map, &draft);
    Ok(PlanPreview {
        reply: plan.reply.clone(),
        plan: plan.clone(),
        changes,
        expected: map.clone(),
        result: draft,
    })
}

/// Parses a model response into a [`Plan`].
///
/// Accepts plain JSON, a fenced code block, JSON surrounded by prose, and a
/// bare array of actions (treated as a plan with an empty reply).
pub fn parse_plan(raw: &str) -> std::result::Result<Plan, ActionError> {
    let text = strip_code_fence(raw);
    let mut candidates = vec![text];
    if let Some((start, end)) = json_slice(text)
        && (start != 0 || end != text.len())
    {
        candidates.push(&text[start..end]);
    }

    let mut last_error = None;
    for candidate in candidates {
        match first_json::<Plan>(candidate) {
            Ok(plan) => return Ok(plan),
            Err(plan_error) => match first_json::<Vec<MapAction>>(candidate) {
                Ok(actions) => {
                    return Ok(Plan {
                        reply: String::new(),
                        actions,
                    });
                }
                Err(_) => last_error = Some(plan_error),
            },
        }
    }

    let error = last_error
        .map(|error| error.to_string())
        .unwrap_or_else(|| "empty response".to_owned());
    Err(ActionError::InvalidResponse(format!(
        "{error} (response began with {:?})",
        excerpt(text)
    )))
}

/// Applies actions in order to `map`.
///
/// The caller should run this inside [`mappamente_core::MindMap::edit`] or
/// [`mappamente_core::Editor::apply`] so a failure rolls the whole plan back.
pub fn apply_actions(map: &mut MindMap, actions: &[MapAction]) -> Result<ApplySummary> {
    if actions.len() > MAX_ACTIONS_PER_PLAN {
        return Err(Error::Parse(format!(
            "plan has {} actions; maximum {MAX_ACTIONS_PER_PLAN}",
            actions.len()
        )));
    }
    let planned = planned_nodes(actions);
    if planned > MAX_NODES_PER_PLAN {
        return Err(Error::Parse(format!(
            "plan would create {planned} nodes; maximum {MAX_NODES_PER_PLAN}"
        )));
    }
    let deletions = actions
        .iter()
        .filter(|action| matches!(action, MapAction::DeleteNode { .. }))
        .count();
    if deletions > MAX_DELETIONS_PER_PLAN {
        return Err(Error::Parse(format!(
            "plan deletes {deletions} nodes; maximum {MAX_DELETIONS_PER_PLAN}. Remove nodes in smaller turns."
        )));
    }
    // Budgets must consider the whole plan: eight actions could otherwise
    // remove eight large subtrees and destroy most of the map in one turn.
    let removable = planned_deletions(map, actions);
    let budget = (map.node_count() / 10).clamp(1, MAX_SUBTREE_DELETE_NODES);
    if removable > budget {
        return Err(Error::Parse(format!(
            "plan would delete {removable} nodes; at most {budget} can be removed in one turn"
        )));
    }
    let mut summary = ApplySummary::default();
    let mut temps = HashMap::new();
    for (index, action) in actions.iter().enumerate() {
        apply_one(map, action, &mut temps, &mut summary)
            .map_err(|error| Error::Parse(format!("AI action {}: {error}", index + 1)))?;
    }
    Ok(summary)
}

/// Applies a single action without the assistant's plan-level budgets.
///
/// MCP tools use this so an explicit `delete_node` can remove a large subtree,
/// while both interfaces still share the same validation and edit semantics.
pub fn apply_action(map: &mut MindMap, action: &MapAction) -> Result<ApplySummary> {
    let mut summary = ApplySummary::default();
    let mut temps = HashMap::new();
    apply_one(map, action, &mut temps, &mut summary)?;
    Ok(summary)
}

/// Conservative estimate of the nodes a plan would create, used for the budget
/// check before any mutation happens.
/// Mirrors `mappamente_core::io::markdown::bullet_label` so the budget cannot
/// be bypassed by using tabs or a bare `-` instead of `- `.
fn is_markdown_bullet(line: &str) -> bool {
    let mut chars = line.chars();
    if !matches!(chars.next(), Some('-' | '*' | '+')) {
        return false;
    }
    matches!(chars.next(), None | Some(' ' | '\t'))
}

/// Number of existing nodes a plan would delete. Temp ids created earlier in
/// the same plan are ignored: they are new content, not the user's data.
fn planned_deletions(map: &MindMap, actions: &[MapAction]) -> usize {
    let mut temps = std::collections::HashSet::new();
    let mut total = 0usize;
    for action in actions {
        match action {
            MapAction::AddNode { temp_id, .. } | MapAction::AddTree { temp_id, .. } => {
                if let Some(id) = temp_id {
                    temps.insert(id.trim().to_owned());
                }
            }
            MapAction::DeleteNode { node_id } if !temps.contains(node_id.trim()) => {
                total += map
                    .find(node_id)
                    .map_or(0, mappamente_core::model::Node::node_count);
            }
            _ => {}
        }
    }
    total
}

fn planned_nodes(actions: &[MapAction]) -> usize {
    fn tree_nodes(root: &ActionNode) -> usize {
        let mut count = 0;
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            count += 1;
            stack.extend(node.children.iter());
        }
        count
    }
    actions
        .iter()
        .map(|action| match action {
            MapAction::AddNode { .. } => 1,
            MapAction::AddTree { node, .. } => tree_nodes(node),
            MapAction::AddSubtreeFromMarkdown { markdown, .. } => markdown
                .lines()
                .filter(|line| is_markdown_bullet(line.trim_start()))
                .count(),
            _ => 0,
        })
        .sum()
}

fn apply_one(
    map: &mut MindMap,
    action: &MapAction,
    temps: &mut HashMap<String, String>,
    summary: &mut ApplySummary,
) -> Result<()> {
    match action {
        MapAction::AddNode {
            parent_id,
            text,
            index,
            temp_id,
            note,
            color,
            collapsed,
        } => {
            check_text("text", text)?;
            if let Some(note) = note {
                check_text("note", note)?;
            }
            let parent = resolve(temps, parent_id);
            let id = map.add_child_at(&parent, index.unwrap_or(usize::MAX), text.clone())?;
            apply_fields(map, &id, note.as_deref(), color.as_deref(), *collapsed)?;
            remember_temp(map, temps, temp_id.as_deref(), &id)?;
            summary.node_ids.push(id);
        }
        MapAction::AddTree {
            parent_id,
            node,
            index,
            temp_id,
        } => {
            let parent = resolve(temps, parent_id);
            let id = add_tree(map, &parent, index.unwrap_or(usize::MAX), node)?;
            remember_temp(map, temps, temp_id.as_deref(), &id)?;
            summary.node_ids.push(id);
        }
        MapAction::AddSubtreeFromMarkdown {
            parent_id,
            markdown: outline,
            index,
        } => {
            if outline.chars().count() > MAX_MARKDOWN_CHARS {
                return Err(Error::Parse(format!(
                    "markdown is too long ({} characters; maximum {MAX_MARKDOWN_CHARS})",
                    outline.chars().count()
                )));
            }
            let parent = resolve(temps, parent_id);
            let ids = markdown::insert_markdown_children(
                map,
                &parent,
                index.unwrap_or(usize::MAX),
                outline,
            )?;
            summary.node_ids.extend(ids);
        }
        MapAction::UpdateNode {
            node_id,
            text,
            note,
            color,
            collapsed,
        } => {
            if text.is_none() && note.is_none() && color.is_none() && collapsed.is_none() {
                return Err(Error::Parse("update_node has no fields".to_owned()));
            }
            if let Some(text) = text {
                check_text("text", text)?;
            }
            if let Some(note) = note {
                check_text("note", note)?;
            }
            let id = resolve(temps, node_id);
            apply_fields(map, &id, note.as_deref(), color.as_deref(), *collapsed)?;
            if let Some(text) = text {
                map.set_text(&id, text.clone())?;
            }
            summary.node_ids.push(id);
        }
        MapAction::MoveNode {
            node_id,
            new_parent_id,
            index,
        } => {
            let id = resolve(temps, node_id);
            let parent = resolve(temps, new_parent_id);
            map.move_node(&id, &parent, index.unwrap_or(usize::MAX))?;
            summary.node_ids.push(id);
        }
        MapAction::DeleteNode { node_id } => {
            let id = resolve(temps, node_id);
            let removed = map.remove(&id)?;
            summary.node_ids.push(removed.id.clone());
        }
        MapAction::SetNodeLink { node_id, link } => {
            let id = resolve(temps, node_id);
            let link = link.trim();
            let link = if link.is_empty() { None } else { Some(link) };
            map.set_link(&id, link)?;
            summary.node_ids.push(id);
        }
        MapAction::AddCrossLink {
            from_id,
            to_id,
            label,
        } => {
            let from = resolve(temps, from_id);
            let to = resolve(temps, to_id);
            map.add_cross_link(&from, &to, label.as_deref())?;
            summary.node_ids.push(from);
            summary.node_ids.push(to);
        }
        MapAction::RemoveCrossLink { from_id, to_id } => {
            let from = resolve(temps, from_id);
            let to = resolve(temps, to_id);
            map.remove_cross_link(&from, &to)?;
            summary.node_ids.push(from);
            summary.node_ids.push(to);
        }
        MapAction::SetCrossLinkLabel {
            from_id,
            to_id,
            label,
        } => {
            let from = resolve(temps, from_id);
            let to = resolve(temps, to_id);
            map.set_cross_link_label(&from, &to, label.as_deref())?;
            summary.node_ids.push(from);
            summary.node_ids.push(to);
        }
        MapAction::SetLayout { layout } => {
            map.set_layout(parse_layout(layout)?);
        }
        MapAction::SetTitle { title } => {
            check_text("title", title)?;
            map.title = title.clone();
        }
        MapAction::SetTheme { theme } => {
            let canonical = Palette::NAMES
                .iter()
                .find(|name| name.eq_ignore_ascii_case(theme))
                .ok_or_else(|| {
                    Error::Parse(format!(
                        "unknown theme {theme:?}; expected dark, light, paper or ocean"
                    ))
                })?;
            map.theme = (*canonical).to_owned();
        }
    }
    summary.applied += 1;
    Ok(())
}

fn add_tree(map: &mut MindMap, parent: &str, index: usize, node: &ActionNode) -> Result<String> {
    // Pre-order with an explicit stack. Children are queued in reverse so the
    // insertion order and the order of validation errors are unchanged.
    let mut stack: Vec<(&ActionNode, String, usize)> = vec![(node, parent.to_owned(), index)];
    let mut root_id = None;
    while let Some((node, parent, index)) = stack.pop() {
        check_text("text", &node.text)?;
        if let Some(note) = &node.note {
            check_text("note", note)?;
        }
        let id = map.add_child_at(&parent, index, node.text.clone())?;
        apply_fields(
            map,
            &id,
            node.note.as_deref(),
            node.color.as_deref(),
            node.collapsed,
        )?;
        if root_id.is_none() {
            root_id = Some(id.clone());
        }
        stack.extend(
            node.children
                .iter()
                .rev()
                .map(|child| (child, id.clone(), usize::MAX)),
        );
    }
    root_id.ok_or_else(|| Error::Parse("empty action tree".to_owned()))
}

fn apply_fields(
    map: &mut MindMap,
    id: &str,
    note: Option<&str>,
    color: Option<&str>,
    collapsed: Option<bool>,
) -> Result<()> {
    if let Some(note) = note {
        map.set_note(id, note)?;
    }
    if let Some(color) = color {
        let color = if color.is_empty() { None } else { Some(color) };
        map.set_color(id, color)?;
    }
    if let Some(collapsed) = collapsed {
        map.set_collapsed(id, collapsed)?;
    }
    Ok(())
}

fn remember_temp(
    map: &MindMap,
    temps: &mut HashMap<String, String>,
    temp_id: Option<&str>,
    real_id: &str,
) -> Result<()> {
    let Some(temp_id) = temp_id else {
        return Ok(());
    };
    let temp_id = temp_id.trim();
    if temp_id.is_empty() {
        return Err(Error::Parse("temp_id cannot be empty".to_owned()));
    }
    if map.find(temp_id).is_some() {
        return Err(Error::Parse(format!(
            "temp_id {temp_id:?} collides with an existing node"
        )));
    }
    if temps
        .insert(temp_id.to_owned(), real_id.to_owned())
        .is_some()
    {
        return Err(Error::Parse(format!("duplicate temp_id {temp_id:?}")));
    }
    Ok(())
}

fn resolve(temps: &HashMap<String, String>, id: &str) -> String {
    temps.get(id).cloned().unwrap_or_else(|| id.to_owned())
}

fn check_text(field: &str, text: &str) -> Result<()> {
    let chars = text.chars().count();
    if chars > MAX_TEXT_CHARS {
        return Err(Error::Parse(format!(
            "{field} is too long ({chars} characters; maximum {MAX_TEXT_CHARS})"
        )));
    }
    Ok(())
}

fn parse_layout(value: &str) -> Result<LayoutKind> {
    let lowered = value.to_ascii_lowercase();
    LayoutKind::parse(&lowered).ok_or_else(|| {
        Error::Parse(format!(
            "unknown layout {lowered:?}; expected radial, logical, tree or down"
        ))
    })
}

fn strip_code_fence(raw: &str) -> &str {
    let text = raw.trim_start_matches('\u{feff}').trim();
    let Some(rest) = text.strip_prefix("```") else {
        return text;
    };
    let rest = rest.trim_start_matches(['\r', '\n']);
    let rest = match rest.find(['\n', '\r']) {
        Some(index)
            if !rest[..index].trim_start().starts_with('{')
                && !rest[..index].trim_start().starts_with('[') =>
        {
            &rest[index + 1..]
        }
        _ => rest,
    };
    rest.strip_suffix("```").unwrap_or(rest).trim()
}

/// Parses the first JSON value and ignores anything after it, so trailing
/// prose, a duplicated closing brace or a second object from the model do not
/// invalidate an otherwise valid plan.
fn first_json<T: DeserializeOwned>(text: &str) -> std::result::Result<T, serde_json::Error> {
    match serde_json::Deserializer::from_str(text)
        .into_iter::<T>()
        .next()
    {
        Some(result) => result,
        None => serde_json::from_str::<T>(text),
    }
}

fn json_slice(text: &str) -> Option<(usize, usize)> {
    let start = text.find(['{', '['])?;
    let end = text.rfind(['}', ']'])?;
    (end > start).then_some((start, end + 1))
}

fn excerpt(text: &str) -> String {
    text.chars().take(120).collect()
}

fn null_as_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_match_the_core_definitions() {
        assert_eq!(MAX_TEXT_CHARS, mappamente_core::MAX_TEXT_CHARS);
        assert_eq!(MAX_MARKDOWN_CHARS, mappamente_core::MAX_MARKDOWN_CHARS);
    }

    fn root_id(map: &MindMap) -> String {
        map.root.id.clone()
    }

    #[test]
    fn build_preview_reports_an_added_node_without_touching_the_map() {
        let map = MindMap::new("Map", "Root");
        let root = root_id(&map);
        let plan = Plan {
            reply: String::new(),
            actions: vec![MapAction::AddNode {
                parent_id: root.clone(),
                text: "New".to_owned(),
                index: None,
                temp_id: None,
                note: None,
                color: None,
                collapsed: None,
            }],
        };

        let preview = build_preview(&map, &plan).unwrap();
        assert!(
            preview
                .changes
                .iter()
                .any(|change| matches!(change, PreviewChange::Added { text, .. } if text == "New"))
        );
        assert_eq!(map.root.text, "Root");
        assert!(map.root.children.is_empty());
    }

    fn with_actions(actions: Vec<MapAction>) -> Plan {
        Plan {
            reply: String::new(),
            actions,
        }
    }

    #[test]
    fn build_preview_without_actions_has_no_changes() {
        let map = MindMap::new("Map", "Root");
        let preview = build_preview(&map, &with_actions(Vec::new())).unwrap();
        assert!(preview.changes.is_empty());
        assert!(!preview.is_destructive());
    }

    #[test]
    fn build_preview_reports_an_updated_node() {
        let map = MindMap::new("Map", "Root");
        let root = root_id(&map);
        let preview = build_preview(
            &map,
            &with_actions(vec![MapAction::UpdateNode {
                node_id: root.clone(),
                text: Some("Changed".to_owned()),
                note: None,
                color: None,
                collapsed: None,
            }]),
        )
        .unwrap();
        assert!(preview.changes.iter().any(
            |change| matches!(change, PreviewChange::Updated { id, field, before, after }
                if id == &root && field == "text" && before == "Root" && after == "Changed")
        ));
    }

    #[test]
    fn multiple_updates_on_the_same_node_keep_a_stable_field_order() {
        let map = MindMap::new("Map", "Root");
        let root = root_id(&map);
        let preview = build_preview(
            &map,
            &with_actions(vec![MapAction::UpdateNode {
                node_id: root,
                text: Some("Changed".to_owned()),
                note: Some("A note".to_owned()),
                color: Some("#ff8800".to_owned()),
                collapsed: Some(true),
            }]),
        )
        .unwrap();

        let fields: Vec<&str> = preview
            .changes
            .iter()
            .filter_map(|change| match change {
                PreviewChange::Updated { field, .. } => Some(field.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(fields, ["text", "note", "color", "collapsed"]);
    }

    #[test]
    fn build_preview_reports_a_moved_node() {
        let mut map = MindMap::new("Map", "Root");
        let root = root_id(&map);
        let a = map.add_child(&root, "A").unwrap();
        let b = map.add_child(&root, "B").unwrap();
        let preview = build_preview(
            &map,
            &with_actions(vec![MapAction::MoveNode {
                node_id: a.clone(),
                new_parent_id: b.clone(),
                index: None,
            }]),
        )
        .unwrap();
        assert!(preview.changes.iter().any(
            |change| matches!(change, PreviewChange::Moved { id, from_parent, to_parent, .. }
                if id == &a && from_parent == &root && to_parent == &b)
        ));
    }

    #[test]
    fn build_preview_reports_a_deleted_node_as_destructive() {
        let mut map = MindMap::new("Map", "Root");
        let root = root_id(&map);
        let child = map.add_child(&root, "Doomed").unwrap();
        let preview = build_preview(
            &map,
            &with_actions(vec![MapAction::DeleteNode {
                node_id: child.clone(),
            }]),
        )
        .unwrap();
        assert!(preview.changes.iter().any(
            |change| matches!(change, PreviewChange::Deleted { id, text, .. }
                if id == &child && text == "Doomed")
        ));
        assert!(preview.is_destructive());
    }

    #[test]
    fn build_preview_reports_several_operations_in_one_plan() {
        let mut map = MindMap::new("Map", "Root");
        let root = root_id(&map);
        let child = map.add_child(&root, "Old").unwrap();
        let actions = vec![
            MapAction::AddNode {
                parent_id: root.clone(),
                text: "New".to_owned(),
                index: None,
                temp_id: None,
                note: None,
                color: None,
                collapsed: None,
            },
            MapAction::UpdateNode {
                node_id: child.clone(),
                text: Some("Updated".to_owned()),
                note: None,
                color: None,
                collapsed: None,
            },
            MapAction::SetTitle {
                title: "Renamed".to_owned(),
            },
        ];
        let preview = build_preview(&map, &with_actions(actions)).unwrap();
        assert!(
            preview
                .changes
                .iter()
                .any(|change| matches!(change, PreviewChange::Added { text, .. } if text == "New"))
        );
        assert!(preview.changes.iter().any(
            |change| matches!(change, PreviewChange::Updated { id, after, .. }
                if id == &child && after == "Updated")
        ));
        assert!(preview.changes.iter().any(
            |change| matches!(change, PreviewChange::Global { field, after, .. }
                if field == "title" && after == "Renamed")
        ));
    }

    #[test]
    fn build_preview_reports_title_theme_and_layout_changes() {
        let map = MindMap::new("Map", "Root");
        let actions = vec![
            MapAction::SetTitle {
                title: "New title".to_owned(),
            },
            MapAction::SetTheme {
                theme: "ocean".to_owned(),
            },
            MapAction::SetLayout {
                layout: "logical".to_owned(),
            },
        ];
        let preview = build_preview(&map, &with_actions(actions)).unwrap();
        for field in ["title", "theme", "layout"] {
            assert!(
                preview
                    .changes
                    .iter()
                    .any(|change| matches!(change, PreviewChange::Global { field: name, .. } if name == field)),
                "missing global change for {field}"
            );
        }
    }

    #[test]
    fn diff_maps_reports_link_and_source_changes() {
        use mappamente_core::model::{Link, Source};

        let before = MindMap::new("Map", "Root");
        let mut after = before.clone();
        let node = after.add_child(&after.root.id.clone(), "Child").unwrap();
        after.links.push(Link {
            from: after.root.id.clone(),
            to: node.clone(),
            label: None,
        });
        after.sources.push(Source {
            title: "Ref".to_owned(),
            location: "https://example.com".to_owned(),
        });
        let changes = diff_maps(&before, &after);
        assert!(changes.iter().any(|change| matches!(
            change,
            PreviewChange::LinkAdded { from, to, .. } if from == "Root" && to == "Child"
        )));
        assert!(changes.iter().any(
            |change| matches!(change, PreviewChange::Global { field, .. } if field == "sources")
        ));
    }

    #[test]
    fn build_preview_rejects_an_invalid_plan() {
        let map = MindMap::new("Map", "Root");
        let preview = build_preview(
            &map,
            &with_actions(vec![MapAction::AddNode {
                parent_id: "n_missing".to_owned(),
                text: "Orphan".to_owned(),
                index: None,
                temp_id: None,
                note: None,
                color: None,
                collapsed: None,
            }]),
        );
        assert!(preview.is_err());
        assert!(
            preview
                .unwrap_err()
                .to_string()
                .contains("invalid AI action")
        );
    }

    #[test]
    fn build_preview_rejects_a_document_that_fails_final_validation() {
        use mappamente_core::model::Link;

        let mut map = MindMap::new("Map", "Root");
        map.links.push(Link {
            from: "n_missing".to_owned(),
            to: "n_also_missing".to_owned(),
            label: None,
        });
        let original = map.clone();
        let result = build_preview(
            &map,
            &with_actions(vec![MapAction::SetTitle {
                title: "Renamed".to_owned(),
            }]),
        );
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("validation failed")
        );
        assert_eq!(map, original);
    }

    #[test]
    fn build_preview_never_mutates_the_original_document() {
        let mut map = MindMap::new("Map", "Root");
        let root = root_id(&map);
        map.add_child(&root, "Keep").unwrap();
        let original = map.clone();
        let actions = vec![
            MapAction::AddNode {
                parent_id: root.clone(),
                text: "Added".to_owned(),
                index: None,
                temp_id: None,
                note: None,
                color: None,
                collapsed: None,
            },
            MapAction::SetTitle {
                title: "Renamed".to_owned(),
            },
        ];
        let preview = build_preview(&map, &with_actions(actions)).unwrap();
        assert!(!preview.changes.is_empty());
        assert_eq!(map, original);
    }

    #[test]
    fn plan_budgets_are_enforced_before_mutation() {
        let mut map = MindMap::new("Budget", "Root");
        let root = root_id(&map);

        let many: Vec<MapAction> = (0..MAX_ACTIONS_PER_PLAN + 1)
            .map(|_| MapAction::SetTitle {
                title: "x".to_owned(),
            })
            .collect();
        assert!(apply_actions(&mut map, &many).is_err());

        let huge_tree = MapAction::AddTree {
            parent_id: root.clone(),
            node: ActionNode {
                text: "big".to_owned(),
                note: None,
                color: None,
                collapsed: None,
                children: (0..MAX_NODES_PER_PLAN)
                    .map(|_| ActionNode {
                        text: "child".to_owned(),
                        note: None,
                        color: None,
                        collapsed: None,
                        children: Vec::new(),
                    })
                    .collect(),
            },
            index: None,
            temp_id: None,
        };
        assert!(apply_actions(&mut map, &[huge_tree]).is_err());

        let many_deletes: Vec<MapAction> = (0..MAX_DELETIONS_PER_PLAN + 1)
            .map(|_| MapAction::DeleteNode {
                node_id: root.clone(),
            })
            .collect();
        assert!(apply_actions(&mut map, &many_deletes).is_err());
        assert_eq!(map.node_count(), 1);
    }

    #[test]
    fn total_deletion_budget_protects_large_maps() {
        let mut map = MindMap::new("Large", "Root");
        let root = root_id(&map);
        let mut ids = Vec::new();
        for index in 0..100 {
            ids.push(map.add_child(&root, format!("node {index}")).unwrap());
        }
        let before = map.clone();
        let budget = map.node_count() / 10;
        let plan: Vec<MapAction> = ids
            .into_iter()
            .take(budget + 1)
            .map(|node_id| MapAction::DeleteNode { node_id })
            .collect();
        assert!(apply_actions(&mut map, &plan).is_err());
        assert_eq!(map, before);

        // A small deletion within the budget still works.
        let small = [MapAction::DeleteNode {
            node_id: before.root.children[0].id.clone(),
        }];
        assert!(apply_actions(&mut map, &small).is_ok());
        assert_eq!(map.node_count(), before.node_count() - 1);
    }

    #[test]
    fn delete_subtree_and_markdown_budget_cannot_be_bypassed() {
        let mut map = MindMap::new("Delete", "Root");
        let root = root_id(&map);
        let parent = map.add_child(&root, "Branch").unwrap();
        for index in 0..MAX_SUBTREE_DELETE_NODES + 1 {
            map.add_child(&parent, format!("child {index}")).unwrap();
        }
        let before = map.clone();
        let plan = [MapAction::DeleteNode {
            node_id: parent.clone(),
        }];
        assert!(apply_actions(&mut map, &plan).is_err());
        assert_eq!(map, before);

        // Tabs and bare bullets are valid Markdown bullets for the core parser;
        // the budget estimate must count them too.
        let mut tab_lines = String::from("- Root\n");
        for _ in 0..MAX_NODES_PER_PLAN + 1 {
            tab_lines.push_str("-\tchild\n");
        }
        let plan = [MapAction::AddSubtreeFromMarkdown {
            parent_id: root,
            markdown: tab_lines,
            index: None,
        }];
        assert!(apply_actions(&mut map, &plan).is_err());
        assert_eq!(map, before);
    }

    #[test]
    fn parses_plain_fenced_and_wrapped_json() {
        let raw = r#"{"reply":"ok","actions":[]}"#;
        assert_eq!(parse_plan(raw).unwrap().reply, "ok");

        let fenced = format!("```json\n{raw}\n```");
        assert_eq!(parse_plan(&fenced).unwrap().reply, "ok");

        let fenced_without_language = format!("```\n{raw}\n```");
        assert_eq!(parse_plan(&fenced_without_language).unwrap().reply, "ok");

        let wrapped = format!("Here is the plan:\n{raw}\nDone.");
        assert_eq!(parse_plan(&wrapped).unwrap().reply, "ok");
    }

    #[test]
    fn ignores_trailing_text_and_extra_braces() {
        let raw = r#"{"reply":"ok","actions":[]}"#;
        assert_eq!(
            parse_plan(&format!("{raw}\n\nFatto, fammi sapere!"))
                .unwrap()
                .reply,
            "ok"
        );
        assert_eq!(parse_plan(&format!("{raw}}}")).unwrap().reply, "ok");
        assert_eq!(
            parse_plan(&format!("{raw}\n{{\"reply\":\"second\"}}"))
                .unwrap()
                .reply,
            "ok"
        );

        let array = r#"[{"op":"set_title","title":"New"}]"#;
        assert_eq!(
            parse_plan(&format!("{array}\nDone."))
                .unwrap()
                .actions
                .len(),
            1
        );
    }

    #[test]
    fn parses_a_bare_action_array() {
        let raw = r#"[{"op":"set_title","title":"New"}]"#;
        let plan = parse_plan(raw).unwrap();
        assert!(plan.reply.is_empty());
        assert_eq!(plan.actions.len(), 1);
    }

    #[test]
    fn accepts_null_reply_and_actions() {
        let plan = parse_plan(r#"{"reply":null,"actions":null}"#).unwrap();
        assert!(plan.reply.is_empty());
        assert!(plan.actions.is_empty());
    }

    #[test]
    fn rejects_invalid_json() {
        let error = parse_plan("not json").unwrap_err();
        assert!(matches!(error, ActionError::InvalidResponse(_)));
    }

    #[test]
    fn applies_nested_trees_and_temp_ids() {
        let mut map = MindMap::new("Test", "Root");
        let root = root_id(&map);
        let plan = parse_plan(&format!(
            r#"{{"reply":"ok","actions":[
                {{"op":"add_node","parent_id":"{root}","text":"Branch","temp_id":"new1"}},
                {{"op":"add_node","parent_id":"new1","text":"Child"}},
                {{"op":"add_tree","parent_id":"new1","node":{{"text":"Tree","children":[{{"text":"Leaf"}}]}}}}
            ]}}"#
        ))
        .unwrap();

        let summary = map
            .edit(|draft| apply_actions(draft, &plan.actions))
            .unwrap();
        assert_eq!(summary.applied, 3);
        assert_eq!(summary.node_ids.len(), 3);
        let branch = map.find(&summary.node_ids[0]).unwrap();
        assert_eq!(branch.text, "Branch");
        assert_eq!(branch.children.len(), 2);
        assert_eq!(branch.children[0].text, "Child");
        assert_eq!(branch.children[1].text, "Tree");
        assert_eq!(branch.children[1].children[0].text, "Leaf");
        assert!(map.validate().is_ok());
    }

    #[test]
    fn updates_moves_and_deletes_nodes() {
        let mut map = MindMap::new("Test", "Root");
        let root = root_id(&map);
        let a = map.add_child(&root, "A").unwrap();
        let b = map.add_child(&root, "B").unwrap();
        let plan = parse_plan(&format!(
            r##"{{"reply":"ok","actions":[
                {{"op":"update_node","node_id":"{a}","text":"A2","note":"note","color":"#ff8800","collapsed":true}},
                {{"op":"move_node","node_id":"{b}","new_parent_id":"{a}","index":0}},
                {{"op":"delete_node","node_id":"{b}"}}
            ]}}"##
        ))
        .unwrap();

        map.edit(|draft| apply_actions(draft, &plan.actions))
            .unwrap();
        let a_node = map.find(&a).unwrap();
        assert_eq!(a_node.text, "A2");
        assert_eq!(a_node.note, "note");
        assert_eq!(a_node.color.as_deref(), Some("#ff8800"));
        assert!(a_node.collapsed);
        assert!(map.find(&b).is_none());
        assert_eq!(map.node_count(), 2);
    }

    #[test]
    fn changes_document_properties() {
        let mut map = MindMap::new("Test", "Root");
        let plan = parse_plan(
            r#"{"reply":"ok","actions":[
                {"op":"set_layout","layout":"tree"},
                {"op":"set_title","title":"Renamed"},
                {"op":"set_theme","theme":"OCEAN"}
            ]}"#,
        )
        .unwrap();
        map.edit(|draft| apply_actions(draft, &plan.actions))
            .unwrap();
        assert_eq!(map.layout, LayoutKind::Tree);
        assert_eq!(map.title, "Renamed");
        assert_eq!(map.theme, "ocean");
    }

    #[test]
    fn accepts_the_down_layout() {
        let mut map = MindMap::new("Test", "Root");
        let plan = parse_plan(r#"{"reply":"ok","actions":[{"op":"set_layout","layout":"down"}]}"#)
            .unwrap();
        map.edit(|draft| apply_actions(draft, &plan.actions))
            .unwrap();
        assert_eq!(map.layout, LayoutKind::Down);
        assert!(parse_layout("top-down").is_ok());
    }

    #[test]
    fn invalid_actions_roll_the_plan_back() {
        let mut map = MindMap::new("Test", "Root");
        let root = root_id(&map);
        let before = map.clone();
        let plan = parse_plan(&format!(
            r#"{{"reply":"ok","actions":[
                {{"op":"add_node","parent_id":"{root}","text":"Temporary"}},
                {{"op":"delete_node","node_id":"{root}"}}
            ]}}"#
        ))
        .unwrap();

        let result = map.edit(|draft| apply_actions(draft, &plan.actions));
        assert!(result.is_err());
        assert_eq!(map, before);
    }

    #[test]
    fn invalid_color_rolls_back() {
        let mut map = MindMap::new("Test", "Root");
        let root = root_id(&map);
        let before = map.clone();
        let plan = parse_plan(&format!(
            r#"{{"reply":"ok","actions":[
                {{"op":"update_node","node_id":"{root}","color":"not-a-color"}}
            ]}}"#
        ))
        .unwrap();
        assert!(
            map.edit(|draft| apply_actions(draft, &plan.actions))
                .is_err()
        );
        assert_eq!(map, before);
    }

    #[test]
    fn set_node_link_updates_previews_and_validates_the_target() {
        let mut map = MindMap::new("Links", "Root");
        let root = root_id(&map);
        let plan = parse_plan(&format!(
            r#"{{"reply":"linked","actions":[
                {{"op":"set_node_link","node_id":"{root}","link":"https://example.com/docs"}},
                {{"op":"add_node","parent_id":"{root}","text":"Child","temp_id":"c1"}},
                {{"op":"set_node_link","node_id":"c1","link":"notes.txt"}}
            ]}}"#
        ))
        .unwrap();
        let preview = build_preview(&map, &plan).unwrap();
        assert!(preview.changes.iter().any(|change| matches!(
            change,
            PreviewChange::Updated { field, before, after, .. }
                if field == "link" && before.is_empty() && after == "https://example.com/docs"
        )));
        apply_actions(&mut map, &plan.actions).unwrap();
        assert_eq!(
            map.find(&root).unwrap().link.as_deref(),
            Some("https://example.com/docs")
        );
        assert_eq!(
            map.find(&root).unwrap().children[0].link.as_deref(),
            Some("notes.txt")
        );

        let clear = parse_plan(&format!(
            r#"{{"reply":"cleared","actions":[{{"op":"set_node_link","node_id":"{root}","link":""}}]}}"#
        ))
        .unwrap();
        apply_actions(&mut map, &clear.actions).unwrap();
        assert_eq!(map.find(&root).unwrap().link, None);

        let invalid = parse_plan(&format!(
            r#"{{"reply":"bad","actions":[{{"op":"set_node_link","node_id":"{root}","link":"javascript:alert(1)"}}]}}"#
        ))
        .unwrap();
        assert!(build_preview(&map, &invalid).is_err());
        assert!(
            map.edit(|draft| apply_actions(draft, &invalid.actions))
                .is_err()
        );
        assert_eq!(map.find(&root).unwrap().link, None);
    }

    #[test]
    fn cross_link_actions_preview_and_apply() {
        let mut map = MindMap::new("Links", "Root");
        let root = root_id(&map);
        let a = map.add_child(&root, "Alpha").unwrap();
        let b = map.add_child(&root, "Beta").unwrap();

        let add = parse_plan(&format!(
            r#"{{"reply":"linked","actions":[
                {{"op":"add_cross_link","from_id":"{a}","to_id":"{b}","label":"related"}}
            ]}}"#
        ))
        .unwrap();
        let preview = build_preview(&map, &add).unwrap();
        assert!(preview.changes.iter().any(|change| matches!(
            change,
            PreviewChange::LinkAdded { from, to, label }
                if from == "Alpha" && to == "Beta" && label == "related"
        )));
        apply_actions(&mut map, &add.actions).unwrap();
        assert_eq!(
            map.find_cross_link(&a, &b).unwrap().label.as_deref(),
            Some("related")
        );

        let relabel = parse_plan(&format!(
            r#"{{"reply":"renamed","actions":[
                {{"op":"set_cross_link_label","from_id":"{b}","to_id":"{a}","label":"stronger"}}
            ]}}"#
        ))
        .unwrap();
        let preview = build_preview(&map, &relabel).unwrap();
        assert!(preview.changes.iter().any(|change| matches!(
            change,
            PreviewChange::LinkUpdated { from, to, before, after }
                if from == "Alpha" && to == "Beta" && before == "related" && after == "stronger"
        )));
        apply_actions(&mut map, &relabel.actions).unwrap();
        assert_eq!(
            map.find_cross_link(&b, &a).unwrap().label.as_deref(),
            Some("stronger")
        );

        let remove = parse_plan(&format!(
            r#"{{"reply":"removed","actions":[
                {{"op":"remove_cross_link","from_id":"{a}","to_id":"{b}"}}
            ]}}"#
        ))
        .unwrap();
        let preview = build_preview(&map, &remove).unwrap();
        assert!(preview.changes.iter().any(|change| matches!(
            change,
            PreviewChange::LinkRemoved { from, to } if from == "Alpha" && to == "Beta"
        )));
        apply_actions(&mut map, &remove.actions).unwrap();
        assert!(map.links.is_empty());

        let self_link = parse_plan(&format!(
            r#"{{"reply":"bad","actions":[
                {{"op":"add_cross_link","from_id":"{a}","to_id":"{a}"}}
            ]}}"#
        ))
        .unwrap();
        assert!(build_preview(&map, &self_link).is_err());
    }

    #[test]
    fn limits_are_enforced() {
        let mut map = MindMap::new("Test", "Root");
        let root = root_id(&map);
        let text = "x".repeat(MAX_TEXT_CHARS + 1);
        let plan = parse_plan(&format!(
            r#"{{"reply":"ok","actions":[{{"op":"add_node","parent_id":"{root}","text":"{text}"}}]}}"#
        ))
        .unwrap();
        assert!(
            map.edit(|draft| apply_actions(draft, &plan.actions))
                .is_err()
        );
        assert_eq!(map.node_count(), 1);
    }
}
