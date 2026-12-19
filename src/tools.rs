//! The tools the model can call: their definitions (`specs`) and implementations (`run`).

use crate::Res;
use crate::agent::{Ev, ToAgent};
use crate::edit;
use crate::shell::Shell;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Longest tool result sent back to the model, in bytes.
const MAX_RESULT: usize = 30_000;
/// Folders that find_files and tree skip unless asked.
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules"];
/// write_file refuses to overwrite a file longer than this unless `force` is set.
const BIG_FILE_LINES: usize = 300;

#[derive(Default, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: String,
}

/// What a tool needs from the agent: a way to show progress and to ask the user.
pub trait Ui {
    fn show(&self, ev: Ev);
    /// `None` means go ahead; `Some(text)` is the refusal to send back to the model.
    fn approve(&self) -> Option<String>;
    /// Send a message to the agent thread. Returns `Err` if the channel is dead.
    fn send_to_agent(&self, msg: ToAgent) -> Result<(), String>;
}

pub fn specs(shell: &Shell) -> Value {
    let edits_prop = json!({
        "type": "array",
        "items": {
            "type": "object",
            "properties": {
                "old_string": {"type": "string"},
                "new_string": {"type": "string"},
                "replace_all": {"type": "boolean"}
            },
            "required": ["old_string", "new_string"]
        },
        "description": "Several edits to the file named by path, applied in order. Use instead of old_string and \
                        new_string; path is still required, beside edits."
    });
    let f = |name: &str, desc: &str, props: Value, required: &[&str]| {
        json!({"type": "function", "function": {
            "name": name, "description": desc,
            "parameters": {"type": "object", "properties": props, "required": required}
        }})
    };
    json!([
        f("run_shell",
          shell.tool_description(),
          json!({"command": {"type": "string"},
                 "timeout_secs": {"type": "integer", "description": "Default 120, at most 600."}}),
          &["command"]),
        f("read_file",
          "Read a text file. Paths are relative to the working directory. Lines come back numbered from 1.",
          json!({"path": {"type": "string"},
                 "offset": {"type": "integer", "description": "First line to read, from 1."},
                 "limit": {"type": "integer", "description": "Most lines to return. Default 2000."}}),
          &["path"]),
        f("write_file",
          "Create a file, or overwrite one, with the given content. Parent folders are created. Paths are relative to the working directory. To change an existing file use edit_file instead.",
          json!({"path": {"type": "string"}, "content": {"type": "string"},
                 "force": {"type": "boolean",
                           "description": format!("Needed to overwrite an existing file of more than {BIG_FILE_LINES} lines.")}}),
          &["path", "content"]),
        f("edit_file",
          "Replace old_string with new_string in a file. Paths are relative to the working directory. old_string must match exactly, including whitespace, and occur exactly once unless replace_all is true. For several changes to one file, pass an edits array instead: the edits apply in order, and nothing is written unless every one matches.",
          json!({"path": {"type": "string"}, "old_string": {"type": "string"},
                 "new_string": {"type": "string"}, "replace_all": {"type": "boolean"},
                 "edits": edits_prop}),
          &["path"]),
        f("list_dir",
          "List a folder's entries. Paths are relative to the working directory. Folders end with /.",
          json!({"path": {"type": "string", "description": "Default: the working directory."}}),
          &[]),
        f("find_files",
          "Find files whose path relative to the working directory matches a glob, such as \"**/*.rs\" or \
           \"src/*.toml\". Skips .git, target and node_modules.",
          json!({"pattern": {"type": "string"},
                 "max_results": {"type": "integer", "description": "Default 100."}}),
          &["pattern"]),
        f("grep",
          "Search file contents for plain text (not a regular expression) and return matching lines as \
           path:line: text. Skips .git, target, node_modules and binary files.",
          json!({"pattern": {"type": "string", "description": "Text to look for, matched literally."},
                 "glob": {"type": "string", "description": "Only search files whose path matches, e.g. \"src/**/*.rs\"."},
                 "ignore_case": {"type": "boolean"},
                 "max_results": {"type": "integer", "description": "Default 100."}}),
          &["pattern"]),
        f("tree",
          "Show a folder tree with file sizes. Paths are relative to the working directory. Skips .git, target and node_modules unless hide is given.",
          json!({"path": {"type": "string", "description": "Default: the working directory."},
                 "depth": {"type": "integer", "description": "Default 4."},
                 "hide": {"type": "array", "items": {"type": "string"},
                          "description": "Folder or file names to leave out."}}),
          &[]),
        f("todo",
          "Write your plan for a task with several steps: the whole list each time, replacing the previous one. \
           Mark the step you are working on active and finished steps done. The harness shows you the plan \
           before each reply.",
          json!({"items": {"type": "array",
                           "items": {"type": "object",
                                     "properties": {"text": {"type": "string"},
                                                    "status": {"type": "string", "enum": ["pending", "active", "done"]}},
                                     "required": ["text", "status"]}}}),
          &["items"]),
        f("subagent",
          "Spawn, send to, check, or kill a subagent. Use command \"spawn\" to create one (with \"task\"); \
           \"send\" to send it a message (with \"id\" and \"message\"); \"status\" to check if it is still running \
           (with \"id\"); \"kill\" to terminate it (with \"id\").",
          json!({"command": {"type": "string", "enum": ["spawn", "send", "status", "kill"],
                             "description": "Action: spawn, send, status, or kill."},
                 "id": {"type": "string", "description": "The subagent id (required for send/status/kill)."},
                 "task": {"type": "string", "description": "The task for a new subagent (required for spawn)."},
                 "message": {"type": "string", "description": "The message to send (required for send)."}}),
          &[]),
        f("web_fetch",
          "Fetch a URL and return its text content. Strips HTML tags for readability. Use for reading \
           documentation, articles, or any web page.",
          json!({"url": {"type": "string", "description": "The URL to fetch."},
                 "max_length": {"type": "integer", "description": "Maximum characters to return. Default 30000."}}),
          &["url"]),
        f("memory_read",
          "Read the project memory file (.harness/memory.md) and the global memory file (~/.harness/memory.md). \
           These contain project context, coding conventions, and other details you should remember.",
          json!({}),
          &[]),
        f("memory_write",
          "Write to the project memory file (.harness/memory.md). Use this to record project details, \
           decisions, patterns, and anything you will need to look up again. The global memory file \
           (~/.harness/memory.md) is for personal preferences and global rules.",
          json!({"content": {"type": "string", "description": "The full content to write to the memory file."}}),
          &["content"]),
    ])
}

/// A tool call's arguments as a JSON object. Unreadable arguments usually mean the call itself was malformed,
/// often a very long one, so the error says to try again smaller rather than only "invalid JSON".
pub fn parse_args(raw: &str) -> Res<Value> {
    let raw = if raw.trim().is_empty() { "{}" } else { raw };
    let args: Value = serde_json::from_str(raw).map_err(|e| {
        format!(
            "the arguments of this call could not be read ({e}); they arrived as {} characters: {}. The call was \
             probably malformed. Send it again, written carefully; if it was long, split it into smaller calls \
             (for edit_file, a few short edits instead of one large one).",
            raw.chars().count(),
            raw.chars().take(80).collect::<String>()
        )
    })?;
    if !args.is_object() {
        return Err(format!("arguments must be a JSON object, not {raw}").into());
    }
    Ok(args)
}

pub fn run(cwd: &Path, shell: &Shell, call: &ToolCall, ui: &dyn Ui) -> Res<String> {
    let mut args = parse_args(&call.args)?;
    normalize_path(&mut args);
    unwrap_json_strings(&mut args)?;
    let sent: Vec<&str> = args.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
    let sent = if sent.is_empty() { "none".to_string() } else { sent.join(", ") };
    let s = |k: &str| -> Res<String> {
        Ok(args[k]
            .as_str()
            .ok_or_else(|| format!("missing string argument '{k}' (the arguments you sent were: {sent})"))?
            .to_string())
    };
    let path_arg = |k: &str| -> PathBuf { resolve(cwd, args[k].as_str().unwrap_or(".")) };

    match call.name.as_str() {
        "run_shell" => {
            let cmd = s("command")?;
            let secs = args["timeout_secs"].as_u64().unwrap_or(120).clamp(1, 600);
            ui.show(Ev::ToolCall(format!("$ {cmd}")));
            if let Some(no) = ui.approve() {
                return Ok(no);
            }
            let out = shell.run(cwd, &cmd, Duration::from_secs(secs))?;
            ui.show(Ev::ToolOutput(preview(&out, 15)));
            Ok(out)
        }
        "read_file" => {
            let path = resolve(cwd, &s("path")?);
            let offset = args["offset"].as_u64().unwrap_or(1).max(1) as usize;
            let limit = args["limit"].as_u64().unwrap_or(2000) as usize;
            let text = String::from_utf8_lossy(&std::fs::read(&path)?).into_owned();
            let total = text.lines().count();
            ui.show(Ev::Notice(format!("read {} ({total} lines)", rel_path(cwd, &path))));
            let mut out: String = text
                .lines()
                .enumerate()
                .skip(offset - 1)
                .take(limit)
                .map(|(i, l)| format!("{}\t{l}\n", i + 1))
                .collect();
            if offset - 1 + limit < total {
                out.push_str(&format!("... ({total} lines in all; read on with offset)\n"));
            }
            Ok(out)
        }
        "write_file" => {
            let path = resolve(cwd, &s("path")?);
            let content = s("content")?;
            let old_text = std::fs::read_to_string(&path).ok();
            // An existing CRLF file stays CRLF.
            let content = match &old_text {
                Some(t) if t.contains("\r\n") => content.replace("\r\n", "\n").replace('\n', "\r\n"),
                _ => content,
            };
            let existing = old_text.map(|t| t.lines().count());
            if let Some(n) = existing {
                if n > BIG_FILE_LINES && !args["force"].as_bool().unwrap_or(false) {
                    return Err(format!(
                        "{} already has {n} lines. Change it with edit_file; set force only if a full rewrite is \
                         really needed.",
                        rel_path(cwd, &path)
                    )
                    .into());
                }
            }
            let verb = if existing.is_some() { "overwrite" } else { "create" };
            ui.show(Ev::ToolCall(format!("{verb} {} ({} lines)", rel_path(cwd, &path), content.lines().count())));
            if let Some(no) = ui.approve() {
                return Ok(no);
            }
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&path, content.trim_start_matches('\u{feff}'))?;
            Ok(format!("wrote {}", rel_path(cwd, &path)))
        }
        "edit_file" => {
            // Models often leave path out when they send an edits array. If exactly one file holds the
            // first old_string, that is the file they meant.
            let (path, guessed) = match args["path"].as_str() {
                Some(p) => (resolve(cwd, p), false),
                None => (resolve(cwd, &guess_edit_path(cwd, &args)?), true),
            };
            // A plain old_string/new_string call is a batch of one.
            let items = match args["edits"].as_array() {
                Some(a) => a.clone(),
                None => vec![args.clone()],
            };
            if items.is_empty() {
                return Err("edits is empty".into());
            }
            // Names the failing edit in errors, when there is more than one.
            let at = |i: usize| if items.len() == 1 { String::new() } else { format!("edit {} of {}: ", i + 1, items.len()) };

            let mut edits = Vec::new();
            for (i, e) in items.iter().enumerate() {
                let field = |k: &str| e[k].as_str().map(String::from).ok_or_else(|| format!("{}missing string '{k}'", at(i)));
                let (old, new) = (field("old_string")?, field("new_string")?);
                if old.is_empty() {
                    return Err(format!("{}old_string is empty", at(i)).into());
                }
                edits.push((old, new, e["replace_all"].as_bool().unwrap_or(false)));
            }

            // Apply each edit to the result of the previous one, and write only if all of them match.
            // Matching uses \n line endings; the file gets its own endings back when written.
            let raw = std::fs::read_to_string(&path)?;
            let crlf = raw.contains("\r\n");
            let mut text = raw.replace("\r\n", "\n");
            let mut total = 0;
            let mut notes = Vec::new();
            if guessed {
                notes.push(format!(
                    "path was missing, so this edited {}, the only file that contains old_string. Always send path.",
                    rel_path(cwd, &path)
                ));
            }
            for (i, (old, new, all)) in edits.iter().enumerate() {
                let a = edit::apply(&text, &old.replace("\r\n", "\n"), &new.replace("\r\n", "\n"), *all)
                    .map_err(|e| format!("{}{e}", at(i)))?;
                if let Some(note) = a.note {
                    notes.push(format!("{}{note}", at(i)));
                }
                text = a.text;
                total += a.count;
            }
            // PowerShell 5.1 and .NET write UTF-8 with a byte-order mark; source files shouldn't have one.
            if let Some(rest) = text.strip_prefix('\u{feff}') {
                text = rest.to_string();
                notes.push("removed a byte-order mark from the start of the file".into());
            }
            if crlf {
                text = text.replace('\n', "\r\n");
            }

            let count = if edits.len() == 1 { String::new() } else { format!(" ({} edits)", edits.len()) };
            ui.show(Ev::ToolCall(format!("edit {}{count}", rel_path(cwd, &path))));
            for (old, new, _) in &edits {
                ui.show(Ev::Diff { old: old.clone(), new: new.clone() });
            }
            if let Some(no) = ui.approve() {
                return Ok(no);
            }
            std::fs::write(&path, text)?;
            let mut msg = format!("edited {} ({total} replacement{})", rel_path(cwd, &path), if total == 1 { "" } else { "s" });
            for note in notes {
                ui.show(Ev::Notice(note.clone()));
                msg.push_str(&format!("\nnote: {note}"));
            }
            Ok(msg)
        }
        "list_dir" => {
            let path = path_arg("path");
            ui.show(Ev::Notice(format!("list {}", rel_path(cwd, &path))));
            let mut rows: Vec<String> = std::fs::read_dir(&path)?
                .flatten()
                .map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    match e.metadata() {
                        Ok(m) if m.is_dir() => format!("{name}/"),
                        Ok(m) => format!("{name}  ({} bytes)", m.len()),
                        Err(_) => name,
                    }
                })
                .collect();
            rows.sort();
            Ok(rows.join("\n"))
        }
        "find_files" => {
            let pattern = s("pattern")?;
            let max = args["max_results"].as_u64().unwrap_or(100) as usize;
            ui.show(Ev::Notice(format!("find {pattern}")));
            let matcher = globset::Glob::new(&pattern).map_err(|e| format!("bad glob: {e}"))?.compile_matcher();
            let mut found: Vec<String> = walkdir::WalkDir::new(cwd)
                .into_iter()
                .filter_entry(|e| !SKIP_DIRS.contains(&e.file_name().to_string_lossy().as_ref()))
                .flatten()
                .filter(|e| e.file_type().is_file())
                .filter_map(|e| e.path().strip_prefix(cwd).ok().map(|p| p.to_string_lossy().replace('\\', "/")))
                .filter(|p| matcher.is_match(p))
                .take(max + 1)
                .collect();
            found.sort();
            if found.len() > max {
                found.truncate(max);
                found.push(format!("... (more than {max} matches)"));
            }
            Ok(if found.is_empty() { "no matches".into() } else { found.join("\n") })
        }
        "grep" => {
            let pattern = s("pattern")?;
            if pattern.is_empty() {
                return Err("pattern is empty".into());
            }
            let ignore_case = args["ignore_case"].as_bool().unwrap_or(false);
            let max = args["max_results"].as_u64().unwrap_or(100) as usize;
            let glob = match args["glob"].as_str() {
                Some(g) => Some(globset::Glob::new(g).map_err(|e| format!("bad glob: {e}"))?.compile_matcher()),
                None => None,
            };
            ui.show(Ev::Notice(format!("grep {pattern}")));
            let fold = |s: &str| if ignore_case { s.to_lowercase() } else { s.to_string() };
            let needle = fold(&pattern);
            let mut hits = Vec::new();
            let files = walkdir::WalkDir::new(cwd)
                .into_iter()
                .filter_entry(|e| !SKIP_DIRS.contains(&e.file_name().to_string_lossy().as_ref()))
                .flatten()
                .filter(|e| e.file_type().is_file() && e.metadata().is_ok_and(|m| m.len() < 2_000_000));
            'files: for e in files {
                let rel = e.path().strip_prefix(cwd).unwrap_or(e.path()).to_string_lossy().replace('\\', "/");
                if glob.as_ref().is_some_and(|g| !g.is_match(&rel)) {
                    continue;
                }
                let Ok(bytes) = std::fs::read(e.path()) else { continue };
                if bytes.iter().take(8000).any(|&b| b == 0) {
                    continue; // binary
                }
                for (n, line) in String::from_utf8_lossy(&bytes).lines().enumerate() {
                    if fold(line).contains(&needle) {
                        let line: String = line.trim_end().chars().take(300).collect();
                        hits.push(format!("{rel}:{}: {line}", n + 1));
                        if hits.len() > max {
                            break 'files;
                        }
                    }
                }
            }
            if hits.len() > max {
                hits.truncate(max);
                hits.push(format!("... (more than {max} matches; narrow it with glob)"));
            }
            Ok(if hits.is_empty() { "no matches".into() } else { hits.join("\n") })
        }
        "tree" => {
            let path = path_arg("path");
            let depth = args["depth"].as_u64().unwrap_or(4) as usize;
            let hide: Vec<String> = match args["hide"].as_array() {
                Some(a) => a.iter().filter_map(|v| v.as_str()).map(String::from).collect(),
                None => SKIP_DIRS.iter().map(|s| s.to_string()).collect(),
            };
            ui.show(Ev::Notice(format!("tree {}", rel_path(cwd, &path))));
            let mut out = format!("{}/\n", rel_path(cwd, &path));
            let mut count = 0;
            tree(&path, "", depth, &hide, &mut out, &mut count)?;
            Ok(out)
        }
        "subagent" => {
            let command = args["command"].as_str().unwrap_or("spawn");
            match command {
                "spawn" => {
                    let task = s("task")?;
                    let id = format!("s{}", std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
                    ui.show(Ev::Notice(format!("spawning subagent {id} …")));
                    ui.send_to_agent(ToAgent::SubagentSpawn(id.clone(), task))?;
                    Ok(format!("Subagent {id} spawned. You can now send it messages with subagent_send, check its status with subagent_status, or kill it with subagent_kill."))
                }
                "send" => {
                    let id = s("id")?;
                    let message = s("message")?;
                    ui.show(Ev::Notice(format!("sending to subagent {id} …")));
                    ui.send_to_agent(ToAgent::SubagentSend(id.clone(), message))?;
                    Ok(format!("Message sent to subagent {id}"))
                }
                "status" => {
                    let id = s("id")?;
                    ui.send_to_agent(ToAgent::SubagentSend(id.clone(), "[status]".to_string()))?;
                    Ok(format!("Subagent {id} status: running (use subagent_kill to terminate)."))
                }
                "kill" => {
                    let id = s("id")?;
                    ui.show(Ev::Notice(format!("killing subagent {id} …")));
                    ui.send_to_agent(ToAgent::SubagentKill(id))?;
                    Ok("Subagent killed.".to_string())
                }
                other => Err(format!("unknown subagent command '{other}'").into()),
            }
        }
        "web_fetch" => {
            let url = s("url")?;
            let max_len = args["max_length"].as_u64().unwrap_or(30_000) as usize;
            ui.show(Ev::Notice(format!("fetching {url} …")));
            if let Some(no) = ui.approve() {
                return Ok(no);
            }
            let resp = ureq::get(&url)
                .call()
                .map_err(|e| format!("could not fetch {url}: {e}"))?;
            let status = resp.status();
            let body = resp.into_body().read_to_string()?;
            if status.as_u16() < 200 || status.as_u16() >= 300 {
                return Err(format!("{url} returned status {status}").into());
            }
            let text = strip_html(&body);
            let result = if text.len() > max_len {
                let tail = text.char_indices().nth(max_len).map(|(i, _)| i).unwrap_or(text.len());
                format!("{}\n\n… [truncated, {} more characters]", &text[..tail], text.len() - tail)
            } else {
                text
            };
            Ok(result)
        }
        "memory_read" => {
            let mut parts = Vec::new();
            let project = cwd.join(".harness").join("memory.md");
            if let Ok(text) = std::fs::read_to_string(&project) {
                parts.push(format!("## Project memory (.harness/memory.md)\n\n{text}"));
            }
            let global = home_dir().map(|h| h.join(".harness").join("memory.md"));
            if let Some(ref g) = global {
                if let Ok(text) = std::fs::read_to_string(g) {
                    parts.push(format!("## Global memory (~/.harness/memory.md)\n\n{text}"));
                }
            }
            if parts.is_empty() {
                Ok("No memory files found yet. Use memory_write to create one.".into())
            } else {
                Ok(parts.join("\n\n"))
            }
        }
        "memory_write" => {
            let content = s("content")?;
            let project = cwd.join(".harness").join("memory.md");
            ui.show(Ev::ToolCall(format!("write project memory ({} lines)", content.lines().count())));
            if let Some(no) = ui.approve() {
                return Ok(no);
            }
            if let Some(dir) = project.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&project, content.trim_start_matches('\u{feff}'))?;
            Ok("wrote .harness/memory.md".to_string())
        }
        other => Err(format!("unknown tool '{other}'").into()),
    }
}

/// Models trained on other agents' tools often name the path file_path or similar, or put it inside each item
/// of edit_file's edits. Moves the first such value to `path`.
const MISSING_PATH: &str = "edit_file needs path, the file to change. It goes beside edits, not inside them: \
     {\"path\": \"src/main.rs\", \"edits\": [...]}. Send the same call again with path added.";

/// For edit_file without path: the one file under cwd that contains the first old_string.
fn guess_edit_path(cwd: &Path, args: &Value) -> Result<String, String> {
    let first = args["edits"].as_array().and_then(|a| a.first()).unwrap_or(args);
    let old = first["old_string"].as_str().map(|s| s.replace("\r\n", "\n")).filter(|s| !s.trim().is_empty());
    let Some(old) = old else { return Err(MISSING_PATH.into()) };
    let mut found = Vec::new();
    let files = walkdir::WalkDir::new(cwd)
        .into_iter()
        .filter_entry(|e| !SKIP_DIRS.contains(&e.file_name().to_string_lossy().as_ref()))
        .flatten()
        .filter(|e| e.file_type().is_file() && e.metadata().is_ok_and(|m| m.len() < 2_000_000));
    for e in files {
        let Ok(text) = std::fs::read_to_string(e.path()) else { continue };
        if text.replace("\r\n", "\n").contains(&old) {
            found.push(e.path().strip_prefix(cwd).unwrap_or(e.path()).to_string_lossy().replace('\\', "/"));
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(format!("{MISSING_PATH} (No file here contains the first old_string as written.)")),
        _ => Err(format!("{MISSING_PATH} (These files all contain the first old_string: {}.)", found.join(", "))),
    }
}

/// Array arguments sometimes arrive as a string holding the JSON (the server passes on a value it couldn't
/// parse as a string). Parse them here, or say exactly where the JSON is broken.
pub fn unwrap_json_strings(args: &mut Value) -> Res<()> {
    for key in ["edits", "items"] {
        let Some(text) = args[key].as_str() else { continue };
        match serde_json::from_str::<Value>(text.trim()) {
            Ok(v) if v.is_array() => args[key] = v,
            Ok(_) => return Err(format!("{key} must be a JSON array, [...]").into()),
            Err(e) => {
                let near: String = text.lines().nth(e.line().saturating_sub(1)).unwrap_or("").chars().skip(e.column().saturating_sub(40)).take(80).collect();
                return Err(format!(
                    "{key} must be a JSON array, and the text sent for it is not valid JSON ({e}), near: {near}\n\
                     For edit_file, sending path, old_string and new_string (one edit per call) avoids this."
                )
                .into());
            }
        }
    }
    Ok(())
}

fn normalize_path(args: &mut Value) {
    if args.get("path").is_some() {
        return;
    }
    let alias = ["file_path", "filepath", "file", "filename"].iter().find_map(|k| args.get(*k).cloned());
    let from_edits = || {
        let first = args["edits"].as_array()?.first()?;
        first.get("path").or_else(|| first.get("file_path")).cloned()
    };
    if let Some(p) = alias.or_else(from_edits) {
        args["path"] = p;
    }
}

fn tree(dir: &Path, prefix: &str, depth: usize, hide: &[String], out: &mut String, count: &mut usize) -> Res<()> {
    if depth == 0 {
        return Ok(());
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)?
        .flatten()
        .filter(|e| !hide.contains(&e.file_name().to_string_lossy().into_owned()))
        .collect();
    entries.sort_by_key(|e| {
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        (!is_dir, e.file_name().to_string_lossy().to_lowercase())
    });
    for (i, e) in entries.iter().enumerate() {
        *count += 1;
        if *count > 2000 {
            out.push_str(&format!("{prefix}... (stopped at 2000 entries)\n"));
            return Ok(());
        }
        let last = i + 1 == entries.len();
        let branch = if last { "└── " } else { "├── " };
        let name = e.file_name().to_string_lossy().into_owned();
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            out.push_str(&format!("{prefix}{branch}{name}/\n"));
            let next = format!("{prefix}{}", if last { "    " } else { "│   " });
            tree(&e.path(), &next, depth - 1, hide, out, count)?;
        } else {
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            out.push_str(&format!("{prefix}{branch}{name}  ({})\n", human_size(size)));
        }
    }
    Ok(())
}

fn human_size(n: u64) -> String {
    match n {
        0..1_000 => format!("{n} B"),
        1_000..1_000_000 => format!("{:.1} kB", n as f64 / 1e3),
        _ => format!("{:.1} MB", n as f64 / 1e6),
    }
}

fn resolve(cwd: &Path, p: &str) -> PathBuf {
    let p = PathBuf::from(p);
    if p.is_absolute() {
        // Try to convert back to a relative path from cwd, then re-join.
        // This ensures the result is always an absolute path under cwd.
        if let Some(rel) = strip_rel(cwd, p.to_string_lossy().as_ref()) {
            return cwd.join(rel);
        }
        p
    } else {
        cwd.join(p)
    }
}

/// The user's home directory, for the global memory file at ~/.harness/memory.md.
fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .ok()
        .map(PathBuf::from)
        .or_else(|| std::env::var("USERPROFILE").ok().map(PathBuf::from))
}

/// Try to strip the cwd prefix from an absolute path, normalizing slashes first.
fn strip_rel(cwd: &Path, p: &str) -> Option<PathBuf> {
    // Normalize both to forward-slash strings for comparison.
    let cwd_s = cwd.to_string_lossy().replace('\\', "/");
    let p_s = p.replace('\\', "/");
    p_s.strip_prefix(&cwd_s).map(|rest| {
        let trimmed = rest.strip_prefix('/').unwrap_or(rest);
        PathBuf::from(trimmed)
    })
}

/// Format a path for display: relative to cwd with forward slashes.
fn rel_path(cwd: &Path, p: &Path) -> String {
    p.strip_prefix(cwd)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

/// The first `n` lines of a tool's output, for showing to the user.
fn preview(out: &str, n: usize) -> String {
    let lines: Vec<&str> = out.trim_end().lines().collect();
    let mut s = lines.iter().take(n).copied().collect::<Vec<_>>().join("\n");
    if lines.len() > n {
        s.push_str(&format!("\n... {} more lines", lines.len() - n));
    }
    s
}

/// Keeps the head and tail of an over-long tool result.
pub fn truncate(s: &str) -> String {
    if s.len() <= MAX_RESULT {
        return s.to_string();
    }
    let floor = |mut i: usize| {
        while !s.is_char_boundary(i) {
            i -= 1;
        }
        i
    };
    let head = floor(MAX_RESULT / 2);
    let tail = floor(s.len() - MAX_RESULT / 2);
    format!("{}\n\n... [{} bytes cut] ...\n\n{}", &s[..head], tail - head, &s[tail..])
}

/// Strip HTML tags from `html`, collapsing whitespace for readability.
fn strip_html(html: &str) -> String {
    let mut result = String::with_capacity(html.len());
    let mut chars = html.chars().peekable();
    let mut in_tag = false;
    let mut prev_newline = false;
    while let Some(c) = chars.next() {
        if !in_tag && c == '<' {
            // Start of a tag: skip until '>', then exit tag mode
            while let Some(&nc) = chars.peek() {
                chars.next();
                if nc == '>' {
                    in_tag = false;
                    break;
                }
            }
        } else if in_tag && c == '>' {
            in_tag = false;
        } else if !in_tag {
            match c {
                ' ' | '\t' | '\n' => {
                    if !prev_newline {
                        result.push(' ');
                        prev_newline = false;
                    }
                }
                _ => {
                    result.push(c);
                    prev_newline = c == '\n';
                }
            }
        }
        // else: inside a tag, skip everything
    }
    result.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_arguments_say_to_retry_smaller() {
        let err = parse_args("{").unwrap_err().to_string();
        assert!(err.contains("arrived as 1 characters: {"), "{err}");
        assert!(err.contains("split it into smaller calls"), "{err}");
        assert!(parse_args("").unwrap().as_object().unwrap().is_empty());
        assert!(parse_args("[1]").is_err());
    }

    fn test_shell() -> Shell {
        Shell::pick(None).unwrap()
    }

    /// Approves everything and shows nothing.
    struct Yes;
    impl Ui for Yes {
        fn show(&self, _: Ev) {}
        fn approve(&self) -> Option<String> {
            None
        }
        fn send_to_agent(&self, _msg: ToAgent) -> Result<(), String> {
            Err("not implemented in test".into())
        }
    }

    /// Writes `content` to a fresh file, runs edit_file with `args`, and returns the result and the file afterwards.
    fn edit(name: &str, content: &str, args: Value) -> (Res<String>, String) {
        let dir = std::env::temp_dir().join(format!("harness-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), content).unwrap();
        let mut args = args;
        args["path"] = json!("f.txt");
        let call = ToolCall { id: "1".into(), name: "edit_file".into(), args: args.to_string() };
        let result = run(&dir, &test_shell(), &call, &Yes);
        let after = std::fs::read_to_string(dir.join("f.txt")).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        (result, after)
    }

    /// Runs edit_file on a fresh f.txt with `args` exactly as given (no path added).
    fn raw_edit(name: &str, args: Value) -> (Res<String>, String) {
        let dir = std::env::temp_dir().join(format!("harness-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "a b c").unwrap();
        let call = ToolCall { id: "1".into(), name: "edit_file".into(), args: args.to_string() };
        let result = run(&dir, &test_shell(), &call, &Yes);
        let after = std::fs::read_to_string(dir.join("f.txt")).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        (result, after)
    }

    #[test]
    fn file_path_is_accepted_for_path() {
        let (r, after) = raw_edit("alias", json!({"file_path": "f.txt", "old_string": "b", "new_string": "B"}));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(after, "a B c");
    }

    #[test]
    fn path_inside_edits_is_accepted() {
        let edits = json!([{"path": "f.txt", "old_string": "a", "new_string": "x"}]);
        let (r, after) = raw_edit("inner", json!({"edits": edits}));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(after, "x b c");
    }

    #[test]
    fn edits_sent_as_a_string_are_parsed() {
        let edits = json!([{"old_string": "b", "new_string": "B"}]).to_string();
        let (r, after) = raw_edit("strung", json!({"path": "f.txt", "edits": edits}));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(after, "a B c");
        let (r, after) = raw_edit("badstr", json!({"path": "f.txt", "edits": "[{\"old_string\": \"b\", }]"}));
        let err = r.unwrap_err().to_string();
        assert!(err.contains("not valid JSON") && err.contains("near:"), "{err}");
        assert_eq!(after, "a b c");
    }

    #[test]
    fn missing_path_is_found_from_old_string() {
        let (r, after) = raw_edit("guess", json!({"edits": [{"old_string": "b", "new_string": "B"}]}));
        let msg = r.unwrap();
        assert!(msg.contains("path was missing, so this edited f.txt"), "{msg}");
        assert_eq!(after, "a B c");
    }

    #[test]
    fn missing_path_without_a_match_explains() {
        let (r, after) = raw_edit("nopath", json!({"edits": [{"old_string": "zzz", "new_string": "x"}]}));
        let err = r.unwrap_err().to_string();
        assert!(err.contains("It goes beside edits") && err.contains("No file here contains"), "{err}");
        assert_eq!(after, "a b c");
    }

    #[test]
    fn edit_removes_a_byte_order_mark() {
        let (r, after) = edit("bom", "\u{feff}fn main() {}\n", json!({"old_string": "main", "new_string": "start"}));
        assert!(r.unwrap().contains("byte-order mark"));
        assert_eq!(after, "fn start() {}\n");
    }

    #[test]
    fn crlf_file_keeps_crlf() {
        let (r, after) = edit("crlf", "a\r\nb\r\nc\r\n", json!({"old_string": "a\nb", "new_string": "x\ny"}));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(after, "x\r\ny\r\nc\r\n");
    }

    #[test]
    fn grep_finds_lines() {
        let dir = std::env::temp_dir().join(format!("harness-test-{}-grep", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn one() {}\nfn Two() {}\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "two\n").unwrap();
        let call = |args: Value| {
            run(&dir, &test_shell(), &ToolCall { id: "1".into(), name: "grep".into(), args: args.to_string() }, &Yes).unwrap()
        };
        assert_eq!(call(json!({"pattern": "two", "ignore_case": true, "glob": "src/*.rs"})), "src/a.rs:2: fn Two() {}");
        assert_eq!(call(json!({"pattern": "nothing"})), "no matches");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn single_edit() {
        let (r, after) = edit("single", "a b c", json!({"old_string": "b", "new_string": "B"}));
        assert!(r.is_ok());
        assert_eq!(after, "a B c");
    }

    #[test]
    fn batch_applies_in_order() {
        let edits = json!([{"old_string": "a", "new_string": "x"}, {"old_string": "x b", "new_string": "y"}]);
        let (r, after) = edit("order", "a b c", json!({"edits": edits}));
        assert!(r.is_ok());
        assert_eq!(after, "y c");
    }

    #[test]
    fn missing_new_string_is_an_error_and_writes_nothing() {
        let edits = json!([{"old_string": "a", "new_string": "x"}, {"old_string": "b"}]);
        let (r, after) = edit("missing", "a b c", json!({"edits": edits}));
        let err = r.unwrap_err().to_string();
        assert!(err.contains("edit 2 of 2") && err.contains("new_string"), "{err}");
        assert_eq!(after, "a b c");
    }

    #[test]
    fn empty_old_string_is_an_error() {
        let edits = json!([{"old_string": "", "new_string": "x"}]);
        let (r, after) = edit("empty", "a b c", json!({"edits": edits}));
        assert!(r.unwrap_err().to_string().contains("empty"));
        assert_eq!(after, "a b c");
    }

    #[test]
    fn errors_name_the_failing_edit() {
        let edits = json!([{"old_string": "a", "new_string": "x"}, {"old_string": "zzz", "new_string": "y"}]);
        let (r, after) = edit("notfound", "a b c", json!({"edits": edits}));
        assert!(r.unwrap_err().to_string().starts_with("edit 2 of 2: old_string not found"));
        assert_eq!(after, "a b c");
    }

    #[test]
    fn ambiguous_match_needs_replace_all() {
        let (r, _) = edit("ambiguous", "a a", json!({"old_string": "a", "new_string": "b"}));
        assert!(r.unwrap_err().to_string().contains("occurs 2 times"));
        let (r, after) = edit("all", "a a", json!({"old_string": "a", "new_string": "b", "replace_all": true}));
        assert!(r.is_ok());
        assert_eq!(after, "b b");
    }

    #[test]
    fn resolve_converts_absolute_path_to_relative() {
        let dir = std::env::temp_dir().join(format!("harness-test-{}-abs", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let abs = dir.join("f.txt");
        std::fs::write(&abs, "a b c").unwrap();
        let call = ToolCall { id: "1".into(), name: "edit_file".into(), args: json!({
            "path": abs.to_string_lossy().to_string(),
            "old_string": "b", "new_string": "B"
        }).to_string() };
        let result = run(&dir, &test_shell(), &call, &Yes);
        let after = std::fs::read_to_string(&abs).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(after, "a B c");
    }

    #[test]
    fn strip_html_removes_tags_and_collapses_whitespace() {
        assert_eq!(strip_html("<p>Hello <b>world</b></p>"), "Hello world");
        assert_eq!(strip_html("<div>\n  <p>line one</p>\n  <p>line two</p>\n</div>"), "line one   line two");
        assert_eq!(strip_html("<!-- comment -->text"), "text");
        assert_eq!(strip_html("<a href=\"url\">link</a>"), "link");
        assert_eq!(strip_html("no tags here"), "no tags here");
    }
}
