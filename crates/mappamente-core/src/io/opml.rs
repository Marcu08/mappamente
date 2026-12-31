//! OPML 2.0 import/export.
//!
//! A map is written as one `<outline>` tree inside `<body>`; the map title is
//! stored in `<head><title>`. Notes and node links use the legacy OPML
//! `_note` and `_link` attributes so they survive a round trip without
//! breaking standard OPML readers.

use crate::error::{Error, Result};
use crate::io::xml::{escape_attribute, escape_text};
use crate::model::{MindMap, Node};

/// Parses an OPML 2.0 document into a map.
///
/// A single top-level outline becomes the map root. Multiple top-level
/// outlines are attached below a synthetic root named after the document
/// title (or "Mind map").
pub fn from_opml(text: &str) -> Result<MindMap> {
    let document = roxmltree::Document::parse(text)
        .map_err(|error| Error::Parse(format!("invalid OPML: {error}")))?;
    let root = document.root_element();
    if root.tag_name().name() != "opml" {
        return Err(Error::Parse("OPML root element must be <opml>".to_owned()));
    }
    let head_title = root
        .children()
        .find(|node| node.is_element() && node.tag_name().name() == "head")
        .and_then(|head| {
            head.children()
                .find(|node| node.is_element() && node.tag_name().name() == "title")
        })
        .and_then(|title| title.text())
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_owned);
    let body = root
        .children()
        .find(|node| node.is_element() && node.tag_name().name() == "body")
        .ok_or_else(|| Error::Parse("OPML document has no <body>".to_owned()))?;
    let outlines: Vec<_> = body
        .children()
        .filter(|node| node.is_element() && node.tag_name().name() == "outline")
        .collect();
    if outlines.is_empty() {
        return Err(Error::Parse("OPML outline is empty".to_owned()));
    }
    let mut nodes = Vec::with_capacity(outlines.len());
    for outline in outlines {
        nodes.push(build_outline(outline)?);
    }
    let (title, root_node) = if nodes.len() == 1 {
        let root = nodes.pop().expect("checked length");
        let title = head_title
            .or_else(|| {
                let text = root.text.trim();
                (!text.is_empty()).then(|| text.to_owned())
            })
            .unwrap_or_else(|| "Untitled map".to_owned());
        (title, root)
    } else {
        let title = head_title.unwrap_or_else(|| "Mind map".to_owned());
        let mut root = Node::new(title.clone());
        root.children = nodes;
        (title, root)
    };
    let mut map = MindMap::new(title, "");
    map.root = root_node;
    map.validate()?;
    Ok(map)
}

fn build_outline(root: roxmltree::Node<'_, '_>) -> Result<Node> {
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
                    .filter(|node| node.is_element() && node.tag_name().name() == "outline")
                    .collect();
                stack.push(Task::Exit(xml, children.len()));
                for child in children.into_iter().rev() {
                    stack.push(Task::Enter(child));
                }
            }
            Task::Exit(xml, count) => {
                let children = done.split_off(done.len() - count);
                let text = xml
                    .attribute("text")
                    .or_else(|| xml.attribute("title"))
                    .unwrap_or("");
                let mut node = Node::new(text);
                if let Some(note) = xml.attribute("_note") {
                    node.note = note.to_owned();
                }
                if let Some(link) = xml.attribute("_link").or_else(|| xml.attribute("link")) {
                    let link = link.trim();
                    if !link.is_empty() {
                        node.link = Some(link.to_owned());
                    }
                }
                node.children = children;
                done.push(node);
            }
        }
    }
    done.pop()
        .ok_or_else(|| Error::Parse("invalid OPML outline".to_owned()))
}

fn indent(depth: usize) -> String {
    "  ".repeat(depth.min(32))
}

/// Serializes a map as an OPML 2.0 document.
#[must_use]
pub fn to_opml(map: &MindMap) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<opml version=\"2.0\">\n  <head>\n    <title>",
    );
    out.push_str(&escape_text(map.title.trim()));
    out.push_str("</title>\n  </head>\n  <body>\n");
    enum Task<'a> {
        Open(&'a Node, usize),
        Close(usize),
    }
    let mut stack = vec![Task::Open(&map.root, 2)];
    while let Some(task) = stack.pop() {
        match task {
            Task::Open(node, depth) => {
                out.push_str(&indent(depth));
                out.push_str("<outline text=\"");
                out.push_str(&escape_attribute(&node.text));
                out.push('"');
                if !node.note.is_empty() {
                    out.push_str(" _note=\"");
                    out.push_str(&escape_attribute(&node.note));
                    out.push('"');
                }
                if let Some(link) = &node.link {
                    out.push_str(" _link=\"");
                    out.push_str(&escape_attribute(link));
                    out.push('"');
                }
                if node.children.is_empty() {
                    out.push_str("/>\n");
                } else {
                    out.push_str(">\n");
                    stack.push(Task::Close(depth));
                    for child in node.children.iter().rev() {
                        stack.push(Task::Open(child, depth + 1));
                    }
                }
            }
            Task::Close(depth) => {
                out.push_str(&indent(depth));
                out.push_str("</outline>\n");
            }
        }
    }
    out.push_str("  </body>\n</opml>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opml_round_trips_text_notes_links_and_structure() {
        let mut map = MindMap::new("Project & <Plan>", "Root \"idea\"");
        let root = map.root.id.clone();
        let a = map.add_child(&root, "Branch\nline two").unwrap();
        map.set_note(&a, "A note & <tag>\nsecond line").unwrap();
        map.set_link(&a, Some("https://example.com/a?x=1&y=2"))
            .unwrap();
        let b = map.add_child(&a, "Leaf").unwrap();
        map.set_note(&b, "Leaf note").unwrap();

        let xml = to_opml(&map);
        assert!(
            xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<opml version=\"2.0\">")
        );
        assert!(xml.contains("<title>Project &amp; &lt;Plan&gt;</title>"));
        let parsed = from_opml(&xml).unwrap();
        assert_eq!(parsed.title, map.title);
        assert_eq!(parsed.root.text, map.root.text);
        let child = &parsed.root.children[0];
        assert_eq!(child.text, "Branch\nline two");
        assert_eq!(child.note, "A note & <tag>\nsecond line");
        assert_eq!(child.link.as_deref(), Some("https://example.com/a?x=1&y=2"));
        assert_eq!(child.children[0].text, "Leaf");
        assert_eq!(child.children[0].note, "Leaf note");
        // Round-tripping again is stable.
        assert_eq!(to_opml(&parsed), xml);
    }

    #[test]
    fn opml_multiple_top_level_outlines_are_wrapped() {
        let xml = r#"<opml version="2.0"><head><title>Two</title></head><body>
            <outline text="First"><outline text="Child"/></outline>
            <outline text="Second"/>
        </body></opml>"#;
        let map = from_opml(xml).unwrap();
        assert_eq!(map.title, "Two");
        assert_eq!(map.root.text, "Two");
        assert_eq!(map.root.children.len(), 2);
        assert_eq!(map.root.children[0].children[0].text, "Child");
    }

    #[test]
    fn opml_rejects_empty_or_invalid_documents() {
        assert!(from_opml("not xml").is_err());
        assert!(from_opml("<opml version=\"2.0\"><body/></opml>").is_err());
        assert!(from_opml("<opml version=\"2.0\"><head/></opml>").is_err());
        assert!(from_opml("<html><body/></html>").is_err());
        assert!(
            from_opml(
                r#"<opml version="2.0"><body><outline text="Root" _link="javascript:alert(1)"/></body></opml>"#
            )
            .is_err()
        );
    }

    #[test]
    fn opml_handles_deep_outlines_without_recursion() {
        let depth = 2_000;
        let mut map = MindMap::new("Deep", "Root");
        let mut current = map.root.id.clone();
        for index in 0..depth {
            current = map.add_child(&current, format!("N{index}")).unwrap();
        }
        let xml = to_opml(&map);
        let parsed = from_opml(&xml).unwrap();
        assert_eq!(parsed.node_count(), map.node_count());
    }
}
