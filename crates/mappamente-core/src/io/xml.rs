//! Small XML escaping helpers shared by the OPML and FreeMind codecs.

/// Whether `ch` is allowed in an XML 1.0 document.
pub(crate) fn is_xml_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{9}' | '\u{A}' | '\u{D}' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}'
    )
}

fn escape_common(text: &str, attribute: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            '\'' if attribute => out.push_str("&apos;"),
            '\n' if attribute => out.push_str("&#10;"),
            '\r' if attribute => out.push_str("&#13;"),
            '\t' if attribute => out.push_str("&#9;"),
            ch if is_xml_char(ch) => out.push(ch),
            _ => out.push('\u{FFFD}'),
        }
    }
    out
}

/// Escapes a double-quoted XML attribute value, preserving newlines and tabs
/// through character references so they survive attribute normalization.
pub(crate) fn escape_attribute(text: &str) -> String {
    escape_common(text, true)
}

/// Escapes element text content.
pub(crate) fn escape_text(text: &str) -> String {
    escape_common(text, false)
}
