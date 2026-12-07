//! Deterministic layout engine.
//!
//! The engine turns the document tree into absolutely positioned, wrapped
//! boxes. It has no knowledge of the GUI: the same output is used by the
//! canvas, by SVG export and by headless rendering.
//!
//! Three algorithms are provided:
//!
//! - [`LayoutKind::Tree`] — bilateral mind map (branches alternate left/right);
//! - [`LayoutKind::Radial`] — branches spread around a full circle;
//! - [`LayoutKind::Logical`] — all branches grow to the right;
//! - [`LayoutKind::Down`] — top-down tree (all branches grow downwards).
//!
//! Manual positions are stored as absolute top-left coordinates and translate
//! the whole subtree below the node, so dragging a branch keeps its shape.

use std::collections::HashMap;
use std::f32::consts::{FRAC_PI_2, TAU};

use unicode_width::UnicodeWidthChar;

use crate::geom::{Point, Rect, Size};
use crate::model::{LayoutKind, MindMap, Node, NodeId};

/// Font and box metrics used to wrap labels and size nodes.
///
/// The GUI can tweak these values to match its own font; headless tools use the
/// defaults, which keeps their output deterministic.
#[derive(Clone, Copy, Debug)]
pub struct Metrics {
    pub font_size: f32,
    pub line_height: f32,
    /// Width of one narrow (ASCII) character.
    pub char_width: f32,
    /// Maximum width of the text area inside a node.
    pub max_text_width: f32,
    pub pad_x: f32,
    pub pad_y: f32,
    pub min_width: f32,
    pub min_height: f32,
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            font_size: 15.0,
            line_height: 20.0,
            char_width: 8.0,
            max_text_width: 240.0,
            pad_x: 14.0,
            pad_y: 9.0,
            min_width: 56.0,
            min_height: 34.0,
        }
    }
}

/// Distances between nodes for the automatic layouts.
#[derive(Clone, Copy, Debug)]
pub struct LayoutOptions {
    /// Horizontal gap between depth columns.
    pub horizontal_gap: f32,
    /// Vertical gap between sibling subtrees.
    pub vertical_gap: f32,
    /// Extra radial gap around the root and between rings.
    pub radial_gap: f32,
}

impl Default for LayoutOptions {
    fn default() -> Self {
        Self {
            horizontal_gap: 60.0,
            vertical_gap: 16.0,
            radial_gap: 70.0,
        }
    }
}

/// Which side of the canvas a node lives on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Center,
    Left,
    Right,
}

/// A positioned node.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutNode {
    pub id: NodeId,
    pub parent: Option<NodeId>,
    pub depth: u32,
    pub rect: Rect,
    /// Text already wrapped to the node width.
    pub lines: Vec<String>,
    pub side: Side,
    pub collapsed: bool,
}

/// Result of a layout pass.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub nodes: Vec<LayoutNode>,
    pub bounds: Rect,
    index: HashMap<NodeId, usize>,
}

impl Layout {
    /// Lays out `map` using its own [`LayoutKind`].
    #[must_use]
    pub fn compute(map: &MindMap, metrics: Metrics, options: LayoutOptions) -> Self {
        Self::compute_with(map, map.layout, metrics, options)
    }

    /// Lays out `map` with an explicit algorithm.
    #[must_use]
    pub fn compute_with(
        map: &MindMap,
        kind: LayoutKind,
        metrics: Metrics,
        options: LayoutOptions,
    ) -> Self {
        let mut root = MirrorNode::build(&map.root, &metrics);
        compute_heights(&mut root, options.vertical_gap);
        compute_widths(&mut root, options.vertical_gap * 2.0);

        let mut nodes = match kind {
            LayoutKind::Tree => tree_nodes(&root, &options),
            LayoutKind::Radial => radial_nodes(&root, &options),
            LayoutKind::Logical => logical_nodes(&root, &options),
            LayoutKind::Down => down_nodes(&root, &options),
        };
        apply_manual_positions(map, &mut nodes);

        let mut index = HashMap::with_capacity(nodes.len());
        for (position, node) in nodes.iter().enumerate() {
            index.insert(node.id.clone(), position);
        }

        Self {
            bounds: bounds_of(&nodes),
            nodes,
            index,
        }
    }

    /// Looks up a positioned node by id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&LayoutNode> {
        self.index.get(id).map(|position| &self.nodes[*position])
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
}

struct MirrorNode {
    id: NodeId,
    lines: Vec<String>,
    size: Size,
    children: Vec<MirrorNode>,
    collapsed: bool,
    /// Height of the whole subtree box, filled by [`compute_heights`].
    height: f32,
    /// Width of the whole subtree box, filled by [`compute_widths`].
    width: f32,
    /// Index in post-order, used by the iterative size passes instead of a
    /// per-layout hash map keyed by node id.
    post_index: usize,
}

impl MirrorNode {
    fn build(node: &Node, metrics: &Metrics) -> Self {
        // Post-order with an explicit stack: the mirror tree is assembled from
        // completed children, preserving their original order.
        enum Task<'a> {
            Enter(&'a Node),
            Exit(&'a Node, usize),
        }
        let mut stack = vec![Task::Enter(node)];
        let mut done: Vec<Self> = Vec::new();
        let mut next_post_index = 0usize;
        while let Some(task) = stack.pop() {
            match task {
                Task::Enter(current) => {
                    let children = if current.collapsed {
                        0
                    } else {
                        current.children.len()
                    };
                    stack.push(Task::Exit(current, children));
                    if !current.collapsed {
                        for child in current.children.iter().rev() {
                            stack.push(Task::Enter(child));
                        }
                    }
                }
                Task::Exit(current, child_count) => {
                    let children = done.split_off(done.len() - child_count);
                    let lines = wrap_text(&current.text, metrics);
                    let size = node_size(&lines, metrics);
                    let post_index = next_post_index;
                    next_post_index += 1;
                    done.push(Self {
                        id: current.id.clone(),
                        lines,
                        size,
                        children,
                        collapsed: current.collapsed,
                        height: size.h,
                        width: size.w,
                        post_index,
                    });
                }
            }
        }
        done.pop().expect("the root is always visited")
    }
}

impl Drop for MirrorNode {
    fn drop(&mut self) {
        // The mirror tree is discarded after every layout pass; its derived
        // destructor would recurse once per level on deep maps.
        let mut stack = std::mem::take(&mut self.children);
        while let Some(mut node) = stack.pop() {
            stack.extend(std::mem::take(&mut node.children));
        }
    }
}

/// Wraps a label to [`Metrics::max_text_width`], preserving explicit newlines.
#[must_use]
pub fn wrap_text(text: &str, metrics: &Metrics) -> Vec<String> {
    let max = metrics.max_text_width.max(metrics.char_width * 4.0);
    let mut lines = Vec::new();

    for paragraph in text.split('\n') {
        let mut line = String::new();
        let mut line_width = 0.0_f32;
        let mut has_word = false;

        for word in paragraph.split_whitespace() {
            let word_width = text_width(word, metrics);
            let space_width = if has_word { metrics.char_width } else { 0.0 };

            if has_word && line_width + space_width + word_width > max {
                lines.push(std::mem::take(&mut line));
                line_width = 0.0;
                has_word = false;
            }

            if has_word {
                line.push(' ');
                line.push_str(word);
                line_width += metrics.char_width + word_width;
            } else if word_width > max {
                // A single word wider than the node: split it by character.
                let mut chunk = String::new();
                let mut chunk_width = 0.0_f32;
                for ch in word.chars() {
                    let width = char_width(ch, metrics);
                    if !chunk.is_empty() && chunk_width + width > max {
                        lines.push(std::mem::take(&mut chunk));
                        chunk_width = 0.0;
                    }
                    chunk.push(ch);
                    chunk_width += width;
                }
                line = chunk;
                line_width = chunk_width;
                has_word = !line.is_empty();
            } else {
                line.push_str(word);
                line_width = word_width;
                has_word = true;
            }
        }

        if has_word {
            lines.push(line);
        } else {
            lines.push(String::new());
        }
    }

    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn char_width(ch: char, metrics: &Metrics) -> f32 {
    match UnicodeWidthChar::width(ch).unwrap_or(0) {
        0 => 0.0,
        1 => metrics.char_width,
        _ => metrics.char_width * 2.0,
    }
}

fn text_width(text: &str, metrics: &Metrics) -> f32 {
    let mut width = 0.0_f32;
    for ch in text.chars() {
        width += char_width(ch, metrics);
    }
    width
}

fn node_size(lines: &[String], metrics: &Metrics) -> Size {
    let mut label_width = 0.0_f32;
    for line in lines {
        label_width = label_width.max(text_width(line, metrics));
    }
    let width = (label_width + 2.0 * metrics.pad_x).max(metrics.min_width);
    let height =
        (lines.len() as f32 * metrics.line_height + 2.0 * metrics.pad_y).max(metrics.min_height);
    Size::new(width, height)
}

/// Pre-order list of mirror nodes, used by the iterative bottom-up passes.
fn mirror_preorder(root: &MirrorNode) -> Vec<&MirrorNode> {
    let mut out = Vec::with_capacity(count_visible(root));
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        out.push(node);
        stack.extend(node.children.iter().rev());
    }
    out
}

fn compute_heights(node: &mut MirrorNode, gap: f32) {
    let order = mirror_preorder(node);
    let mut values = vec![0.0_f32; order.len()];
    for current in order.iter().rev() {
        let count = current.children.len();
        let mut total = 0.0_f32;
        for (index, child) in current.children.iter().enumerate() {
            total += values[child.post_index];
            if index + 1 < count {
                total += gap;
            }
        }
        values[current.post_index] = current.size.h.max(total);
    }
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        current.height = values[current.post_index];
        stack.extend(current.children.iter_mut());
    }
}

fn child_total(node: &MirrorNode, gap: f32) -> f32 {
    let count = node.children.len();
    if count == 0 {
        return 0.0;
    }
    node.children.iter().map(|child| child.height).sum::<f32>() + gap * (count - 1) as f32
}

fn compute_widths(node: &mut MirrorNode, gap: f32) {
    let order = mirror_preorder(node);
    let mut values = vec![0.0_f32; order.len()];
    for current in order.iter().rev() {
        let count = current.children.len();
        let mut total = 0.0_f32;
        for (index, child) in current.children.iter().enumerate() {
            total += values[child.post_index];
            if index + 1 < count {
                total += gap;
            }
        }
        values[current.post_index] = current.size.w.max(total);
    }
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        current.width = values[current.post_index];
        stack.extend(current.children.iter_mut());
    }
}

fn child_total_width(node: &MirrorNode, gap: f32) -> f32 {
    let count = node.children.len();
    if count == 0 {
        return 0.0;
    }
    node.children.iter().map(|child| child.width).sum::<f32>() + gap * (count - 1) as f32
}

fn count_visible(node: &MirrorNode) -> usize {
    let mut count = 0;
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        count += 1;
        stack.extend(current.children.iter());
    }
    count
}

fn layout_node(
    node: &MirrorNode,
    depth: usize,
    rect: Rect,
    parent: Option<&NodeId>,
    side: Side,
) -> LayoutNode {
    LayoutNode {
        id: node.id.clone(),
        parent: parent.cloned(),
        depth: depth as u32,
        rect,
        lines: node.lines.clone(),
        side,
        collapsed: node.collapsed,
    }
}

// ---------------------------------------------------------------------------
// Logical (all branches to the right)
// ---------------------------------------------------------------------------

fn logical_nodes(root: &MirrorNode, options: &LayoutOptions) -> Vec<LayoutNode> {
    let mut widths = Vec::new();
    collect_widths(root, 0, &mut widths);
    let mut offsets = vec![0.0_f32; widths.len()];
    for depth in 1..widths.len() {
        offsets[depth] = offsets[depth - 1] + widths[depth - 1] + options.horizontal_gap;
    }

    let mut out = Vec::with_capacity(count_visible(root));
    let root_y = (root.height - root.size.h) / 2.0;
    out.push(layout_node(
        root,
        0,
        Rect::new(offsets[0], root_y, root.size.w, root.size.h),
        None,
        Side::Center,
    ));

    if !root.children.is_empty() {
        let total = child_total(root, options.vertical_gap);
        let mut top = root_y + root.size.h / 2.0 - total / 2.0;
        let placement = Placement {
            offsets: &offsets,
            sibling_gap: options.vertical_gap,
            branch_offset: 0.0,
            column_base: 1,
            side: Side::Right,
        };
        let mut seeds = Vec::with_capacity(root.children.len());
        for child in &root.children {
            seeds.push((child, 0, top, Some(&root.id)));
            top += child.height + options.vertical_gap;
        }
        place_branch(seeds, &placement, &mut out);
    }
    out
}

fn collect_widths(node: &MirrorNode, depth: usize, widths: &mut Vec<f32>) {
    let mut stack = vec![(node, depth)];
    while let Some((current, level)) = stack.pop() {
        if widths.len() <= level {
            widths.resize(level + 1, 0.0);
        }
        widths[level] = widths[level].max(current.size.w);
        stack.extend(current.children.iter().map(|child| (child, level + 1)));
    }
}

struct Placement<'a> {
    offsets: &'a [f32],
    sibling_gap: f32,
    /// Distance from the origin to the first column of this branch.
    branch_offset: f32,
    /// Index in `offsets` used by the first column of this branch.
    column_base: usize,
    side: Side,
}

/// Places one or more branches with an explicit stack. `seeds` are in the
/// original sibling order; children are queued in reverse so the output order
/// matches the previous recursive pre-order traversal.
fn place_branch(
    seeds: Vec<(&MirrorNode, usize, f32, Option<&NodeId>)>,
    placement: &Placement<'_>,
    out: &mut Vec<LayoutNode>,
) {
    let mut stack: Vec<_> = seeds.into_iter().rev().collect();
    while let Some((node, level, top, parent)) = stack.pop() {
        let y = top + (node.height - node.size.h) / 2.0;
        let column = placement.column_base + level;
        let x = match placement.side {
            Side::Right => placement.branch_offset + placement.offsets[column],
            Side::Left => -placement.branch_offset - placement.offsets[column] - node.size.w,
            Side::Center => placement.offsets[column],
        };
        out.push(layout_node(
            node,
            level + 1,
            Rect::new(x, y, node.size.w, node.size.h),
            parent,
            placement.side,
        ));

        if !node.children.is_empty() {
            let total = child_total(node, placement.sibling_gap);
            let mut cursor = y + node.size.h / 2.0 - total / 2.0;
            let mut children = Vec::with_capacity(node.children.len());
            for child in &node.children {
                children.push((child, level + 1, cursor, Some(&node.id)));
                cursor += child.height + placement.sibling_gap;
            }
            stack.extend(children.into_iter().rev());
        }
    }
}

// ---------------------------------------------------------------------------
// Top-down tree
// ---------------------------------------------------------------------------

fn down_nodes(root: &MirrorNode, options: &LayoutOptions) -> Vec<LayoutNode> {
    let sibling_gap = options.vertical_gap * 2.0;
    let placement = DownPlacement {
        level_gap: options.horizontal_gap,
        sibling_gap,
    };
    let mut out = Vec::with_capacity(count_visible(root));
    out.push(layout_node(
        root,
        0,
        Rect::new(-root.size.w / 2.0, 0.0, root.size.w, root.size.h),
        None,
        Side::Center,
    ));

    if !root.children.is_empty() {
        let total = child_total_width(root, sibling_gap);
        let mut left = -total / 2.0;
        let top = root.size.h + placement.level_gap;
        let mut seeds = Vec::with_capacity(root.children.len());
        for child in &root.children {
            seeds.push((child, 1, left, top, Some(&root.id)));
            left += child.width + sibling_gap;
        }
        place_down(seeds, &placement, &mut out);
    }
    out
}

struct DownPlacement {
    level_gap: f32,
    sibling_gap: f32,
}

fn place_down(
    seeds: Vec<(&MirrorNode, usize, f32, f32, Option<&NodeId>)>,
    placement: &DownPlacement,
    out: &mut Vec<LayoutNode>,
) {
    let mut stack: Vec<_> = seeds.into_iter().rev().collect();
    while let Some((node, depth, left, top, parent)) = stack.pop() {
        let x = left + (node.width - node.size.w) / 2.0;
        out.push(layout_node(
            node,
            depth,
            Rect::new(x, top, node.size.w, node.size.h),
            parent,
            Side::Center,
        ));

        if node.children.is_empty() {
            continue;
        }
        let total = child_total_width(node, placement.sibling_gap);
        let mut cursor = left + (node.width - total) / 2.0;
        let child_top = top + node.size.h + placement.level_gap;
        let mut children = Vec::with_capacity(node.children.len());
        for child in &node.children {
            children.push((child, depth + 1, cursor, child_top, Some(&node.id)));
            cursor += child.width + placement.sibling_gap;
        }
        stack.extend(children.into_iter().rev());
    }
}

// ---------------------------------------------------------------------------
// Bilateral tree
// ---------------------------------------------------------------------------

fn tree_nodes(root: &MirrorNode, options: &LayoutOptions) -> Vec<LayoutNode> {
    let mut out = Vec::with_capacity(count_visible(root));
    let root_rect = Rect::new(
        -root.size.w / 2.0,
        -root.size.h / 2.0,
        root.size.w,
        root.size.h,
    );
    out.push(layout_node(root, 0, root_rect, None, Side::Center));

    let right: Vec<&MirrorNode> = root.children.iter().step_by(2).collect();
    let left: Vec<&MirrorNode> = root.children.iter().skip(1).step_by(2).collect();
    let root_half_w = root.size.w / 2.0;

    place_side(
        &right,
        root_half_w,
        options,
        Side::Right,
        &root.id,
        &mut out,
    );
    place_side(&left, root_half_w, options, Side::Left, &root.id, &mut out);
    out
}

fn place_side(
    nodes: &[&MirrorNode],
    root_half_w: f32,
    options: &LayoutOptions,
    side: Side,
    root_id: &NodeId,
    out: &mut Vec<LayoutNode>,
) {
    if nodes.is_empty() {
        return;
    }

    let mut widths = Vec::new();
    for node in nodes {
        collect_widths(node, 0, &mut widths);
    }
    let mut offsets = vec![0.0_f32; widths.len()];
    for level in 1..widths.len() {
        offsets[level] = offsets[level - 1] + widths[level - 1] + options.horizontal_gap;
    }

    let total = nodes.iter().map(|node| node.height).sum::<f32>()
        + options.vertical_gap * (nodes.len() - 1) as f32;
    let mut top = -total / 2.0;
    let placement = Placement {
        offsets: &offsets,
        sibling_gap: options.vertical_gap,
        branch_offset: root_half_w + options.horizontal_gap,
        column_base: 0,
        side,
    };
    let mut seeds = Vec::with_capacity(nodes.len());
    for node in nodes {
        seeds.push((*node, 0, top, Some(root_id)));
        top += node.height + options.vertical_gap;
    }
    place_branch(seeds, &placement, out);
}

// ---------------------------------------------------------------------------
// Radial
// ---------------------------------------------------------------------------

struct RadialEntry {
    id: NodeId,
    parent: Option<NodeId>,
    depth: u32,
    angle: f32,
    size: Size,
    lines: Vec<String>,
    collapsed: bool,
    half_diagonal: f32,
}

fn radial_entry(node: &MirrorNode, depth: u32, angle: f32, parent: Option<&NodeId>) -> RadialEntry {
    RadialEntry {
        id: node.id.clone(),
        parent: parent.cloned(),
        depth,
        angle,
        size: node.size,
        lines: node.lines.clone(),
        collapsed: node.collapsed,
        half_diagonal: (node.size.w * node.size.w + node.size.h * node.size.h).sqrt() / 2.0,
    }
}

fn radial_entries(root: &MirrorNode) -> Vec<RadialEntry> {
    let mut out = Vec::with_capacity(count_visible(root));
    let weights = leaf_weights(root);
    out.push(radial_entry(root, 0, 0.0, None));

    if !root.children.is_empty() {
        let total = weights[&root.id];
        let mut seeds = Vec::with_capacity(root.children.len());
        let mut cursor = -FRAC_PI_2;
        for child in &root.children {
            let span = TAU * weights[&child.id] as f32 / total as f32;
            let angle = cursor + span / 2.0;
            seeds.push((
                child,
                RadialPlacement {
                    depth: 1,
                    angle,
                    span,
                },
                &root.id,
            ));
            cursor += span;
        }
        push_radial(seeds, &weights, &mut out);
    }
    out
}

/// Visible leaf counts in the same pre-order as [`radial_entries`]. Radial
/// layout needs the weight of every subtree to distribute angles; recomputing
/// it recursively per node made deep maps quadratic. A vector avoids hashing
/// ids on every lookup.
fn leaf_weights(root: &MirrorNode) -> HashMap<String, usize> {
    enum Task<'a> {
        Enter(&'a MirrorNode, Option<usize>),
        Exit(usize),
    }
    let capacity = count_visible(root);
    let mut out = Vec::with_capacity(capacity);
    // Direct-child positions for each pre-order slot; a post-order sum over
    // these reproduces the recursive weight calculation exactly.
    let mut children: Vec<Vec<usize>> = Vec::with_capacity(capacity);
    let mut stack = vec![Task::Enter(root, None)];
    while let Some(task) = stack.pop() {
        match task {
            Task::Enter(node, parent) => {
                let position = out.len();
                out.push(0);
                children.push(Vec::new());
                if let Some(parent) = parent {
                    children[parent].push(position);
                }
                stack.push(Task::Exit(position));
                for child in node.children.iter().rev() {
                    stack.push(Task::Enter(child, Some(position)));
                }
            }
            Task::Exit(position) => {
                let indices = &children[position];
                let weight = if indices.is_empty() {
                    1
                } else {
                    indices.iter().map(|index| out[*index]).sum()
                };
                out[position] = weight;
            }
        }
    }
    mirror_preorder(root)
        .into_iter()
        .zip(out)
        .map(|(node, weight)| (node.id.clone(), weight))
        .collect()
}

struct RadialPlacement {
    depth: u32,
    angle: f32,
    span: f32,
}

fn push_radial(
    seeds: Vec<(&MirrorNode, RadialPlacement, &NodeId)>,
    weights: &HashMap<String, usize>,
    out: &mut Vec<RadialEntry>,
) {
    let mut stack: Vec<_> = seeds.into_iter().rev().collect();
    while let Some((node, placement, parent)) = stack.pop() {
        out.push(radial_entry(
            node,
            placement.depth,
            placement.angle,
            Some(parent),
        ));
        if node.children.is_empty() {
            continue;
        }

        let total = weights[&node.id];
        let mut cursor = placement.angle - placement.span / 2.0;
        let mut children = Vec::with_capacity(node.children.len());
        for child in &node.children {
            let child_span = placement.span * weights[&child.id] as f32 / total as f32;
            let child_angle = cursor + child_span / 2.0;
            children.push((
                child,
                RadialPlacement {
                    depth: placement.depth + 1,
                    angle: child_angle,
                    span: child_span,
                },
                &node.id,
            ));
            cursor += child_span;
        }
        stack.extend(children.into_iter().rev());
    }
}

fn radial_nodes(root: &MirrorNode, options: &LayoutOptions) -> Vec<LayoutNode> {
    let entries = radial_entries(root);
    let max_depth = entries
        .iter()
        .map(|entry| entry.depth as usize)
        .max()
        .unwrap_or(0);

    let mut max_half_diagonal = vec![0.0_f32; max_depth + 1];
    let mut levels: Vec<Vec<&RadialEntry>> = vec![Vec::new(); max_depth + 1];
    for entry in &entries {
        let depth = entry.depth as usize;
        max_half_diagonal[depth] = max_half_diagonal[depth].max(entry.half_diagonal);
        levels[depth].push(entry);
    }

    // Nodes of the same depth sit on a circle. Its radius is large enough that
    // their circumcircles never touch, so text boxes cannot overlap.
    let mut radii = vec![0.0_f32; max_depth + 1];
    for depth in 1..=max_depth {
        let mut radius = radii[depth - 1]
            + max_half_diagonal[depth - 1]
            + max_half_diagonal[depth]
            + options.radial_gap;

        let level = &mut levels[depth];
        level.sort_by(|a, b| a.angle.total_cmp(&b.angle));

        let count = level.len();
        if count > 1 {
            for index in 0..count {
                let current = level[index];
                let next = level[(index + 1) % count];
                let delta = if index + 1 == count {
                    next.angle + TAU - current.angle
                } else {
                    next.angle - current.angle
                };
                if delta > 1e-4 {
                    let required =
                        (current.half_diagonal + next.half_diagonal + options.radial_gap)
                            / (2.0 * (delta / 2.0).sin());
                    radius = radius.max(required);
                }
            }
        }
        radii[depth] = radius;
    }

    entries
        .iter()
        .map(|entry| {
            let depth = entry.depth as usize;
            let center = if depth == 0 {
                Point::ZERO
            } else {
                Point::new(
                    radii[depth] * entry.angle.cos(),
                    radii[depth] * entry.angle.sin(),
                )
            };
            let side = if depth == 0 {
                Side::Center
            } else if entry.angle.cos() >= 0.0 {
                Side::Right
            } else {
                Side::Left
            };
            LayoutNode {
                id: entry.id.clone(),
                parent: entry.parent.clone(),
                depth: entry.depth,
                rect: Rect::from_center(center, entry.size),
                lines: entry.lines.clone(),
                side,
                collapsed: entry.collapsed,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Manual overrides
// ---------------------------------------------------------------------------

fn apply_manual_positions(map: &MindMap, nodes: &mut [LayoutNode]) {
    let auto: HashMap<String, Point> = nodes
        .iter()
        .map(|node| (node.id.clone(), node.rect.origin()))
        .collect();
    let mut deltas = HashMap::with_capacity(nodes.len());
    collect_manual_deltas(&map.root, Point::ZERO, &auto, &mut deltas);

    for node in nodes.iter_mut() {
        if let Some(delta) = deltas.get(&node.id) {
            node.rect.x += delta.x;
            node.rect.y += delta.y;
        }
    }
}

fn collect_manual_deltas(
    node: &Node,
    inherited: Point,
    auto: &HashMap<String, Point>,
    deltas: &mut HashMap<String, Point>,
) {
    let mut stack = vec![(node, inherited)];
    while let Some((node, inherited)) = stack.pop() {
        let delta = match node.pos {
            Some([x, y]) => match auto.get(&node.id) {
                // Absolute override: ignore the inherited shift and land exactly
                // where the file says.
                Some(origin) => Point::new(x - origin.x, y - origin.y),
                None => inherited,
            },
            None => inherited,
        };
        deltas.insert(node.id.clone(), delta);

        if !node.collapsed {
            stack.extend(node.children.iter().map(|child| (child, delta)));
        }
    }
}

fn bounds_of(nodes: &[LayoutNode]) -> Rect {
    let mut bounds: Option<Rect> = None;
    for node in nodes {
        bounds = Some(match bounds {
            Some(current) => current.union(node.rect),
            None => node.rect,
        });
    }
    bounds.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MindMap;

    fn add_levels(map: &mut MindMap, parent: &str, depth: usize, breadth: usize, level: usize) {
        if level >= depth {
            return;
        }
        for index in 0..breadth {
            let text = format!(
                "Node {level}-{index} {}",
                "text ".repeat((level + index) % 3)
            );
            let id = map.add_child(parent, text).unwrap();
            add_levels(map, &id, depth, breadth, level + 1);
        }
    }

    fn sample(kind: LayoutKind) -> MindMap {
        let mut map = MindMap::new("Layout", "Root");
        map.set_layout(kind);
        let root = map.root.id.clone();
        add_levels(&mut map, &root, 4, 3, 0);
        map
    }

    fn compute(map: &MindMap) -> Layout {
        Layout::compute(map, Metrics::default(), LayoutOptions::default())
    }

    fn assert_no_overlaps(layout: &Layout) {
        for (index, first) in layout.nodes.iter().enumerate() {
            for second in &layout.nodes[index + 1..] {
                assert!(
                    !first.rect.overlaps(second.rect, 0.01),
                    "nodes {} {:?} and {} {:?} overlap",
                    first.id,
                    first.rect,
                    second.id,
                    second.rect
                );
            }
        }
    }

    #[test]
    fn layouts_do_not_overlap() {
        for kind in [
            LayoutKind::Tree,
            LayoutKind::Radial,
            LayoutKind::Logical,
            LayoutKind::Down,
        ] {
            let map = sample(kind);
            let layout = compute(&map);
            assert_eq!(layout.len(), map.node_count());
            assert_no_overlaps(&layout);
        }
    }

    #[test]
    fn layout_is_deterministic() {
        let map = sample(LayoutKind::Radial);
        let first = compute(&map);
        let second = compute(&map);
        assert_eq!(first, second);
    }

    #[test]
    fn bounds_contain_all_nodes() {
        for kind in [
            LayoutKind::Tree,
            LayoutKind::Radial,
            LayoutKind::Logical,
            LayoutKind::Down,
        ] {
            let map = sample(kind);
            let layout = compute(&map);
            for node in &layout.nodes {
                let bounds = layout.bounds;
                assert!(node.rect.x >= bounds.x - 0.01);
                assert!(node.rect.y >= bounds.y - 0.01);
                assert!(node.rect.right() <= bounds.right() + 0.01);
                assert!(node.rect.bottom() <= bounds.bottom() + 0.01);
            }
        }
    }

    #[test]
    fn radial_root_is_centered() {
        let map = sample(LayoutKind::Radial);
        let layout = compute(&map);
        let root = layout.get(&map.root.id).unwrap();
        assert!(root.rect.center().x.abs() < 0.01);
        assert!(root.rect.center().y.abs() < 0.01);
    }

    #[test]
    fn radial_ring_distances_grow_with_depth() {
        let map = sample(LayoutKind::Radial);
        let layout = compute(&map);
        let mut radius_by_depth: HashMap<u32, f32> = HashMap::new();
        for node in &layout.nodes {
            if node.depth == 0 {
                continue;
            }
            let center = node.rect.center();
            let radius = (center.x * center.x + center.y * center.y).sqrt();
            radius_by_depth
                .entry(node.depth)
                .and_modify(|value| assert!((*value - radius).abs() < 0.05))
                .or_insert(radius);
        }
        for depth in 2..=3 {
            let previous = radius_by_depth[&(depth - 1)];
            let current = radius_by_depth[&depth];
            assert!(current > previous + 1.0, "rings must grow with depth");
        }
    }

    #[test]
    fn radial_layout_of_a_deep_map_is_deterministic() {
        use crate::bench_data::{DatasetSpec, Shape, generate};
        let map = generate(DatasetSpec::new(1_000, Shape::Deep));
        let first = Layout::compute_with(
            &map,
            LayoutKind::Radial,
            Metrics::default(),
            LayoutOptions::default(),
        );
        let second = Layout::compute_with(
            &map,
            LayoutKind::Radial,
            Metrics::default(),
            LayoutOptions::default(),
        );
        assert_eq!(first.len(), 1_000);
        assert_eq!(first, second);
    }

    #[test]
    fn logical_children_are_to_the_right() {
        let map = sample(LayoutKind::Logical);
        let layout = compute(&map);
        for node in &layout.nodes {
            if let Some(parent_id) = &node.parent {
                let parent = layout.get(parent_id).unwrap();
                assert!(
                    node.rect.x >= parent.rect.right(),
                    "child {} must start after parent {}",
                    node.id,
                    parent.id
                );
            }
        }
    }

    #[test]
    fn down_children_are_below_their_parents() {
        let map = sample(LayoutKind::Down);
        let layout = compute(&map);
        let root = layout.get(&map.root.id).unwrap();
        for node in &layout.nodes {
            if let Some(parent_id) = &node.parent {
                let parent = layout.get(parent_id).unwrap();
                assert!(
                    node.rect.y >= parent.rect.bottom(),
                    "child {} must be below parent {}",
                    node.id,
                    parent.id
                );
            }
        }
        let first_level: Vec<_> = layout.nodes.iter().filter(|node| node.depth == 1).collect();
        assert!(first_level.len() > 1);
        let left = first_level
            .iter()
            .filter(|node| node.rect.center().x < root.rect.center().x)
            .count();
        let right = first_level
            .iter()
            .filter(|node| node.rect.center().x > root.rect.center().x)
            .count();
        assert!(left > 0 && right > 0, "children should spread horizontally");
    }

    #[test]
    fn tree_has_branches_on_both_sides() {
        let map = sample(LayoutKind::Tree);
        let layout = compute(&map);
        let root = layout.get(&map.root.id).unwrap();
        let left = layout
            .nodes
            .iter()
            .filter(|node| node.rect.center().x < root.rect.center().x)
            .count();
        let right = layout
            .nodes
            .iter()
            .filter(|node| node.rect.center().x > root.rect.center().x)
            .count();
        assert!(left > 1, "expected a left branch, got {left}");
        assert!(right > 1, "expected a right branch, got {right}");
    }

    #[test]
    fn layout_depths_match_the_document() {
        for kind in [
            LayoutKind::Tree,
            LayoutKind::Radial,
            LayoutKind::Logical,
            LayoutKind::Down,
        ] {
            let map = sample(kind);
            let layout = compute(&map);
            for node in &layout.nodes {
                assert_eq!(
                    node.depth as usize,
                    map.depth_of(&node.id).unwrap(),
                    "wrong depth for {} in {kind:?}",
                    node.id
                );
            }
        }
    }

    #[test]
    fn collapsed_children_are_hidden() {
        let mut map = sample(LayoutKind::Tree);
        let branch = map.root.children[0].id.clone();
        let hidden = map.find(&branch).unwrap().node_count() - 1;
        map.set_collapsed(&branch, true).unwrap();
        let layout = compute(&map);
        assert_eq!(layout.len(), map.node_count() - hidden);
        assert!(layout.get(&branch).is_some());
        for node in map.find(&branch).unwrap().children.clone() {
            assert!(layout.get(&node.id).is_none());
        }
    }

    #[test]
    fn manual_position_translates_the_whole_subtree() {
        let mut map = sample(LayoutKind::Logical);
        let branch = map.root.children[0].id.clone();
        let grandchild = map.find(&branch).unwrap().children[0].id.clone();
        let sibling = map.root.children[1].id.clone();

        let before = compute(&map);
        let branch_rect = before.get(&branch).unwrap().rect;
        let grandchild_rect = before.get(&grandchild).unwrap().rect;
        let sibling_rect = before.get(&sibling).unwrap().rect;

        let delta = [120.0, -80.0];
        map.set_pos(
            &branch,
            Some([branch_rect.x + delta[0], branch_rect.y + delta[1]]),
        )
        .unwrap();
        let after = compute(&map);

        let moved = after.get(&branch).unwrap().rect;
        assert!((moved.x - (branch_rect.x + delta[0])).abs() < 0.01);
        assert!((moved.y - (branch_rect.y + delta[1])).abs() < 0.01);

        let moved_child = after.get(&grandchild).unwrap().rect;
        assert!((moved_child.x - (grandchild_rect.x + delta[0])).abs() < 0.01);
        assert!((moved_child.y - (grandchild_rect.y + delta[1])).abs() < 0.01);

        let untouched = after.get(&sibling).unwrap().rect;
        assert_eq!(untouched, sibling_rect);
    }

    #[test]
    fn wrapping_limits_node_width_and_grows_height() {
        let mut map = MindMap::new("Wrap", "Root");
        let long = map
            .add_child(&map.root.id.clone(), "word ".repeat(80))
            .unwrap();
        let metrics = Metrics::default();
        let layout = Layout::compute(&map, metrics, LayoutOptions::default());
        let node = layout.get(&long).unwrap();
        let max_width = metrics.max_text_width + 2.0 * metrics.pad_x + 0.01;
        assert!(node.rect.w <= max_width, "width was {}", node.rect.w);
        assert!(node.lines.len() > 1);
        assert!(
            node.rect.h > metrics.line_height + 2.0 * metrics.pad_y,
            "height was {}",
            node.rect.h
        );
    }

    #[test]
    fn explicit_newlines_are_kept() {
        let metrics = Metrics::default();
        let lines = wrap_text("first\nsecond", &metrics);
        assert_eq!(lines, vec!["first".to_owned(), "second".to_owned()]);
    }

    #[test]
    fn empty_labels_get_minimum_size() {
        let mut map = MindMap::new("Empty", "");
        map.add_child(&map.root.id.clone(), "").unwrap();
        let metrics = Metrics::default();
        let layout = Layout::compute(&map, metrics, LayoutOptions::default());
        for node in &layout.nodes {
            assert!(node.rect.w >= metrics.min_width);
            assert!(node.rect.h >= metrics.min_height);
        }
    }

    #[test]
    fn wide_characters_count_double() {
        let metrics = Metrics::default();
        let latin = wrap_text("abcd", &metrics);
        let wide = wrap_text("地图文字", &metrics);
        assert_eq!(latin.len(), 1);
        assert_eq!(wide.len(), 1);

        let mut map = MindMap::new("Wide", "Root");
        let a = map.add_child(&map.root.id.clone(), "abcd").unwrap();
        let b = map.add_child(&map.root.id.clone(), "地图文字").unwrap();
        let layout = Layout::compute(&map, metrics, LayoutOptions::default());
        assert!(layout.get(&b).unwrap().rect.w > layout.get(&a).unwrap().rect.w);
    }
}
