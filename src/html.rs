//! HTML to readable text, for web_fetch and the wiki tool: headings, paragraphs, lists and table rows keep their
//! shape; scripts, styles and citation markers are dropped; entities are decoded.

/// Elements whose content is dropped entirely.
const SKIP: &[&str] = &["script", "style", "head", "noscript", "template", "svg", "math", "button", "nav", "footer"];
/// Classes whose element is dropped: citation markers like [1], edit links, hidden or print-only notes.
const SKIP_CLASSES: &[&str] = &["reference", "mw-editsection", "noprint", "mw-empty-elt", "navbox", "metadata", "hatnote"];
/// Elements with no closing tag.
const VOID: &[&str] = &["br", "img", "hr", "meta", "link", "input", "area", "base", "col", "embed", "source", "track", "wbr"];

pub fn to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 3);
    // While Some, everything is dropped until this element closes: (its name, nesting depth).
    let mut skip: Option<(String, usize)> = None;
    let mut pre = 0usize;
    // Inside a table cell, blocks and line breaks become spaces, so each table row stays on one line.
    let mut cell = 0usize;
    let mut rest = html;
    while !rest.is_empty() {
        let Some(lt) = rest.find('<') else {
            if skip.is_none() {
                push_text(&mut out, rest, pre > 0);
            }
            break;
        };
        if skip.is_none() {
            push_text(&mut out, &rest[..lt], pre > 0);
        }
        rest = &rest[lt..];
        // Comments and <!DOCTYPE>.
        if let Some(r) = rest.strip_prefix("<!--") {
            rest = r.find("-->").map_or("", |i| &r[i + 3..]);
            continue;
        }
        let Some(gt) = rest.find('>') else { break };
        let tag = &rest[1..gt];
        rest = &rest[gt + 1..];
        let closing = tag.starts_with('/');
        let body = tag.trim_start_matches('/');
        let name: String = body.chars().take_while(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
        if name.is_empty() {
            continue;
        }
        let self_closing = body.ends_with('/') || VOID.contains(&name.as_str());

        if let Some((skipped, depth)) = skip.as_mut() {
            if *skipped == name && !self_closing {
                if closing {
                    *depth -= 1;
                    if *depth == 0 {
                        skip = None;
                    }
                } else {
                    *depth += 1;
                }
            }
            continue;
        }
        if !closing && !self_closing && (SKIP.contains(&name.as_str()) || has_skip_class(body)) {
            skip = Some((name, 1));
            continue;
        }

        let blocky = matches!(
            name.as_str(),
            "p" | "div" | "section" | "article" | "table" | "ul" | "ol" | "dl" | "blockquote" | "figure" | "h1" | "h2"
                | "h3" | "h4" | "h5" | "h6" | "dd" | "dt" | "caption" | "br" | "tr" | "pre"
        );
        if cell > 0 && blocky && !matches!(name.as_str(), "td" | "th") {
            soft_space(&mut out);
            continue;
        }
        match (name.as_str(), closing) {
            ("li", false) if cell > 0 => {
                if !out.ends_with("| ") && !out.ends_with('\n') {
                    out.push_str("; ");
                }
            }
            ("td" | "th", true) => cell = cell.saturating_sub(1),
            ("pre", false) => {
                pre += 1;
                block(&mut out);
            }
            ("pre", true) => {
                pre = pre.saturating_sub(1);
                block(&mut out);
            }
            ("br", _) => out.push('\n'),
            ("li", false) => {
                line(&mut out);
                out.push_str("- ");
            }
            ("td" | "th", false) => {
                cell += 1;
                if !out.ends_with('\n') && !out.is_empty() {
                    let trimmed = out.trim_end_matches(' ').len();
                    out.truncate(trimmed);
                    out.push_str(" | ");
                }
            }
            ("tr", _) => {
                cell = 0;
                line(&mut out);
            }
            (h @ ("h1" | "h2" | "h3" | "h4" | "h5" | "h6"), false) => {
                block(&mut out);
                let level = h[1..].parse::<usize>().unwrap_or(2);
                out.push_str(&"#".repeat(level));
                out.push(' ');
            }
            ("p" | "div" | "section" | "article" | "table" | "ul" | "ol" | "dl" | "blockquote" | "figure" | "h1" | "h2"
            | "h3" | "h4" | "h5" | "h6" | "dd" | "dt" | "caption", _) => block(&mut out),
            _ => {}
        }
    }
    tidy(&out)
}

fn has_skip_class(tag: &str) -> bool {
    let lower = tag.to_ascii_lowercase();
    let Some(i) = lower.find("class=") else { return false };
    let v = &lower[i + 6..];
    let quote = v.chars().next().filter(|c| *c == '"' || *c == '\'');
    let v = quote.map_or(v, |q| &v[1..v[1..].find(q).map_or(v.len(), |e| e + 1)]);
    let v = if quote.is_none() { v.split_whitespace().next().unwrap_or("") } else { v };
    v.split_whitespace().any(|c| SKIP_CLASSES.contains(&c))
}

/// Text between tags: whitespace runs become one space, except inside <pre>.
fn push_text(out: &mut String, text: &str, pre: bool) {
    let text = decode(text);
    if pre {
        out.push_str(&text);
        return;
    }
    for (i, word) in text.split(|c: char| c.is_whitespace()).enumerate() {
        if i > 0 && !out.ends_with([' ', '\n']) && !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
}

fn soft_space(out: &mut String) {
    if !out.is_empty() && !out.ends_with([' ', '\n']) {
        out.push(' ');
    }
}

fn line(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn block(out: &mut String) {
    line(out);
    if !out.is_empty() && !out.ends_with("\n\n") {
        out.push('\n');
    }
}

/// Trims the end of each line (the start keeps <pre> indentation) and keeps at most one blank line in a row.
fn tidy(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank = 0;
    for l in s.lines() {
        let l = l.trim_end();
        if l.trim().is_empty() {
            blank += 1;
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank > 0 { "\n\n" } else { "\n" });
        }
        blank = 0;
        out.push_str(l);
    }
    out
}

/// Decodes character references: numeric ones and the named ones that turn up in practice.
pub fn decode(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest[1..].find(|c: char| c == ';' || c.is_whitespace() || c == '&').map(|e| e + 1);
        let entity = end.filter(|&e| rest.as_bytes().get(e) == Some(&b';')).map(|e| &rest[1..e]);
        let ch = entity.and_then(|e| match e {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" | "#160" => Some(' '),
            "ndash" => Some('–'),
            "mdash" => Some('—'),
            "hellip" => Some('…'),
            "deg" => Some('°'),
            "times" => Some('×'),
            "minus" => Some('−'),
            "lsquo" => Some('‘'),
            "rsquo" => Some('’'),
            "ldquo" => Some('“'),
            "rdquo" => Some('”'),
            "middot" => Some('·'),
            "copy" => Some('©'),
            _ => {
                let n = e.strip_prefix("#x").or_else(|| e.strip_prefix("#X")).map(|h| u32::from_str_radix(h, 16));
                let n = n.or_else(|| e.strip_prefix('#').map(|d| d.parse::<u32>()));
                n.and_then(Result::ok).and_then(char::from_u32)
            }
        });
        match (ch, entity) {
            (Some(c), Some(e)) => {
                out.push(c);
                rest = &rest[e.len() + 2..];
            }
            _ => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_structure_and_drops_noise() {
        let html = r#"<html><head><title>x</title><style>p{color:red}</style></head><body>
            <h2>History <span class="mw-editsection">[edit]</span></h2>
            <p>Founded in <b>1791</b>,&nbsp;the town grew.<sup class="reference">[1]</sup></p>
            <script>alert(1)</script>
            <ul><li>One</li><li>Two &amp; three</li></ul>
            <table><tr><th>Population</th><td>42,000</td></tr></table>
            <pre>fn main() {
    x();
}</pre></body></html>"#;
        let text = to_text(html);
        assert_eq!(
            text,
            "## History\n\nFounded in 1791, the town grew.\n\n- One\n- Two & three\n\nPopulation | 42,000\n\nfn main() {\n    x();\n}"
        );
    }

    #[test]
    fn nested_skipped_elements_end_at_their_own_close() {
        let html = r#"<div class="navbox"><div>inner</div><div>more</div></div><p>kept</p>"#;
        assert_eq!(to_text(html), "kept");
    }

    #[test]
    fn table_cells_stay_on_one_line() {
        let html = "<table><tr><th>Primary inflows</th><td><div>Otter Creek</div><div>Winooski River</div></td></tr>\
                    <tr><th>Basin</th><td><ul><li>Canada</li><li>United States</li></ul></td></tr></table><p>After</p>";
        assert_eq!(to_text(html), "Primary inflows | Otter Creek Winooski River\nBasin | Canada; United States\n\nAfter");
    }

    #[test]
    fn decodes_entities() {
        assert_eq!(decode("a &lt;b&gt; &#233; &#x2713; &bogus; & c"), "a <b> é ✓ &bogus; & c");
    }
}
