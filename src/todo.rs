//! The todo tool: a short plan the model keeps for a multi-step task. The plan lives in memory for the session
//! (nothing is written to the project), and while it has open steps the harness repeats it to the model every few
//! tool rounds, so a small model doesn't lose its place in a long task.

use serde_json::Value;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Status {
    Pending,
    Active,
    Done,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Item {
    pub text: String,
    pub status: Status,
}

/// The todo tool's arguments: the whole plan, which replaces the previous one.
pub fn parse(args: &Value) -> Result<Vec<Item>, String> {
    let items = args["items"]
        .as_array()
        .ok_or(r#"todo needs an items array, like [{"text": "...", "status": "active"}]"#)?;
    items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            // A bare string, or text under a name another agent's todo tool uses.
            let text = it.as_str().or_else(|| it["text"].as_str()).or_else(|| it["title"].as_str()).or_else(|| it["content"].as_str());
            let text = text.map(str::trim).filter(|t| !t.is_empty()).ok_or(format!("step {}: missing text", i + 1))?;
            let status = match it["status"].as_str().unwrap_or("pending") {
                "pending" | "todo" | "not_started" => Status::Pending,
                "active" | "in_progress" | "current" | "doing" => Status::Active,
                "done" | "completed" | "complete" => Status::Done,
                other => return Err(format!("step {}: status must be pending, active or done, not '{other}'", i + 1)),
            };
            Ok(Item { text: text.to_string(), status })
        })
        .collect()
}

/// One line per step: `[x]` done, `[>]` active, `[ ]` pending.
pub fn render(items: &[Item]) -> String {
    let line = |it: &Item| {
        let mark = match it.status {
            Status::Pending => "[ ]",
            Status::Active => "[>]",
            Status::Done => "[x]",
        };
        format!("{mark} {}", it.text)
    };
    items.iter().map(line).collect::<Vec<_>>().join("\n")
}

/// What the model is shown every few tool rounds while the plan has open steps.
pub fn reminder(items: &[Item]) -> Option<String> {
    let current = items
        .iter()
        .find(|it| it.status == Status::Active)
        .or_else(|| items.iter().find(|it| it.status == Status::Pending))?;
    Some(format!(
        "[harness] Your plan:\n{}\n\nCurrent step: {}\nWhen it is done, call todo with it marked done and the next step active.",
        render(items),
        current.text
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_statuses_and_synonyms() {
        let items = parse(&json!({"items": [
            {"text": "read code", "status": "completed"},
            {"text": "edit", "status": "in_progress"},
            "test",
        ]}))
        .unwrap();
        assert_eq!(render(&items), "[x] read code\n[>] edit\n[ ] test");
    }

    #[test]
    fn bad_input_names_the_step() {
        let err = parse(&json!({"items": [{"text": "a"}, {"text": "b", "status": "maybe"}]})).unwrap_err();
        assert!(err.starts_with("step 2: status must be"), "{err}");
        assert!(parse(&json!({"items": [{"status": "done"}]})).unwrap_err().contains("step 1: missing text"));
        assert!(parse(&json!({})).is_err());
    }

    #[test]
    fn reminder_points_at_the_active_or_next_step() {
        let items = parse(&json!({"items": [{"text": "a", "status": "done"}, {"text": "b"}, {"text": "c"}]})).unwrap();
        assert!(reminder(&items).unwrap().contains("Current step: b"));
        let done = parse(&json!({"items": [{"text": "a", "status": "done"}]})).unwrap();
        assert_eq!(reminder(&done), None);
    }
}
