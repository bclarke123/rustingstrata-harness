//! Finds and applies one edit_file replacement, with fallbacks for the ways a model gets
//! old_string slightly wrong. Works on text with \n line endings; the caller converts CRLF.
//!
//! Order: an exact match; then the same after undoing over-escaped quotes and backslashes, or
//! after straightening curly quotes; then a line-by-line match that ignores each line's
//! leading and trailing whitespace. A fallback is used only when it matches exactly once.

#[derive(Debug)]
pub struct Applied {
    pub text: String,
    pub count: usize,
    /// Set when a fallback made the match, so the model can be told.
    pub note: Option<&'static str>,
}

pub fn apply(text: &str, old: &str, new: &str, all: bool) -> Result<Applied, String> {
    let variants = [
        (old.to_string(), new.to_string(), None),
        (unescape(old), unescape(new), Some("matched after undoing escaped quotes or backslashes in old_string")),
        (straighten(old), straighten(new), Some("matched after replacing curly quotes with straight ones")),
    ];
    let mut ambiguous = None;
    for (i, (o, n, note)) in variants.iter().enumerate() {
        if o.is_empty() || (i > 0 && o == old) {
            continue;
        }
        let count = text.matches(o.as_str()).count();
        if count == 1 || (count > 1 && all) {
            return Ok(Applied { text: text.replace(o.as_str(), n), count, note: *note });
        }
        if count > 1 {
            ambiguous.get_or_insert(count);
        }
    }
    if let Some(n) = ambiguous {
        return Err(format!("old_string occurs {n} times; add surrounding lines or set replace_all"));
    }
    for (o, n, _) in &variants {
        if let Some(t) = by_lines(text, o, n)? {
            return Ok(Applied {
                text: t,
                count: 1,
                note: Some("matched ignoring indentation and trailing spaces; check the indentation of the result"),
            });
        }
    }
    Err(format!("old_string not found.{}", closest(text, old)))
}

/// `\"` → `"`, `\'` → `'`, `\\` → `\`: what a model writes when it escapes text twice.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('\\', Some(&next @ ('"' | '\'' | '\\'))) => {
                out.push(next);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

fn straighten(s: &str) -> String {
    s.replace(['\u{2018}', '\u{2019}'], "'").replace(['\u{201C}', '\u{201D}'], "\"")
}

fn indent(s: &str) -> &str {
    &s[..s.len() - s.trim_start().len()]
}

/// Matches whole lines with each line trimmed. On one match, swaps those lines for `new`,
/// moved to the indentation the file actually has there.
fn by_lines(text: &str, old: &str, new: &str) -> Result<Option<String>, String> {
    let old_lines: Vec<&str> = old.trim_matches('\n').split('\n').collect();
    let Some(first) = old_lines.iter().position(|l| !l.trim().is_empty()) else { return Ok(None) };
    let file: Vec<&str> = text.split('\n').collect();
    let k = old_lines.len();
    if file.len() < k {
        return Ok(None);
    }
    let starts: Vec<usize> =
        (0..=file.len() - k).filter(|&i| (0..k).all(|j| file[i + j].trim() == old_lines[j].trim())).collect();
    let i = match starts[..] {
        [] => return Ok(None),
        [i] => i,
        _ => return Err(format!("old_string occurs {} times (ignoring indentation); add surrounding lines", starts.len())),
    };

    let (from, to) = (indent(old_lines[first]), indent(file[i + first]));
    let new = new.trim_matches('\n');
    let mut out: Vec<String> = file[..i].iter().map(|s| s.to_string()).collect();
    if !new.is_empty() {
        for l in new.split('\n') {
            out.push(match l.strip_prefix(from) {
                Some(rest) if !l.trim().is_empty() => format!("{to}{rest}"),
                _ => l.to_string(),
            });
        }
    }
    out.extend(file[i + k..].iter().map(|s| s.to_string()));
    Ok(Some(out.join("\n")))
}

/// Points at where old_string probably was, and at the first line that differs, so the next try can
/// copy the real text.
fn closest(text: &str, old: &str) -> String {
    let wanted: Vec<&str> = old.trim_matches('\n').split('\n').collect();
    let file: Vec<&str> = text.split('\n').collect();
    // Lines such as "}" or "" are everywhere, so only longer lines say where old_string belongs.
    let telling = |l: &str| l.trim().len() >= 4;

    // Each telling line of old_string that the file has votes for where old_string would start. Votes
    // within a few lines of each other add up, so a line added or missing in old_string doesn't split them.
    let mut votes = vec![0usize; file.len() + wanted.len()];
    for (j, w) in wanted.iter().enumerate().filter(|(_, w)| telling(w)) {
        for (p, f) in file.iter().enumerate() {
            if f.trim() == w.trim() {
                votes[(p + wanted.len()).saturating_sub(j)] += 1;
            }
        }
    }
    let near = |i: usize| votes[i.saturating_sub(3)..(i + 4).min(votes.len())].iter().sum::<usize>();
    let best = (0..votes.len()).filter(|&i| votes[i] > 0).max_by_key(|&i| (near(i), std::cmp::Reverse(i)));
    let Some(best) = best else {
        return " No line of it appears in the file: it has changed, or this is the wrong file. Read it again \
                before editing."
            .into();
    };
    let at = best.saturating_sub(wanted.len()).min(file.len().saturating_sub(1));
    let matched = wanted.iter().enumerate().filter(|(j, w)| telling(w) && file.get(at + j).is_some_and(|f| f.trim() == w.trim())).count();
    let total = wanted.iter().filter(|w| telling(w)).count();

    let mut out = String::new();
    if matched * 2 < total {
        out.push_str(&format!(
            " Only {matched} of its {total} lines match the file in place: the file has probably changed since you \
             read it. Read that part again before editing."
        ));
    }
    let start = at.saturating_sub(2);
    let end = (at + wanted.len() + 2).min(file.len()).min(start + 40);
    let shown: Vec<String> = (start..end).map(|n| format!("{}\t{}", n + 1, file[n])).collect();
    out.push_str(&format!(" The nearest lines in the file are:\n{}", shown.join("\n")));
    // The first line that differs even ignoring indentation (indentation alone is matched by by_lines).
    let differs = wanted.iter().enumerate().find(|(j, w)| file.get(at + j).is_none_or(|f| f.trim() != w.trim()));
    if let Some((j, w)) = differs {
        let theirs = file.get(at + j).map_or("(end of file)".to_string(), |f| format!("{}\t{f}", at + j + 1));
        out.push_str(&format!(
            "\nThe first difference is line {} of old_string.\n  you sent: {w}\n  the file: {theirs}",
            j + 1
        ));
    }
    out.push_str("\nCopy old_string exactly from the lines above.");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_match() {
        let a = apply("let x = 1;\n", "x = 1", "x = 2", false).unwrap();
        assert_eq!(a.text, "let x = 2;\n");
        assert!(a.note.is_none());
    }

    #[test]
    fn over_escaped_quotes() {
        let a = apply("say(\"hi\");\n", r#"say(\"hi\")"#, r#"say(\"bye\")"#, false).unwrap();
        assert_eq!(a.text, "say(\"bye\");\n");
        assert!(a.note.is_some());
    }

    #[test]
    fn real_escapes_still_match_exactly() {
        let src = r#"let s = "a\"b";"#;
        let a = apply(src, r#""a\"b""#, r#""c""#, false).unwrap();
        assert_eq!(a.text, r#"let s = "c";"#);
        assert!(a.note.is_none());
    }

    #[test]
    fn curly_quotes() {
        let a = apply("x = \"a\";", "x = \u{201C}a\u{201D};", "x = \u{201C}b\u{201D};", false).unwrap();
        assert_eq!(a.text, "x = \"b\";");
    }

    #[test]
    fn wrong_indentation_is_fixed_up() {
        let file = "fn f() {\n        let a = 1;\n        let b = 2;\n}\n";
        let a = apply(file, "let a = 1;\nlet b = 2;", "let a = 10;\nif a > 0 {\n    let b = 2;\n}", false).unwrap();
        assert_eq!(a.text, "fn f() {\n        let a = 10;\n        if a > 0 {\n            let b = 2;\n        }\n}\n");
        assert!(a.note.is_some());
    }

    #[test]
    fn trailing_spaces_in_file() {
        let a = apply("a  \nb\n", "a\nb", "c", false).unwrap();
        assert_eq!(a.text, "c\n");
    }

    #[test]
    fn ambiguous_is_an_error() {
        assert!(apply("x\nx\n", "x", "y", false).unwrap_err().contains("2 times"));
        assert_eq!(apply("x\nx\n", "x", "y", true).unwrap().text, "y\ny\n");
    }

    #[test]
    fn not_found_points_at_the_nearest_lines() {
        let file = "fn main() {\n    let total = 1;\n    println!(\"{total}\");\n}\n";
        let err = apply(file, "let total = 1;\nprintln!(\"{totl}\");", "x", false).unwrap_err();
        assert!(err.contains("2\t    let total = 1;"), "{err}");
    }

    #[test]
    fn not_found_names_the_first_difference() {
        let file = "fn a() {\n    one();\n}\n\nfn b() {\n    let total = 1;\n    let count = 2;\n    report(total);\n}\n";
        let err = apply(file, "fn b() {\n    let total = 1;\n    let cnt = 2;\n    report(total);\n}", "x", false).unwrap_err();
        assert!(err.contains("5\tfn b() {"), "{err}");
        assert!(err.contains("line 3 of old_string") && err.contains("you sent:     let cnt = 2;"), "{err}");
        assert!(err.contains("the file: 7\t    let count = 2;"), "{err}");
        assert!(!err.contains("Only"), "{err}");
    }

    #[test]
    fn closing_braces_dont_pull_it_elsewhere() {
        // old_string has an extra line near its start; the rest still points at fn b, not at the last "}".
        let mut file = String::from("fn b() {\n    let total = 1;\n    report(total);\n    finish(total);\n}\n");
        file.push_str(&"}\n}\n}\n".repeat(20));
        let err = apply(&file, "fn b() {\n    // new comment\n    let total = 1;\n    report(total);\n    finish(total);\n}", "x", false)
            .unwrap_err();
        assert!(err.contains("1\tfn b() {"), "{err}");
        assert!(err.contains("line 2 of old_string"), "{err}");
    }

    #[test]
    fn a_stale_old_string_says_to_read_again() {
        let file = "fn a() {\n    first_thing();\n}\n";
        let err = apply(file, "fn a() {\n    other_thing();\n    third_thing();\n    fourth_thing();\n}", "x", false).unwrap_err();
        assert!(err.contains("Only 1 of its 4 lines"), "{err}");
    }

    #[test]
    fn not_found_anywhere() {
        let err = apply("a\nb\n", "zzz", "y", false).unwrap_err();
        assert!(err.contains("No line of it appears"), "{err}");
    }
}
