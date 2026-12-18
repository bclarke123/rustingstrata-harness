//! Minimal markdown for the TUI: fenced code blocks, headings, lists, quotes and rules, plus inline
//! `code`, **bold**, *italic* and [links](url). A marker without a partner is shown as written, so
//! `2 * 3` or a half-streamed `**bold` stays readable.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

fn code_style() -> Style {
    Style::new().fg(Color::LightBlue)
}

fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

/// Renders `text` into lines, with every style layered over `base`.
pub fn render(text: &str, base: Style) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut in_code = false;
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r').replace('\t', "    ");
        let body = line.trim_start();
        let indent = line[..line.len() - body.len()].to_string();

        if body.starts_with("```") {
            in_code = !in_code;
            out.push(Line::styled(line.clone(), base.patch(dim())));
        } else if in_code {
            out.push(Line::styled(line, base.patch(code_style())));
        } else if let Some(title) = heading(body) {
            let style = base.patch(Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD));
            out.push(Line::from(inline(title, style)));
        } else if is_rule(body) {
            out.push(Line::styled("─".repeat(40), base.patch(dim())));
        } else if let Some(rest) = body.strip_prefix('>') {
            let mut spans = vec![Span::styled(format!("{indent}│ "), base.patch(dim()))];
            spans.extend(inline(rest.trim_start(), base.add_modifier(Modifier::ITALIC)));
            out.push(Line::from(spans));
        } else if let Some(rest) = ["- ", "* ", "+ "].iter().find_map(|m| body.strip_prefix(m)) {
            let mut spans = vec![Span::styled(format!("{indent}• "), base)];
            spans.extend(inline(rest, base));
            out.push(Line::from(spans));
        } else {
            let mut spans = vec![Span::styled(indent, base)];
            spans.extend(inline(body, base));
            out.push(Line::from(spans));
        }
    }
    out
}

/// "## Title" → "Title"
fn heading(body: &str) -> Option<&str> {
    let hashes = body.len() - body.trim_start_matches('#').len();
    if (1..=6).contains(&hashes) { body[hashes..].strip_prefix(' ') } else { None }
}

/// "---", "***", "___" (spaces allowed between).
fn is_rule(body: &str) -> bool {
    let s: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    s.len() >= 3 && ["-", "*", "_"].iter().any(|m| s.chars().all(|c| c.to_string() == *m))
}

/// Inline markup in one line, scanned left to right.
fn inline(s: &str, base: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut plain = String::new();
    let mut i = 0;
    while i < s.len() {
        if let Some((len, styled)) = token(&s[i..], base) {
            if !plain.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut plain), base));
            }
            spans.extend(styled);
            i += len;
        } else {
            let c = s[i..].chars().next().unwrap();
            plain.push(c);
            i += c.len_utf8();
        }
    }
    if !plain.is_empty() {
        spans.push(Span::styled(plain, base));
    }
    spans
}

/// If `s` starts with a complete inline element, returns its length in bytes and its spans.
fn token(s: &str, base: Style) -> Option<(usize, Vec<Span<'static>>)> {
    if let Some(rest) = s.strip_prefix('`') {
        let end = rest.find('`').filter(|&e| e > 0)?;
        return Some((end + 2, vec![Span::styled(rest[..end].to_string(), base.patch(code_style()))]));
    }
    for (marker, modifier) in [
        ("***", Modifier::BOLD | Modifier::ITALIC),
        ("**", Modifier::BOLD),
        ("*", Modifier::ITALIC),
    ] {
        if let Some(rest) = s.strip_prefix(marker) {
            // Emphasis must hug its text: "* not italic *" and "2 * 3" stay as written.
            let end = rest.find(marker)?;
            let inner = &rest[..end];
            if inner.is_empty() || inner.starts_with(' ') || inner.ends_with(' ') {
                return None;
            }
            return Some((end + 2 * marker.len(), inline(inner, base.add_modifier(modifier))));
        }
    }
    if let Some(rest) = s.strip_prefix('[') {
        let close = rest.find("](")?;
        let url_len = rest[close + 2..].find(')')?;
        let url = &rest[close + 2..close + 2 + url_len];
        let mut spans = inline(&rest[..close], base.add_modifier(Modifier::UNDERLINED));
        spans.push(Span::styled(format!(" ({url})"), base.patch(dim())));
        return Some((1 + close + 2 + url_len + 1, spans));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect()
    }

    /// The style of the span on the first line whose text is exactly `needle`.
    fn style_of(lines: &[Line], needle: &str) -> Style {
        lines[0].spans.iter().find(|s| s.content == needle).unwrap().style
    }

    #[test]
    fn bold_italic_and_code_anywhere_in_a_line() {
        let l = render("a **b** and *c* and `d`", Style::new());
        assert_eq!(text(&l), ["a b and c and d"]);
        assert!(style_of(&l, "b").add_modifier.contains(Modifier::BOLD));
        assert!(style_of(&l, "c").add_modifier.contains(Modifier::ITALIC));
        assert_eq!(style_of(&l, "d").fg, Some(Color::LightBlue));
    }

    #[test]
    fn unmatched_or_spaced_markers_stay_literal() {
        let l = render("2 * 3 * 4, snake_case, **unclosed", Style::new());
        assert_eq!(text(&l), ["2 * 3 * 4, snake_case, **unclosed"]);
    }

    #[test]
    fn code_inside_bold_is_not_parsed_as_markdown() {
        let l = render("`**not bold**`", Style::new());
        assert_eq!(text(&l), ["**not bold**"]);
    }

    #[test]
    fn blocks() {
        let l = render("# Title\n- item\n  * nested\n> quote\n---", Style::new());
        assert_eq!(text(&l), ["Title", "• item", "  • nested", "│ quote", &"─".repeat(40)]);
    }

    #[test]
    fn fenced_code_is_left_alone() {
        let l = render("```rust\nlet x = a * b; // **no**\n```\n**yes**", Style::new());
        assert_eq!(text(&l), ["```rust", "let x = a * b; // **no**", "```", "yes"]);
    }

    #[test]
    fn links_show_their_url() {
        let l = render("see [the docs](https://x.dev) now", Style::new());
        assert_eq!(text(&l), ["see the docs (https://x.dev) now"]);
    }

    #[test]
    fn base_style_is_kept() {
        let base = Style::new().fg(Color::DarkGray);
        let l = render("plain **bold**", base);
        assert_eq!(style_of(&l, "plain ").fg, Some(Color::DarkGray));
        assert_eq!(style_of(&l, "bold").fg, Some(Color::DarkGray));
    }
}
