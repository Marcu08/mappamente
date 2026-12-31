//! FreeMind `.mm` import/export.
//!
//! Nodes use FreeMind's `TEXT`, `COLOR`, `FOLDED` and `LINK` attributes; notes
//! are stored as `<richcontent TYPE="NOTE">` HTML and flattened to plain text on
//! import. Both directions are iterative so very deep maps cannot overflow the
//! stack.

use crate::error::{Error, Result};
use crate::io::xml::{escape_attribute, escape_text};
use crate::model::{MindMap, Node, is_valid_color};

/// Parses a FreeMind `.mm` document into a map.
pub fn from_freemind(text: &str) -> Result<MindMap> {
    let document = roxmltree::Document::parse(text)
        .map_err(|error| Error::Parse(format!("invalid FreeMind document: {error}")))?;
    let root_element = document.root_element();
    if root_element.tag_name().name() != "map" {
        return Err(Error::Parse(
            "FreeMind root element must be <map>".to_owned(),
        ));
    }
    let top_level: Vec<_> = root_element
        .children()
        .filter(|node| node.is_element() && node.tag_name().name() == "node")
        .collect();
    if top_level.is_empty() {
        return Err(Error::Parse("FreeMind map has no <node>".to_owned()));
    }
    let mut nodes = Vec::with_capacity(top_level.len());
    for element in top_level {
        nodes.push(build_node(element)?);
    }
    let (title, root_node) = if nodes.len() == 1 {
        let root = nodes.pop().expect("checked length");
        let text = root.text.trim();
        let title = if text.is_empty() {
            "Untitled map".to_owned()
        } else {
            text.to_owned()
        };
        (title, root)
    } else {
        let mut root = Node::new("Mind map");
        root.children = nodes;
        ("Mind map".to_owned(), root)
    };
    let mut map = MindMap::new(title, "");
    map.root = root_node;
    map.validate()?;
    Ok(map)
}

fn build_node(root: roxmltree::Node<'_, '_>) -> Result<Node> {
    enum Task<'a, 'i> {
        Enter(roxmltree::Node<'a, 'i>),
        Exit(roxmltree::Node<'a, 'i>, usize),
    }
    let mut stack = vec![Task::Enter(root)];
    let mut done: Vec<Node> = Vec::new();
    while let Some(task) = stack.pop() {
        match task {
            Task::Enter(xml) => {
                let children: Vec<_> = xml
                    .children()
                    .filter(|node| node.is_element() && node.tag_name().name() == "node")
                    .collect();
                stack.push(Task::Exit(xml, children.len()));
                for child in children.into_iter().rev() {
                    stack.push(Task::Enter(child));
                }
            }
            Task::Exit(xml, count) => {
                let children = done.split_off(done.len() - count);
                let text = xml
                    .attribute("TEXT")
                    .or_else(|| xml.attribute("text"))
                    .unwrap_or("");
                let mut node = Node::new(text);
                if let Some(color) = xml.attribute("COLOR")
                    && is_valid_color(color)
                {
                    node.color = Some(color.to_owned());
                }
                if xml
                    .attribute("FOLDED")
                    .is_some_and(|value| value.eq_ignore_ascii_case("true") || value == "1")
                {
                    node.collapsed = true;
                }
                if let Some(link) = xml.attribute("LINK") {
                    let link = link.trim();
                    if !link.is_empty() {
                        node.link = Some(link.to_owned());
                    }
                }
                if let Some(note) = freemind_note(xml) {
                    node.note = note;
                }
                node.children = children;
                done.push(node);
            }
        }
    }
    done.pop()
        .ok_or_else(|| Error::Parse("invalid FreeMind node".to_owned()))
}

/// Flattens the first `<richcontent TYPE="NOTE">` into plain text.
fn freemind_note(xml: roxmltree::Node<'_, '_>) -> Option<String> {
    let rich = xml.children().find(|node| {
        node.is_element()
            && node.tag_name().name() == "richcontent"
            && node
                .attribute("TYPE")
                .is_some_and(|kind| kind.eq_ignore_ascii_case("NOTE"))
    })?;
    enum Task<'a, 'i> {
        Enter(roxmltree::Node<'a, 'i>),
        Exit(roxmltree::Node<'a, 'i>),
    }
    let mut stack = vec![Task::Enter(rich)];
    let mut out = String::new();
    while let Some(task) = stack.pop() {
        match task {
            Task::Enter(node) => {
                if node.is_text() {
                    if let Some(text) = node.text() {
                        out.push_str(text);
                    }
                    continue;
                }
                if !node.is_element() {
                    continue;
                }
                let tag = node.tag_name().name().to_ascii_lowercase();
                if matches!(tag.as_str(), "head" | "style" | "script") {
                    continue;
                }
                if tag == "br" {
                    out.push('\n');
                    continue;
                }
                let block = matches!(
                    tag.as_str(),
                    "p" | "div" | "li" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                );
                if block && !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                stack.push(Task::Exit(node));
                let children: Vec<_> = node.children().collect();
                for child in children.into_iter().rev() {
                    stack.push(Task::Enter(child));
                }
            }
            Task::Exit(node) => {
                let tag = node.tag_name().name().to_ascii_lowercase();
                let block = matches!(
                    tag.as_str(),
                    "p" | "div" | "li" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                );
                if block && !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
    }
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn indent(depth: usize) -> String {
    "  ".repeat(depth.min(32))
}

fn note_html(note: &str) -> String {
    note.split('\n')
        .map(escape_text)
        .collect::<Vec<_>>()
        .join("<br/>")
}

/// Serializes a map as a FreeMind `.mm` document.
#[must_use]
pub fn to_freemind(map: &MindMap) -> String {
    let mut out = String::from("<map version=\"1.0.1\">\n");
    enum Task<'a> {
        Open(&'a Node, usize),
        Note(&'a Node, usize),
        Close(usize),
    }
    let mut stack = vec![Task::Open(&map.root, 1)];
    while let Some(task) = stack.pop() {
        match task {
            Task::Open(node, depth) => {
                out.push_str(&indent(depth));
                out.push_str("<node ID=\"");
                out.push_str(&escape_attribute(&node.id));
                out.push_str("\" TEXT=\"");
                out.push_str(&escape_attribute(&node.text));
                out.push('"');
                if let Some(color) = &node.color
                    && is_valid_color(color)
                {
                    out.push_str(" COLOR=\"");
                    out.push_str(&escape_attribute(color));
                    out.push('"');
                }
                if node.collapsed {
                    out.push_str(" FOLDED=\"true\"");
                }
                if let Some(link) = &node.link {
                    out.push_str(" LINK=\"");
                    out.push_str(&escape_attribute(link));
                    out.push('"');
                }
                let has_note = !node.note.trim().is_empty();
                if node.children.is_empty() && !has_note {
                    out.push_str("/>\n");
                } else {
                    out.push_str(">\n");
                    stack.push(Task::Close(depth));
                    for child in node.children.iter().rev() {
                        stack.push(Task::Open(child, depth + 1));
                    }
                    if has_note {
                        stack.push(Task::Note(node, depth + 1));
                    }
                }
            }
            Task::Note(node, depth) => {
                out.push_str(&indent(depth));
                out.push_str("<richcontent TYPE=\"NOTE\"><html><head/><body><p>");
                out.push_str(&note_html(&node.note));
                out.push_str("</p></body></html></richcontent>\n");
            }
            Task::Close(depth) => {
                out.push_str(&indent(depth));
                out.push_str("</node>\n");
            }
        }
    }
    out.push_str("</map>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freemind_round_trips_all_node_fields() {
        let mut map = MindMap::new("Map title", "Root & <center>");
        let root = map.root.id.clone();
        let a = map.add_child(&root, "Branch \"quoted\"").unwrap();
        map.set_note(&a, "Line one\nLine two & <tag>").unwrap();
        map.set_color(&a, Some("#ff8800")).unwrap();
        map.set_collapsed(&a, true).unwrap();
        map.set_link(&a, Some("https://example.com/docs?a=1&b=2"))
            .unwrap();
        let b = map.add_child(&root, "Plain").unwrap();
        map.set_note(&b, "Only a note").unwrap();

        let xml = to_freemind(&map);
        assert!(xml.starts_with("<map version=\"1.0.1\">"));
        let parsed = from_freemind(&xml).unwrap();
        assert_eq!(parsed.title, "Root & <center>");
        assert_eq!(parsed.root.text, map.root.text);
        let child = &parsed.root.children[0];
        assert_eq!(child.text, "Branch \"quoted\"");
        assert_eq!(child.note, "Line one\nLine two & <tag>");
        assert_eq!(child.color.as_deref(), Some("#ff8800"));
        assert!(child.collapsed);
        assert_eq!(
            child.link.as_deref(),
            Some("https://example.com/docs?a=1&b=2")
        );
        assert_eq!(parsed.root.children[1].note, "Only a note");
        let exported = to_freemind(&parsed);
        assert!(exported.contains("TEXT=\"Root &amp; &lt;center&gt;\""));
        assert!(exported.contains("COLOR=\"#ff8800\""));
        assert!(exported.contains("FOLDED=\"true\""));
        assert!(exported.contains("<richcontent TYPE=\"NOTE\"><html><head/><body><p>Line one<br/>Line two &amp; &lt;tag&gt;</p>"));
    }

    #[test]
    fn freemind_imports_notes_colors_and_ignores_invalid_colors() {
        let xml = r##"<map version="1.0.1">
            <node TEXT="Root" COLOR="not-a-color" FOLDED="true">
                <richcontent TYPE="NOTE"><html><head><style>p{color:red}</style></head>
                <body><p>First <b>bold</b></p><p>Second<br/>line</p></body></html></richcontent>
                <node TEXT="Child" COLOR="#112233" LINK="notes.txt"/>
            </node>
        </map>"##;
        let map = from_freemind(xml).unwrap();
        assert_eq!(map.root.color, None);
        assert!(map.root.collapsed);
        assert_eq!(map.root.note, "First bold\nSecond\nline");
        let child = &map.root.children[0];
        assert_eq!(child.color.as_deref(), Some("#112233"));
        assert_eq!(child.link.as_deref(), Some("notes.txt"));
    }

    #[test]
    fn freemind_rejects_invalid_documents() {
        assert!(from_freemind("not xml").is_err());
        assert!(from_freemind("<map version=\"1.0.1\"/>").is_err());
        assert!(from_freemind("<opml/>").is_err());
        assert!(
            from_freemind(r#"<map><node TEXT="Root" LINK="javascript:alert(1)"/></map>"#).is_err()
        );
    }

    #[test]
    fn freemind_handles_deep_maps_without_recursion() {
        let depth = 2_000;
        let mut map = MindMap::new("Deep", "Root");
        let mut current = map.root.id.clone();
        for index in 0..depth {
            current = map.add_child(&current, format!("N{index}")).unwrap();
        }
        let xml = to_freemind(&map);
        let parsed = from_freemind(&xml).unwrap();
        assert_eq!(parsed.node_count(), map.node_count());
    }
}
