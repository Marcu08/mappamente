//! Document model for `.mappa` files.
//!
//! A mind map is a single tree of [`Node`]s. Nodes have stable, short ids so
//! that external tools (the MCP server, the AI panel) can address them without
//! sending whole subtrees back and forth.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Version written to new files and accepted when loading.
pub const FILE_VERSION: u32 = 1;

/// Maximum length of a text field (node labels, notes, titles).
///
/// Shared by every component that writes into a document: the AI action
/// protocol, the MCP server and the import paths.
pub const MAX_TEXT_CHARS: usize = 10_000;

/// Maximum length of a Markdown outline accepted for import.
pub const MAX_MARKDOWN_CHARS: usize = 100_000;

/// Native file extension, without the dot.
pub const FILE_EXTENSION: &str = "mappa";

/// Identifier of a node. Generated ids look like `n_7k3m9q2x`.
pub type NodeId = String;

/// Algorithm used to place nodes when no manual position is set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LayoutKind {
    /// Bilateral mind map: branches alternate on the left and right of the root.
    Tree,
    /// Classic radial layout: branches spread around the root.
    #[default]
    Radial,
    /// All branches grow to the right of the root.
    Logical,
    /// All branches grow downwards from the root (top-down tree).
    Down,
}

/// A single node (topic) of the map.
#[derive(Debug, Serialize, Deserialize)]
pub struct Node {
    pub id: NodeId,
    pub text: String,
    /// Optional longer note. Not shown in the main canvas.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// Optional link: an http/https URL or a local file path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Optional accent color in `#RRGGBB` or `#RRGGBBAA` form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Whether the children are hidden in the editor.
    #[serde(default, skip_serializing_if = "is_false")]
    pub collapsed: bool,
    /// Manual top-left position override. `None` means "let the layout decide".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pos: Option<[f32; 2]>,
    #[serde(default)]
    pub children: Vec<Node>,
}

impl PartialEq for Node {
    fn eq(&self, other: &Self) -> bool {
        let mut stack = vec![(self, other)];
        while let Some((left, right)) = stack.pop() {
            if left.id != right.id
                || left.text != right.text
                || left.note != right.note
                || left.link != right.link
                || left.color != right.color
                || left.collapsed != right.collapsed
                || left.pos != right.pos
                || left.children.len() != right.children.len()
            {
                return false;
            }
            stack.extend(left.children.iter().zip(right.children.iter()));
        }
        true
    }
}

/// Maximum depth cloned through the fast recursive path. Deeper documents use
/// the iterative path so a valid but pathological map cannot exhaust the call
/// stack.
const CLONE_RECURSION_DEPTH: usize = 32;

impl Clone for Node {
    fn clone(&self) -> Self {
        // Most maps are shallow. A bounded recursive copy avoids the task
        // stack and repeated `split_off` allocations of the safe fallback,
        // while the fallback still handles arbitrarily deep documents.
        self.clone_recursive(0)
            .unwrap_or_else(|| self.clone_iterative())
    }
}

impl Node {
    fn clone_recursive(&self, depth: usize) -> Option<Self> {
        if depth > CLONE_RECURSION_DEPTH {
            return None;
        }
        let mut children = Vec::with_capacity(self.children.len());
        for child in &self.children {
            children.push(child.clone_recursive(depth + 1)?);
        }
        Some(Self {
            id: self.id.clone(),
            text: self.text.clone(),
            note: self.note.clone(),
            link: self.link.clone(),
            color: self.color.clone(),
            collapsed: self.collapsed,
            pos: self.pos,
            children,
        })
    }

    fn clone_iterative(&self) -> Self {
        // Post-order with an explicit stack, so cloning a deep chain does not
        // consume the call stack. `done` holds completed subtrees in order.
        enum Task<'a> {
            Enter(&'a Node),
            Exit(&'a Node),
        }
        let mut stack = vec![Task::Enter(self)];
        let mut done: Vec<Node> = Vec::new();
        while let Some(task) = stack.pop() {
            match task {
                Task::Enter(node) => {
                    stack.push(Task::Exit(node));
                    for child in node.children.iter().rev() {
                        stack.push(Task::Enter(child));
                    }
                }
                Task::Exit(node) => {
                    let children = done.split_off(done.len() - node.children.len());
                    done.push(Node {
                        id: node.id.clone(),
                        text: node.text.clone(),
                        note: node.note.clone(),
                        link: node.link.clone(),
                        color: node.color.clone(),
                        collapsed: node.collapsed,
                        pos: node.pos,
                        children,
                    });
                }
            }
        }
        done.pop().expect("the root was visited")
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        // The derived destructor would recurse once per level. Move children
        // into an explicit stack so deeply nested maps unwind safely.
        let mut stack = std::mem::take(&mut self.children);
        while let Some(mut node) = stack.pop() {
            stack.extend(std::mem::take(&mut node.children));
        }
    }
}

impl LayoutKind {
    /// Parses a layout name from a document field, a tool argument or an AI
    /// action. Names are ASCII case-insensitive; aliases are kept for
    /// compatibility with existing documents and clients.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "tree" | "bilateral" => Some(Self::Tree),
            "radial" => Some(Self::Radial),
            "logical" => Some(Self::Logical),
            "down" | "vertical" | "top-down" | "topdown" | "downtree" | "down_tree" => {
                Some(Self::Down)
            }
            _ => None,
        }
    }

    /// Canonical name written to `.mappa` files and returned by tools.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tree => "tree",
            Self::Radial => "radial",
            Self::Logical => "logical",
            Self::Down => "down",
        }
    }
}

impl Node {
    /// Creates a detached node with a fresh id.
    ///
    /// Ids are regenerated when the node is inserted into a map, so two
    /// detached nodes can never conflict.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            id: fresh_id('n'),
            text: text.into(),
            note: String::new(),
            link: None,
            color: None,
            collapsed: false,
            pos: None,
            children: Vec::new(),
        }
    }

    /// Number of nodes in this subtree, including `self`.
    #[must_use]
    pub fn node_count(&self) -> usize {
        let mut count = 0;
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            count += 1;
            stack.extend(node.children.iter());
        }
        count
    }

    /// Renders this subtree as an indented outline with node ids.
    ///
    /// Each line has the form `- [id] text`, followed by `note="..."`,
    /// `color=#RRGGBB` and/or `collapsed` when those fields are set. The note
    /// is escaped for single-line display. The result has no trailing newline.
    #[must_use]
    pub fn outline_with_ids(&self) -> String {
        let mut out = String::new();
        // Explicit pre-order stack: deep chains must not consume call stack.
        let mut stack = vec![(self, 0usize)];
        while let Some((node, depth)) = stack.pop() {
            for _ in 0..depth {
                out.push_str("  ");
            }
            out.push_str("- [");
            out.push_str(&node.id);
            out.push(']');

            let mut text = String::with_capacity(node.text.len());
            for ch in node.text.chars() {
                text.push(match ch {
                    '\n' | '\r' | '\t' => ' ',
                    _ => ch,
                });
            }
            if !text.is_empty() {
                out.push(' ');
                out.push_str(&text);
            }
            if !node.note.is_empty() {
                out.push_str(" note=\"");
                for ch in node.note.chars() {
                    match ch {
                        '\\' => out.push_str("\\\\"),
                        '"' => out.push_str("\\\""),
                        '\n' => out.push_str("\\n"),
                        '\r' => out.push_str("\\r"),
                        '\t' => out.push_str("\\t"),
                        _ => out.push(ch),
                    }
                }
                out.push('"');
            }
            if let Some(color) = &node.color {
                out.push_str(" color=");
                out.push_str(color);
            }
            if node.collapsed {
                out.push_str(" collapsed");
            }
            out.push('\n');

            // Reverse so children are visited in their original order.
            stack.extend(node.children.iter().rev().map(|child| (child, depth + 1)));
        }
        while out.ends_with('\n') {
            out.pop();
        }
        out
    }
}

/// Maximum number of cross-links stored in one map.
pub const MAX_LINKS: usize = 1_000;

/// Maximum length of a cross-link label, in characters.
pub const MAX_LINK_LABEL_CHARS: usize = 500;

/// A cross-link between two branches of the map.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Link {
    /// One endpoint.
    pub from: NodeId,
    /// The other endpoint.
    pub to: NodeId,
    /// Optional short label drawn on the connector.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

fn link_matches(link: &Link, a: &str, b: &str) -> bool {
    (link.from == a && link.to == b) || (link.from == b && link.to == a)
}

fn normalize_cross_link_label(label: Option<&str>) -> Result<Option<String>> {
    let trimmed = label.map(str::trim).filter(|value| !value.is_empty());
    if let Some(value) = trimmed
        && value.chars().count() > MAX_LINK_LABEL_CHARS
    {
        return Err(Error::InvalidCrossLink(format!(
            "label is too long ({} characters; maximum {MAX_LINK_LABEL_CHARS})",
            value.chars().count()
        )));
    }
    Ok(trimmed.map(str::to_owned))
}

/// A reference attached to the map: a URL or a local file (PDF, image, …).
///
/// Only the title and the location are stored; the file itself is never copied
/// into the `.mappa` document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    /// Human-readable label shown in the sources panel.
    pub title: String,
    /// `http(s)://…` URL or a local file path.
    pub location: String,
}

impl Source {
    /// Whether the source points to a web URL instead of a local file.
    #[must_use]
    pub fn is_url(&self) -> bool {
        self.location.starts_with("http://") || self.location.starts_with("https://")
    }
}

/// Maximum number of sources stored in one map.
pub const MAX_SOURCES: usize = 200;

/// Maximum source title length, in characters.
pub const MAX_SOURCE_TITLE_CHARS: usize = 500;

/// Maximum source location length, in characters.
pub const MAX_SOURCE_LOCATION_CHARS: usize = 4_096;

/// A complete mind map document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MindMap {
    /// Format version. Always [`FILE_VERSION`] for documents written by this
    /// build.
    pub version: u32,
    /// Stable document id.
    pub id: String,
    pub title: String,
    /// Built-in theme name (`dark`, `light`, `paper`, `ocean`).
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default)]
    pub layout: LayoutKind,
    /// Unix timestamp in milliseconds.
    pub created_at: u64,
    /// Unix timestamp in milliseconds.
    pub modified_at: u64,
    pub root: Node,
    /// Cross-links between branches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    /// Sources attached to the map (URLs or local files).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<Source>,
}

impl MindMap {
    /// Creates a map with a single root node.
    #[must_use]
    pub fn new(title: impl Into<String>, root_text: impl Into<String>) -> Self {
        let now = now_ms();
        Self {
            version: FILE_VERSION,
            id: fresh_id('m'),
            title: title.into(),
            theme: default_theme(),
            layout: LayoutKind::default(),
            created_at: now,
            modified_at: now,
            root: Node::new(root_text),
            links: Vec::new(),
            sources: Vec::new(),
        }
    }

    /// Applies an edit transactionally.
    ///
    /// The closure works on a clone of the document. The clone is validated
    /// and its modification timestamp is updated only after `change` returns
    /// successfully, and only then replaces `self`. If `change` returns an
    /// error or validation fails, the original document is left untouched.
    pub fn edit<T>(&mut self, change: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let mut draft = self.clone();
        let value = change(&mut draft)?;
        draft.validate()?;
        draft.touch();
        *self = draft;
        Ok(value)
    }

    /// Immutable lookup by id.
    #[must_use]
    pub fn find(&self, id: &str) -> Option<&Node> {
        find_in(&self.root, id)
    }

    /// Mutable lookup by id.
    pub fn find_mut(&mut self, id: &str) -> Option<&mut Node> {
        find_mut_in(&mut self.root, id)
    }

    /// Returns the parent of `id`, or `None` for the root and missing ids.
    #[must_use]
    pub fn parent_of(&self, id: &str) -> Option<&Node> {
        find_parent_in(&self.root, id)
    }

    /// Returns the depth of a node (root is `0`).
    #[must_use]
    pub fn depth_of(&self, id: &str) -> Option<usize> {
        depth_in(&self.root, id, 0)
    }

    /// Total number of nodes.
    #[must_use]
    pub fn node_count(&self) -> usize {
        self.root.node_count()
    }

    /// Appends a new child and returns its id.
    pub fn add_child(&mut self, parent: &str, text: impl Into<String>) -> Result<NodeId> {
        self.add_child_at(parent, usize::MAX, text)
    }

    /// Inserts a new child at `index` (clamped to the number of children).
    pub fn add_child_at(
        &mut self,
        parent: &str,
        index: usize,
        text: impl Into<String>,
    ) -> Result<NodeId> {
        let id = self.fresh_node_id();
        let parent = self
            .find_mut(parent)
            .ok_or_else(|| Error::NodeNotFound(parent.to_owned()))?;
        let idx = index.min(parent.children.len());
        parent.children.insert(
            idx,
            Node {
                id: id.clone(),
                text: text.into(),
                note: String::new(),
                link: None,
                color: None,
                collapsed: false,
                pos: None,
                children: Vec::new(),
            },
        );
        Ok(id)
    }

    /// Inserts an existing subtree below `parent`.
    ///
    /// All ids in the subtree are regenerated to keep the map free of
    /// duplicates. Returns the id of the inserted subtree root.
    pub fn insert_subtree(
        &mut self,
        parent: &str,
        index: usize,
        mut subtree: Node,
    ) -> Result<NodeId> {
        let mut used = HashSet::new();
        collect_ids(&self.root, &mut used);
        assign_fresh_ids(&mut subtree, &mut used);
        let inserted_id = subtree.id.clone();

        let parent = self
            .find_mut(parent)
            .ok_or_else(|| Error::NodeNotFound(parent.to_owned()))?;
        let idx = index.min(parent.children.len());
        parent.children.insert(idx, subtree);
        Ok(inserted_id)
    }

    /// Detaches and returns a subtree. The root cannot be removed.
    pub fn remove(&mut self, id: &str) -> Result<Node> {
        if id == self.root.id {
            return Err(Error::RootRemoval);
        }
        // Links are stored separately from the tree. Collect every id in the
        // removed subtree before detaching it so links cannot be left dangling
        // (which would make the document invalid and impossible to save).
        let mut removed_ids = HashSet::new();
        if let Some(node) = self.find(id) {
            collect_ids(node, &mut removed_ids);
        }
        let removed =
            remove_in(&mut self.root, id).ok_or_else(|| Error::NodeNotFound(id.to_owned()))?;
        self.links
            .retain(|link| !removed_ids.contains(&link.from) && !removed_ids.contains(&link.to));
        Ok(removed)
    }

    /// Moves a node below `new_parent` at `index` (clamped).
    ///
    /// `index` is interpreted after the node has been detached. Moving a node
    /// inside its own subtree is rejected.
    pub fn move_node(&mut self, id: &str, new_parent: &str, index: usize) -> Result<()> {
        if id == self.root.id {
            return Err(Error::RootMove);
        }
        let moving = self
            .find(id)
            .ok_or_else(|| Error::NodeNotFound(id.to_owned()))?;
        if self.find(new_parent).is_none() {
            return Err(Error::NodeNotFound(new_parent.to_owned()));
        }
        // Moving a branch below one of its own descendants would detach it
        // from the tree.
        if contains_id(moving, new_parent) {
            return Err(Error::Cycle(id.to_owned()));
        }

        let node =
            remove_in(&mut self.root, id).ok_or_else(|| Error::NodeNotFound(id.to_owned()))?;
        // `new_parent` cannot be inside `node`: checked above.
        let parent = self
            .find_mut(new_parent)
            .ok_or_else(|| Error::NodeNotFound(new_parent.to_owned()))?;
        let idx = index.min(parent.children.len());
        parent.children.insert(idx, node);
        Ok(())
    }

    /// Replaces the label of a node.
    pub fn set_text(&mut self, id: &str, text: impl Into<String>) -> Result<()> {
        self.find_mut(id)
            .ok_or_else(|| Error::NodeNotFound(id.to_owned()))?
            .text = text.into();
        Ok(())
    }

    /// Replaces the note of a node.
    pub fn set_note(&mut self, id: &str, note: impl Into<String>) -> Result<()> {
        self.find_mut(id)
            .ok_or_else(|| Error::NodeNotFound(id.to_owned()))?
            .note = note.into();
        Ok(())
    }

    /// Sets or clears the external link of a node (URL or local path).
    ///
    /// Empty or whitespace-only values clear the link. Only `http`/`https`
    /// URLs and plain local paths are accepted; other URL schemes are rejected
    /// so a document cannot smuggle executable handlers.
    pub fn set_link(&mut self, id: &str, link: Option<&str>) -> Result<()> {
        let normalized = link
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if let Some(value) = &normalized {
            validate_node_link(value)?;
        }
        self.find_mut(id)
            .ok_or_else(|| Error::NodeNotFound(id.to_owned()))?
            .link = normalized;
        Ok(())
    }

    /// Returns the cross-link connecting `a` and `b` in either direction.
    #[must_use]
    pub fn find_cross_link(&self, a: &str, b: &str) -> Option<&Link> {
        self.links.iter().find(|link| link_matches(link, a, b))
    }

    /// Adds a cross-link between two existing, distinct nodes.
    pub fn add_cross_link(&mut self, from: &str, to: &str, label: Option<&str>) -> Result<()> {
        if from == to {
            return Err(Error::InvalidCrossLink(
                "a node cannot link to itself".to_owned(),
            ));
        }
        if self.find(from).is_none() || self.find(to).is_none() {
            return Err(Error::InvalidLink(from.to_owned(), to.to_owned()));
        }
        if self.links.len() >= MAX_LINKS {
            return Err(Error::InvalidCrossLink(format!(
                "too many links (maximum {MAX_LINKS})"
            )));
        }
        if self.find_cross_link(from, to).is_some() {
            return Err(Error::InvalidCrossLink(format!(
                "a link between {from} and {to} already exists"
            )));
        }
        let label = normalize_cross_link_label(label)?;
        self.links.push(Link {
            from: from.to_owned(),
            to: to.to_owned(),
            label,
        });
        Ok(())
    }

    /// Removes the cross-link between `a` and `b` in either direction.
    pub fn remove_cross_link(&mut self, a: &str, b: &str) -> Result<Link> {
        let index = self
            .links
            .iter()
            .position(|link| link_matches(link, a, b))
            .ok_or_else(|| Error::Parse("cross-link not found".to_owned()))?;
        Ok(self.links.remove(index))
    }

    /// Sets or clears the label of an existing cross-link.
    pub fn set_cross_link_label(&mut self, a: &str, b: &str, label: Option<&str>) -> Result<()> {
        let label = normalize_cross_link_label(label)?;
        let link = self
            .links
            .iter_mut()
            .find(|link| link_matches(link, a, b))
            .ok_or_else(|| Error::Parse("cross-link not found".to_owned()))?;
        link.label = label;
        Ok(())
    }

    /// Sets or clears the accent color.
    pub fn set_color(&mut self, id: &str, color: Option<&str>) -> Result<()> {
        if let Some(color) = color
            && !is_valid_color(color)
        {
            return Err(Error::InvalidColor(color.to_owned()));
        }
        self.find_mut(id)
            .ok_or_else(|| Error::NodeNotFound(id.to_owned()))?
            .color = color.map(str::to_owned);
        Ok(())
    }

    /// Collapses or expands a branch.
    pub fn set_collapsed(&mut self, id: &str, collapsed: bool) -> Result<()> {
        self.find_mut(id)
            .ok_or_else(|| Error::NodeNotFound(id.to_owned()))?
            .collapsed = collapsed;
        Ok(())
    }

    /// Sets or clears the manual position override.
    pub fn set_pos(&mut self, id: &str, pos: Option<[f32; 2]>) -> Result<()> {
        if let Some([x, y]) = pos
            && (!x.is_finite() || !y.is_finite())
        {
            return Err(Error::InvalidPosition);
        }
        self.find_mut(id)
            .ok_or_else(|| Error::NodeNotFound(id.to_owned()))?
            .pos = pos;
        Ok(())
    }

    /// Changes the layout algorithm.
    ///
    /// Manual position overrides are cleared so the new algorithm places the
    /// whole tree; otherwise a branch dragged in the previous layout would stay
    /// frozen at its old absolute coordinates.
    pub fn set_layout(&mut self, layout: LayoutKind) {
        self.layout = layout;
        self.clear_manual_positions();
    }

    /// Clears every manual position, returning the tree to the automatic layout
    /// without changing the algorithm.
    pub fn clear_manual_positions(&mut self) {
        // Explicit stack: a valid document can be much deeper than the call
        // stack, and `set_layout` reaches this method for every layout change.
        let mut stack = vec![&mut self.root];
        while let Some(node) = stack.pop() {
            node.pos = None;
            stack.extend(node.children.iter_mut());
        }
    }

    /// Updates the modification timestamp.
    ///
    /// The timestamp is strictly increasing: two edits in the same millisecond
    /// still produce different values, which makes optimistic concurrency
    /// (MCP `expected_modified_at`) reliable.
    pub fn touch(&mut self) {
        let now = now_ms();
        self.modified_at = if now <= self.modified_at {
            self.modified_at.saturating_add(1)
        } else {
            now
        };
    }

    /// Renders the tree as an indented outline where every line carries the
    /// node id:
    ///
    /// ```text
    /// - [n_ab12cd34] Root note="a note" color=#ff8800 collapsed
    ///   - [n_ef56gh78] Child
    /// ```
    ///
    /// `note` is quoted and escaped; `color` and `collapsed` appear only when
    /// set. The optional metadata is compact and intended for tools/LLMs.
    #[must_use]
    pub fn outline_with_ids(&self) -> String {
        self.root.outline_with_ids()
    }

    /// Renders the tree as an indented Markdown outline (no title).
    #[must_use]
    pub fn outline(&self) -> String {
        let mut out = String::new();
        let mut stack = vec![(&self.root, 0usize)];
        while let Some((node, depth)) = stack.pop() {
            for _ in 0..depth {
                out.push_str("  ");
            }
            out.push_str("- ");
            for ch in node.text.chars() {
                out.push(if ch == '\n' || ch == '\r' { ' ' } else { ch });
            }
            out.push('\n');
            stack.extend(node.children.iter().rev().map(|child| (child, depth + 1)));
        }
        while out.ends_with('\n') {
            out.pop();
        }
        out
    }

    /// Checks structural invariants of the document.
    pub fn validate(&self) -> Result<()> {
        if self.version != FILE_VERSION {
            return Err(Error::UnsupportedVersion(self.version));
        }
        if !is_valid_id(&self.id) {
            return Err(Error::InvalidId(self.id.clone()));
        }

        let mut seen = HashSet::new();
        validate_node(&self.root, &mut seen)?;
        if self.links.len() > MAX_LINKS {
            return Err(Error::InvalidCrossLink(format!(
                "too many links ({}; maximum {MAX_LINKS})",
                self.links.len()
            )));
        }
        let mut pairs = HashSet::new();
        for link in &self.links {
            if !seen.contains(link.from.as_str()) || !seen.contains(link.to.as_str()) {
                return Err(Error::InvalidLink(link.from.clone(), link.to.clone()));
            }
            if link.from == link.to {
                return Err(Error::InvalidCrossLink(format!(
                    "node {:?} cannot link to itself",
                    link.from
                )));
            }
            if let Some(label) = &link.label
                && label.chars().count() > MAX_LINK_LABEL_CHARS
            {
                return Err(Error::InvalidCrossLink(format!(
                    "label is too long ({} characters; maximum {MAX_LINK_LABEL_CHARS})",
                    label.chars().count()
                )));
            }
            let pair = if link.from < link.to {
                (link.from.as_str(), link.to.as_str())
            } else {
                (link.to.as_str(), link.from.as_str())
            };
            if !pairs.insert(pair) {
                return Err(Error::InvalidCrossLink(format!(
                    "duplicate link between {:?} and {:?}",
                    link.from, link.to
                )));
            }
        }
        validate_sources(&self.sources)?;
        Ok(())
    }

    /// Appends a source to the map.
    pub fn add_source(&mut self, source: Source) -> Result<()> {
        if self
            .sources
            .iter()
            .any(|existing| existing.location.eq_ignore_ascii_case(&source.location))
        {
            return Err(Error::Parse(
                "a source with the same location already exists".to_owned(),
            ));
        }
        self.sources.push(source);
        Ok(())
    }

    /// Removes the source at `index`.
    pub fn remove_source(&mut self, index: usize) -> Result<Source> {
        if index >= self.sources.len() {
            return Err(Error::Parse("source not found".to_owned()));
        }
        Ok(self.sources.remove(index))
    }

    fn fresh_node_id(&self) -> NodeId {
        loop {
            let id = fresh_id('n');
            if !self.contains(&id) {
                return id;
            }
        }
    }

    fn contains(&self, id: &str) -> bool {
        self.find(id).is_some()
    }
}

/// Returns `true` for ids made of 1-64 ASCII letters, digits, `_` or `-`.
#[must_use]
pub fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Returns `true` for `#RRGGBB` and `#RRGGBBAA` strings.
#[must_use]
pub fn is_valid_color(color: &str) -> bool {
    let bytes = color.as_bytes();
    (bytes.len() == 7 || bytes.len() == 9)
        && bytes[0] == b'#'
        && bytes[1..].iter().all(u8::is_ascii_hexdigit)
}

fn default_theme() -> String {
    "dark".to_owned()
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Milliseconds since the Unix epoch, saturating at `u64::MAX`.
#[must_use]
pub fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// 32 symbols: digits plus lowercase letters without the ambiguous `i l o u`.
const ID_ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// Generates a short, URL-safe id: one prefix letter, `_`, and 8 base32 chars.
fn fresh_id(prefix: char) -> NodeId {
    // 40 bits of entropy, enough for hundreds of thousands of nodes.
    let value = fastrand::u64(..(1u64 << 40));
    let mut id = String::with_capacity(10);
    id.push(prefix);
    id.push('_');
    for shift in (0..8).rev() {
        let symbol = ID_ALPHABET[((value >> (shift * 5)) & 0x1f) as usize];
        id.push(char::from(symbol));
    }
    id
}

fn find_in<'a>(node: &'a Node, id: &str) -> Option<&'a Node> {
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        if current.id == id {
            return Some(current);
        }
        stack.extend(current.children.iter());
    }
    None
}

fn find_mut_in<'a>(node: &'a mut Node, id: &str) -> Option<&'a mut Node> {
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        if current.id == id {
            return Some(current);
        }
        stack.extend(current.children.iter_mut());
    }
    None
}

fn find_parent_in<'a>(node: &'a Node, id: &str) -> Option<&'a Node> {
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        if current.children.iter().any(|child| child.id == id) {
            return Some(current);
        }
        stack.extend(current.children.iter());
    }
    None
}

fn depth_in(node: &Node, id: &str, depth: usize) -> Option<usize> {
    let mut stack = vec![(node, depth)];
    while let Some((current, current_depth)) = stack.pop() {
        if current.id == id {
            return Some(current_depth);
        }
        stack.extend(
            current
                .children
                .iter()
                .map(|child| (child, current_depth + 1)),
        );
    }
    None
}

fn contains_id(node: &Node, id: &str) -> bool {
    find_in(node, id).is_some()
}

fn remove_in(node: &mut Node, id: &str) -> Option<Node> {
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        if let Some(index) = current.children.iter().position(|child| child.id == id) {
            return Some(current.children.remove(index));
        }
        stack.extend(current.children.iter_mut());
    }
    None
}

fn collect_ids(node: &Node, used: &mut HashSet<NodeId>) {
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        used.insert(current.id.clone());
        stack.extend(current.children.iter());
    }
}

fn assign_fresh_ids(node: &mut Node, used: &mut HashSet<NodeId>) {
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        loop {
            let id = fresh_id('n');
            if used.insert(id.clone()) {
                current.id = id;
                break;
            }
        }
        stack.extend(current.children.iter_mut());
    }
}

fn validate_sources(sources: &[Source]) -> Result<()> {
    if sources.len() > MAX_SOURCES {
        return Err(Error::Parse(format!(
            "too many sources ({} ; maximum {MAX_SOURCES})",
            sources.len()
        )));
    }
    let mut seen = HashSet::new();
    for source in sources {
        let title = source.title.trim();
        let location = source.location.trim();
        if title.is_empty() {
            return Err(Error::Parse("a source has an empty title".to_owned()));
        }
        if location.is_empty() {
            return Err(Error::Parse("a source has an empty location".to_owned()));
        }
        if !seen.insert(location.to_ascii_lowercase()) {
            return Err(Error::Parse(format!(
                "duplicate source location {location:?}"
            )));
        }
        if title.chars().count() > MAX_SOURCE_TITLE_CHARS {
            return Err(Error::Parse(format!(
                "a source title is too long ({} characters; maximum {MAX_SOURCE_TITLE_CHARS})",
                title.chars().count()
            )));
        }
        if location.chars().count() > MAX_SOURCE_LOCATION_CHARS {
            return Err(Error::Parse(format!(
                "a source location is too long ({} characters; maximum {MAX_SOURCE_LOCATION_CHARS})",
                location.chars().count()
            )));
        }
        if let Some((scheme, _)) = location.split_once("://")
            && !scheme.eq_ignore_ascii_case("http")
            && !scheme.eq_ignore_ascii_case("https")
        {
            return Err(Error::Parse(format!(
                "unsupported source URL scheme {scheme:?}; use http or https"
            )));
        }
    }
    Ok(())
}

/// Maximum length of a node link.
pub const MAX_NODE_LINK_CHARS: usize = 4096;

fn validate_node_link(link: &str) -> Result<()> {
    let link = link.trim();
    if link.is_empty() {
        return Err(Error::Parse("a node link is empty".to_owned()));
    }
    if link.chars().count() > MAX_NODE_LINK_CHARS {
        return Err(Error::Parse(format!(
            "a node link is too long ({} characters; maximum {MAX_NODE_LINK_CHARS})",
            link.chars().count()
        )));
    }
    if link.chars().any(char::is_control) {
        return Err(Error::Parse(
            "a node link contains control characters".to_owned(),
        ));
    }
    if let Some(scheme) = unsupported_link_scheme(link) {
        return Err(Error::Parse(format!(
            "unsupported node link scheme {scheme:?}; use http, https or a local path"
        )));
    }
    Ok(())
}

/// Returns the scheme when `link` looks like a URL with a scheme other than
/// http/https. Windows drive paths (`C:\...`) are treated as local paths.
fn unsupported_link_scheme(link: &str) -> Option<&str> {
    let (prefix, rest) = link.split_once(':')?;
    let scheme_chars = !prefix.is_empty()
        && prefix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !scheme_chars {
        return None;
    }
    let drive_path = prefix.chars().count() == 1
        && prefix.chars().all(|c| c.is_ascii_alphabetic())
        && (rest.starts_with('\\') || rest.starts_with('/'));
    if drive_path {
        return None;
    }
    // `http://host` and `https://host` are the only allowed URL schemes.
    if rest.starts_with("//") {
        if prefix.eq_ignore_ascii_case("http") || prefix.eq_ignore_ascii_case("https") {
            return None;
        }
        return Some(prefix);
    }
    // Non-`//` schemes such as `javascript:` or `mailto:` are rejected; a bare
    // `name: something` with spaces is still a filesystem path.
    if rest.starts_with(' ') || rest.starts_with('\t') {
        return None;
    }
    Some(prefix)
}

fn validate_node<'a>(node: &'a Node, seen: &mut HashSet<&'a str>) -> Result<()> {
    // Pre-order walk with an explicit stack: validation order is unchanged.
    let mut stack = vec![node];
    while let Some(node) = stack.pop() {
        if !is_valid_id(&node.id) {
            return Err(Error::InvalidId(node.id.clone()));
        }
        if !seen.insert(node.id.as_str()) {
            return Err(Error::DuplicateId(node.id.clone()));
        }
        if let Some(link) = &node.link {
            validate_node_link(link)?;
        }
        if let Some(color) = &node.color
            && !is_valid_color(color)
        {
            return Err(Error::InvalidColor(color.clone()));
        }
        if let Some([x, y]) = node.pos
            && (!x.is_finite() || !y.is_finite())
        {
            return Err(Error::InvalidPosition);
        }
        stack.extend(node.children.iter().rev());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_names_round_trip_and_keep_legacy_aliases() {
        for kind in [
            LayoutKind::Tree,
            LayoutKind::Radial,
            LayoutKind::Logical,
            LayoutKind::Down,
        ] {
            assert_eq!(LayoutKind::parse(kind.as_str()), Some(kind));
            assert_eq!(LayoutKind::parse(&kind.as_str().to_uppercase()), Some(kind));
        }
        assert_eq!(LayoutKind::parse("bilateral"), Some(LayoutKind::Tree));
        for alias in ["vertical", "top-down", "topdown", "downtree", "down_tree"] {
            assert_eq!(LayoutKind::parse(alias), Some(LayoutKind::Down));
        }
        assert_eq!(LayoutKind::parse("circular"), None);
    }

    #[test]
    fn shared_limits_keep_their_original_values() {
        assert_eq!(MAX_TEXT_CHARS, 10_000);
        assert_eq!(MAX_MARKDOWN_CHARS, 100_000);
    }

    fn map_with_children() -> (MindMap, NodeId, NodeId) {
        let mut map = MindMap::new("Test", "Root");
        let a = map.add_child(&map.root.id.clone(), "A").unwrap();
        let b = map.add_child(&map.root.id.clone(), "B").unwrap();
        (map, a, b)
    }

    #[test]
    fn new_map_has_a_valid_root() {
        let map = MindMap::new("Title", "Root");
        assert_eq!(map.version, FILE_VERSION);
        assert_eq!(map.title, "Title");
        assert_eq!(map.root.text, "Root");
        assert_eq!(map.node_count(), 1);
        assert!(map.validate().is_ok());
        assert!(map.root.id.starts_with("n_"));
        assert_eq!(map.root.id.len(), 10);
    }

    #[test]
    fn ids_are_unique() {
        let mut map = MindMap::new("Test", "Root");
        let root = map.root.id.clone();
        let mut ids = HashSet::new();
        ids.insert(root.clone());
        for i in 0..200 {
            let id = map.add_child(&root, format!("Child {i}")).unwrap();
            assert!(ids.insert(id), "duplicate id generated");
        }
        assert_eq!(map.node_count(), 201);
        assert!(map.validate().is_ok());
    }

    #[test]
    fn changing_layout_clears_manual_positions() {
        let mut map = MindMap::new("Test", "Root");
        let root = map.root.id.clone();
        let child = map.add_child(&root, "Child").unwrap();
        map.set_pos(&child, Some([900.0, 400.0])).unwrap();
        map.set_layout(LayoutKind::Logical);
        assert_eq!(map.find(&child).unwrap().pos, None);

        map.set_pos(&child, Some([900.0, 400.0])).unwrap();
        map.clear_manual_positions();
        assert_eq!(map.find(&child).unwrap().pos, None);
    }

    #[test]
    fn sources_are_validated_and_deduplicated() {
        let mut map = MindMap::new("Test", "Root");
        map.add_source(Source {
            title: "Paper".to_owned(),
            location: "https://example.com/paper.pdf".to_owned(),
        })
        .unwrap();
        assert!(map.validate().is_ok());
        assert!(map.sources[0].is_url());
        assert!(
            map.add_source(Source {
                title: "Duplicate".to_owned(),
                location: "HTTPS://EXAMPLE.COM/PAPER.PDF".to_owned(),
            })
            .is_err()
        );
        map.sources.push(Source {
            title: "Duplicate".to_owned(),
            location: "HTTPS://EXAMPLE.COM/PAPER.PDF".to_owned(),
        });
        assert!(matches!(map.validate(), Err(Error::Parse(_))));
        map.sources.pop();

        map.add_source(Source {
            title: "Image".to_owned(),
            location: r"C:\docs\image.png".to_owned(),
        })
        .unwrap();
        assert!(!map.sources[1].is_url());
        let removed = map.remove_source(1).unwrap();
        assert_eq!(removed.title, "Image");
        assert!(map.remove_source(9).is_err());

        map.sources.push(Source {
            title: "Bad scheme".to_owned(),
            location: "ftp://example.com/file".to_owned(),
        });
        assert!(matches!(map.validate(), Err(Error::Parse(_))));
    }

    #[test]
    fn add_find_parent_and_depth() {
        let (mut map, a, _b) = map_with_children();
        assert_eq!(map.find(&a).unwrap().text, "A");
        assert_eq!(map.parent_of(&a).unwrap().id, map.root.id);
        assert_eq!(map.depth_of(&a), Some(1));
        assert_eq!(map.depth_of(&map.root.id), Some(0));
        assert!(map.parent_of(&map.root.id).is_none());

        let a2 = map.add_child(&a, "A1").unwrap();
        assert_eq!(map.depth_of(&a2), Some(2));
        assert_eq!(map.node_count(), 4);
    }

    #[test]
    fn add_child_at_clamps_index() {
        let (mut map, _a, b) = map_with_children();
        let root = map.root.id.clone();
        let inserted = map.add_child_at(&root, 1, "Between").unwrap();
        let texts: Vec<_> = map
            .find(&root)
            .unwrap()
            .children
            .iter()
            .map(|n| n.text.as_str())
            .collect();
        assert_eq!(texts, vec!["A", "Between", "B"]);

        let last = map.add_child_at(&root, 999, "Last").unwrap();
        assert!(map.find(&last).is_some());
        assert_eq!(map.find(&root).unwrap().children.len(), 4);
        assert_eq!(map.find(&b).unwrap().text, "B");
        assert_eq!(map.find(&inserted).unwrap().text, "Between");
    }

    #[test]
    fn remove_subtree() {
        let (mut map, a, _b) = map_with_children();
        let a1 = map.add_child(&a, "A1").unwrap();
        assert!(map.find(&a1).is_some());
        let removed = map.remove(&a).unwrap();
        assert_eq!(removed.id, a);
        assert_eq!(removed.children.len(), 1);
        assert!(map.find(&a).is_none());
        assert!(map.find(&a1).is_none());
        assert_eq!(map.node_count(), 2);
    }

    #[test]
    fn removing_a_linked_subtree_purges_its_links() {
        let (mut map, a, b) = map_with_children();
        let a1 = map.add_child(&a, "A1").unwrap();
        map.links.push(Link {
            from: a1.clone(),
            to: b.clone(),
            label: None,
        });
        map.links.push(Link {
            from: b.clone(),
            to: a.clone(),
            label: None,
        });
        assert!(map.validate().is_ok());

        // Both links touch the removed subtree (a1 is inside a; a is the root
        // of the removed branch). Removing it must keep the document valid.
        map.remove(&a).unwrap();
        assert!(map.links.is_empty());
        assert!(map.validate().is_ok());
        assert!(crate::io::json::to_string(&map).is_ok());
    }

    #[test]
    fn root_cannot_be_removed_or_moved() {
        let (mut map, a, _b) = map_with_children();
        let root = map.root.id.clone();
        assert!(matches!(map.remove(&root), Err(Error::RootRemoval)));
        assert!(matches!(map.move_node(&root, &a, 0), Err(Error::RootMove)));
    }

    #[test]
    fn move_node_reparents_and_rejects_cycles() {
        let (mut map, a, b) = map_with_children();
        let a1 = map.add_child(&a, "A1").unwrap();

        assert!(matches!(map.move_node(&a, &a1, 0), Err(Error::Cycle(_))));
        assert!(matches!(map.move_node(&a, &a, 0), Err(Error::Cycle(_))));

        map.move_node(&a1, &b, 0).unwrap();
        assert_eq!(map.find(&a).unwrap().children.len(), 0);
        assert_eq!(map.find(&b).unwrap().children.len(), 1);
        assert_eq!(map.depth_of(&a1), Some(2));
        assert!(map.find(&a).is_some());
    }

    #[test]
    fn move_node_clamps_index() {
        let mut map = MindMap::new("Test", "Root");
        let root = map.root.id.clone();
        let a = map.add_child(&root, "A").unwrap();
        let b = map.add_child(&root, "B").unwrap();
        map.move_node(&b, &root, 0).unwrap();
        let texts: Vec<_> = map
            .find(&root)
            .unwrap()
            .children
            .iter()
            .map(|n| n.text.as_str())
            .collect();
        assert_eq!(texts, vec!["B", "A"]);
        assert_eq!(map.find(&b).unwrap().text, "B");
        assert_eq!(map.find(&a).unwrap().text, "A");
    }

    #[test]
    fn insert_subtree_regenerates_ids() {
        let (mut map, a, _b) = map_with_children();
        let mut subtree = Node::new("Copy");
        let original_id = subtree.id.clone();
        let child = Node::new("Copy child");
        let child_id = child.id.clone();
        subtree.children.push(child);

        let inserted = map.insert_subtree(&a, 0, subtree).unwrap();
        assert_ne!(inserted, original_id);
        let node = map.find(&inserted).unwrap();
        assert_eq!(node.children.len(), 1);
        assert_ne!(node.children[0].id, child_id);
        assert!(map.validate().is_ok());
    }

    #[test]
    fn colors_and_positions_are_validated() {
        let (mut map, a, _b) = map_with_children();
        map.set_color(&a, Some("#ff8800")).unwrap();
        map.set_color(&a, Some("#ff8800cc")).unwrap();
        assert!(matches!(
            map.set_color(&a, Some("red")),
            Err(Error::InvalidColor(_))
        ));
        map.set_color(&a, None).unwrap();

        map.set_pos(&a, Some([10.0, -20.5])).unwrap();
        assert!(matches!(
            map.set_pos(&a, Some([f32::NAN, 0.0])),
            Err(Error::InvalidPosition)
        ));
        map.set_pos(&a, None).unwrap();
    }

    #[test]
    fn outline_is_indented_markdown() {
        let (mut map, a, _b) = map_with_children();
        map.add_child(&a, "A1\nmultiline").unwrap();
        let expected = "- Root\n  - A\n    - A1 multiline\n  - B";
        assert_eq!(map.outline(), expected);
    }

    #[test]
    fn validation_detects_duplicate_ids() {
        let mut map = MindMap::new("Test", "Root");
        let mut duplicate = Node::new("Clash");
        duplicate.id = map.root.id.clone();
        map.root.children.push(duplicate);
        assert!(matches!(map.validate(), Err(Error::DuplicateId(_))));
    }

    #[test]
    fn validation_rejects_unsupported_versions() {
        let mut map = MindMap::new("Test", "Root");
        map.version = 99;
        assert!(matches!(map.validate(), Err(Error::UnsupportedVersion(99))));
    }

    #[test]
    fn link_validation() {
        let mut map = MindMap::new("Test", "Root");
        map.links.push(Link {
            from: "n_missing".to_owned(),
            to: map.root.id.clone(),
            label: None,
        });
        assert!(matches!(map.validate(), Err(Error::InvalidLink(_, _))));
        map.links.clear();
        assert!(map.validate().is_ok());
    }

    #[test]
    fn cross_links_validate_endpoints_uniqueness_and_labels() {
        let (mut map, a, b) = map_with_children();
        let root = map.root.id.clone();
        map.add_cross_link(&a, &b, Some("  related  ")).unwrap();
        assert_eq!(
            map.find_cross_link(&b, &a).unwrap().label.as_deref(),
            Some("related")
        );
        assert!(matches!(
            map.add_cross_link(&b, &a, None),
            Err(Error::InvalidCrossLink(_))
        ));
        assert!(matches!(
            map.add_cross_link(&a, &a, None),
            Err(Error::InvalidCrossLink(_))
        ));
        assert!(matches!(
            map.add_cross_link(&a, "n_missing", None),
            Err(Error::InvalidLink(_, _))
        ));
        let long_label = "x".repeat(MAX_LINK_LABEL_CHARS + 1);
        assert!(matches!(
            map.add_cross_link(&root, &b, Some(&long_label)),
            Err(Error::InvalidCrossLink(_))
        ));
        map.set_cross_link_label(&b, &a, Some("updated")).unwrap();
        assert_eq!(
            map.find_cross_link(&a, &b).unwrap().label.as_deref(),
            Some("updated")
        );
        map.set_cross_link_label(&b, &a, Some("   ")).unwrap();
        assert_eq!(map.find_cross_link(&a, &b).unwrap().label, None);
        map.validate().unwrap();

        let removed = map.remove_cross_link(&b, &a).unwrap();
        assert_eq!(removed.from, a);
        assert!(map.remove_cross_link(&b, &a).is_err());

        map.links.push(Link {
            from: a.clone(),
            to: b.clone(),
            label: None,
        });
        map.links.push(Link {
            from: b.clone(),
            to: a.clone(),
            label: None,
        });
        assert!(matches!(map.validate(), Err(Error::InvalidCrossLink(_))));
        map.links.clear();
        map.links.push(Link {
            from: a.clone(),
            to: a.clone(),
            label: None,
        });
        assert!(matches!(map.validate(), Err(Error::InvalidCrossLink(_))));
    }

    #[test]
    fn edit_is_transactional_on_success() {
        let mut map = MindMap::new("Test", "Root");
        let root = map.root.id.clone();
        let before = map.modified_at;

        let child = map.edit(|draft| draft.add_child(&root, "Child")).unwrap();

        assert!(map.find(&child).is_some());
        assert_eq!(map.node_count(), 2);
        assert!(map.modified_at > before);
        assert!(map.validate().is_ok());
    }

    #[test]
    fn edit_rolls_back_on_closure_error() {
        let mut map = MindMap::new("Test", "Root");
        let root = map.root.id.clone();
        let before = map.clone();

        let result: Result<()> = map.edit(|draft| {
            draft.add_child(&root, "Temporary")?;
            Err(Error::RootRemoval)
        });

        assert!(result.is_err());
        assert_eq!(map, before);
    }

    #[test]
    fn edit_rolls_back_on_validation_error() {
        let mut map = MindMap::new("Test", "Root");
        let before = map.clone();

        let result: Result<()> = map.edit(|draft| {
            draft.root.id.clear();
            Ok(())
        });

        assert!(matches!(result, Err(Error::InvalidId(_))));
        assert_eq!(map, before);
    }

    #[test]
    fn outline_with_ids_includes_compact_metadata() {
        let mut map = MindMap::new("Test", "Root");
        let root = map.root.id.clone();
        let child = map.add_child(&root, "Child").unwrap();
        map.set_note(&child, "line one\nsay \"hi\"").unwrap();
        map.set_color(&child, Some("#ff8800")).unwrap();
        map.set_collapsed(&child, true).unwrap();

        let expected = format!(
            "- [{root}] Root\n  - [{child}] Child note=\"line one\\nsay \\\"hi\\\"\" color=#ff8800 collapsed"
        );
        assert_eq!(map.outline_with_ids(), expected);
        assert_eq!(map.root.outline_with_ids(), map.outline_with_ids());
    }

    fn set_all_positions(map: &mut MindMap) {
        let mut stack = vec![&mut map.root];
        while let Some(node) = stack.pop() {
            node.pos = Some([1.0, 2.0]);
            stack.extend(node.children.iter_mut());
        }
    }

    fn all_positions_cleared(map: &MindMap) -> bool {
        let mut stack = vec![&map.root];
        while let Some(node) = stack.pop() {
            if node.pos.is_some() {
                return false;
            }
            stack.extend(node.children.iter());
        }
        true
    }

    #[test]
    fn clear_manual_positions_handles_small_and_balanced_maps() {
        let mut small = MindMap::new("Small", "Root");
        let child = small.add_child(&small.root.id.clone(), "Child").unwrap();
        small.set_pos(&child, Some([3.0, 4.0])).unwrap();
        small.clear_manual_positions();
        assert!(all_positions_cleared(&small));

        let mut balanced = crate::bench_data::generate(crate::bench_data::DatasetSpec::new(
            200,
            crate::bench_data::Shape::Balanced,
        ));
        set_all_positions(&mut balanced);
        balanced.clear_manual_positions();
        assert!(all_positions_cleared(&balanced));
    }

    #[test]
    fn set_layout_clears_positions_repeatedly_on_a_deep_chain() {
        let mut map = crate::bench_data::generate(crate::bench_data::DatasetSpec::new(
            10_000,
            crate::bench_data::Shape::Deep,
        ));
        for kind in [LayoutKind::Logical, LayoutKind::Radial, LayoutKind::Down] {
            set_all_positions(&mut map);
            map.set_layout(kind);
            assert_eq!(map.layout, kind);
            assert!(all_positions_cleared(&map));
        }
    }

    #[test]
    fn clearing_positions_preserves_layout_geometry() {
        use crate::layout::{Layout, LayoutOptions, Metrics};

        let mut map = crate::bench_data::generate(crate::bench_data::DatasetSpec::new(
            5_000,
            crate::bench_data::Shape::Deep,
        ));
        let clean = crate::bench_data::generate(crate::bench_data::DatasetSpec::new(
            5_000,
            crate::bench_data::Shape::Deep,
        ));
        set_all_positions(&mut map);
        map.clear_manual_positions();
        assert!(all_positions_cleared(&map));

        for kind in [
            LayoutKind::Tree,
            LayoutKind::Radial,
            LayoutKind::Logical,
            LayoutKind::Down,
        ] {
            let computed =
                Layout::compute_with(&map, kind, Metrics::default(), LayoutOptions::default());
            let baseline =
                Layout::compute_with(&clean, kind, Metrics::default(), LayoutOptions::default());
            assert_eq!(computed, baseline, "layout changed for {kind:?}");
        }
    }

    #[test]
    fn touch_is_strictly_increasing() {
        let mut map = MindMap::new("Test", "Root");
        map.touch();
        let first = map.modified_at;
        map.touch();
        assert!(map.modified_at > first);
    }

    #[test]
    fn color_helper() {
        assert!(is_valid_color("#000000"));
        assert!(is_valid_color("#aBcDeF12"));
        assert!(!is_valid_color("000000"));
        assert!(!is_valid_color("#fff"));
        assert!(!is_valid_color("#gggggg"));
    }

    #[test]
    fn node_links_are_normalized_validated_and_compared() {
        let mut map = MindMap::new("Links", "Root");
        let root = map.root.id.clone();
        let original = map.clone();

        map.set_link(&root, Some("  https://example.com/path  "))
            .unwrap();
        assert_eq!(
            map.find(&root).unwrap().link.as_deref(),
            Some("https://example.com/path")
        );
        assert_ne!(map.find(&root).unwrap(), original.find(&root).unwrap());

        map.set_link(&root, Some("docs/reference.pdf")).unwrap();
        map.set_link(&root, Some(r"C:\Users\me\notes.txt")).unwrap();
        assert_eq!(
            map.find(&root).unwrap().link.as_deref(),
            Some(r"C:\Users\me\notes.txt")
        );

        for bad in [
            "javascript:alert(1)",
            "mailto:user@example.com",
            "file:///etc/passwd",
            "ftp://example.com/archive",
            "https://example.com/\nnext",
        ] {
            assert!(map.set_link(&root, Some(bad)).is_err(), "{bad}");
        }
        // Failed updates leave the previous link untouched.
        assert_eq!(
            map.find(&root).unwrap().link.as_deref(),
            Some(r"C:\Users\me\notes.txt")
        );

        map.set_link(&root, Some("   ")).unwrap();
        assert_eq!(map.find(&root).unwrap().link, None);

        let too_long = format!("https://example.com/{}", "a".repeat(MAX_NODE_LINK_CHARS));
        assert!(map.set_link(&root, Some(&too_long)).is_err());
    }

    #[test]
    fn implicit_drive_links_are_validated_on_load() {
        let mut map = MindMap::new("Links", "Root");
        map.root.link = Some("javascript:alert(1)".to_owned());
        assert!(map.validate().is_err());
        map.root.link = Some("https://example.com".to_owned());
        assert!(map.validate().is_ok());
        map.root.link = None;
        assert!(map.validate().is_ok());
    }
}
