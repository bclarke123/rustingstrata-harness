//! The tools the model can call: their definitions (`specs`) and implementations (`run`).

use crate::Res;
use crate::agent::Ev;
use crate::edit;
use serde_json::{Value, json};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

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
}

pub fn specs() -> Value {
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
        "description": "Several edits to this file, applied in order. Use instead of old_string and new_string."
    });
    let f = |name: &str, desc: &str, props: Value, required: &[&str]| {
        json!({"type": "function", "function": {
            "name": name, "description": desc,
            "parameters": {"type": "object", "properties": props, "required": required}
        }})
    };
    json!([
        f("run_shell",
          "Run a Windows PowerShell 5.1 command in the working directory and return its output and exit code. \
           The user approves each command. PowerShell is not bash: there is no && or || (use `a; if ($?) { b }`), \
           no < or << (pipe with Get-Content), and environment variables are $env:NAME. Put literal text in \
           single quotes. To create or change files, use write_file and edit_file rather than shell commands.",
          json!({"command": {"type": "string"},
                 "timeout_secs": {"type": "integer", "description": "Default 120, at most 600."}}),
          &["command"]),
        f("read_file",
          "Read a text file. Lines come back numbered from 1.",
          json!({"path": {"type": "string"},
                 "offset": {"type": "integer", "description": "First line to read, from 1."},
                 "limit": {"type": "integer", "description": "Most lines to return. Default 2000."}}),
          &["path"]),
        f("write_file",
          "Create a file, or overwrite one, with the given content. Parent folders are created. To change an \
           existing file use edit_file instead.",
          json!({"path": {"type": "string"}, "content": {"type": "string"},
                 "force": {"type": "boolean",
                           "description": format!("Needed to overwrite an existing file of more than {BIG_FILE_LINES} lines.")}}),
          &["path", "content"]),
        f("edit_file",
          "Replace old_string with new_string in a file. old_string must match exactly, including whitespace, \
           and occur exactly once unless replace_all is true. For several changes to one file, pass an edits \
           array instead: the edits apply in order, and nothing is written unless every one matches.",
          json!({"path": {"type": "string"}, "old_string": {"type": "string"},
                 "new_string": {"type": "string"}, "replace_all": {"type": "boolean"},
                 "edits": edits_prop}),
          &["path"]),
        f("list_dir",
          "List a folder's entries. Folders end with /.",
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
          "Show a folder tree with file sizes. Skips .git, target and node_modules unless hide is given.",
          json!({"path": {"type": "string", "description": "Default: the working directory."},
                 "depth": {"type": "integer", "description": "Default 4."},
                 "hide": {"type": "array", "items": {"type": "string"},
                          "description": "Folder or file names to leave out."}}),
          &[]),
        f("todo_add",
          "Add one or more TODO items to the task list. Use this to break down large tasks into smaller pieces. \
           Each item gets a unique auto-generated ID. The list is persisted in TODO.json in the working directory.",
          json!({"items": {"type": "array",
                           "items": {"type": "object",
                                     "properties": {
                                         "title": {"type": "string", "description": "Description of the task."}
                                     },
                                     "required": ["title"]
                                    },
                           "description": "One or more items to add."}}),
          &[]),
        f("todo_list",
          "Show the current TODO list with checkboxes: [ ] for pending, [x] for done.",
          json!({}),
          &[]),
        f("todo_complete",
          "Mark one or more TODO items as complete. Use the IDs shown by todo_list.",
          json!({"ids": {"type": "array",
                         "items": {"type": "integer"},
                         "description": "IDs of items to mark complete."}}),
          &[]),
        f("todo_remove",
          "Remove one or more TODO items permanently. Use the IDs shown by todo_list.",
          json!({"ids": {"type": "array",
                         "items": {"type": "integer"},
                         "description": "IDs of items to remove."}}),
          &[]),
    ])
}

pub fn run(cwd: &Path, call: &ToolCall, ui: &dyn Ui) -> Res<String> {
    let raw = if call.args.trim().is_empty() { "{}" } else { &call.args };
    let mut args: Value = serde_json::from_str(raw).map_err(|e| format!("arguments are not valid JSON: {e}"))?;
    if !args.is_object() {
        return Err(format!("arguments must be a JSON object, not {raw}").into());
    }
    normalize_path(&mut args);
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
            let out = run_shell(cwd, &cmd, Duration::from_secs(secs))?;
            ui.show(Ev::ToolOutput(preview(&out, 15)));
            Ok(out)
        }
        "read_file" => {
            let path = resolve(cwd, &s("path")?);
            let offset = args["offset"].as_u64().unwrap_or(1).max(1) as usize;
            let limit = args["limit"].as_u64().unwrap_or(2000) as usize;
            let text = String::from_utf8_lossy(&std::fs::read(&path)?).into_owned();
            let total = text.lines().count();
            ui.show(Ev::Notice(format!("read {} ({total} lines)", path.display())));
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
                        path.display()
                    )
                    .into());
                }
            }
            let verb = if existing.is_some() { "overwrite" } else { "create" };
            ui.show(Ev::ToolCall(format!("{verb} {} ({} lines)", path.display(), content.lines().count())));
            if let Some(no) = ui.approve() {
                return Ok(no);
            }
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&path, content)?;
            Ok(format!("wrote {}", path.display()))
        }
        "edit_file" => {
            let path = resolve(cwd, &s("path")?);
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
            for (i, (old, new, all)) in edits.iter().enumerate() {
                let a = edit::apply(&text, &old.replace("\r\n", "\n"), &new.replace("\r\n", "\n"), *all)
                    .map_err(|e| format!("{}{e}", at(i)))?;
                if let Some(note) = a.note {
                    notes.push(format!("{}{note}", at(i)));
                }
                text = a.text;
                total += a.count;
            }
            if crlf {
                text = text.replace('\n', "\r\n");
            }

            let count = if edits.len() == 1 { String::new() } else { format!(" ({} edits)", edits.len()) };
            ui.show(Ev::ToolCall(format!("edit {}{count}", path.display())));
            for (old, new, _) in &edits {
                ui.show(Ev::Diff { old: old.clone(), new: new.clone() });
            }
            if let Some(no) = ui.approve() {
                return Ok(no);
            }
            std::fs::write(&path, text)?;
            let mut msg = format!("edited {} ({total} replacement{})", path.display(), if total == 1 { "" } else { "s" });
            for note in notes {
                ui.show(Ev::Notice(note.clone()));
                msg.push_str(&format!("\nnote: {note}"));
            }
            Ok(msg)
        }
        "list_dir" => {
            let path = path_arg("path");
            ui.show(Ev::Notice(format!("list {}", path.display())));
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
            ui.show(Ev::Notice(format!("tree {}", path.display())));
            let mut out = format!("{}/\n", path.display());
            let mut count = 0;
            tree(&path, "", depth, &hide, &mut out, &mut count)?;
            Ok(out)
        }
        "todo_add" | "todo_list" | "todo_complete" | "todo_remove" => {
            let todo_path = resolve(cwd, "TODO.json");
            let mut items: Vec<Value> = match std::fs::read_to_string(&todo_path) {
                Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
                Err(_) => Vec::new(),
            };
            let next_id = items.iter().filter_map(|v| v["id"].as_u64()).max().unwrap_or(0) + 1;
            match call.name.as_str() {
                "todo_add" => {
                    let new_items: Vec<Value> = match args["items"].as_array() {
                        Some(a) => a.clone(),
                        None => vec![json!({"title": ""})],
                    };
                    let mut all: Vec<String> = Vec::new();
                    for item in &new_items {
                        let title = item["title"].as_str().unwrap_or("").to_string();
                        if title.is_empty() {
                            return Err("each item must have a non-empty 'title'".into());
                        }
                        let id = next_id + all.len() as u64;
                        all.push(format!("- [ ] {title} (id: {id})"));
                        items.push(json!({"id": id, "title": title, "done": false}));
                    }
                    std::fs::write(&todo_path, serde_json::to_string_pretty(&items).unwrap())?;
                    ui.show(Ev::Todo(all.join("\n")));
                    Ok(format!("Added {} item(s).\n{}", new_items.len(), all.join("\n")))
                }
                "todo_list" => {
                    let lines: Vec<String> = items.iter().map(|v| {
                        let id = v["id"].as_u64().unwrap_or(0);
                        let title = v["title"].as_str().unwrap_or("");
                        let mark = if v["done"].as_bool().unwrap_or(false) { "x" } else { " " };
                        format!("- [{mark}] {title} (id: {id})")
                    }).collect();
                    let text = if lines.is_empty() { "No TODO items yet.".to_string() } else { lines.join("\n") };
                    ui.show(Ev::Todo(text.clone()));
                    Ok(text)
                }
                "todo_complete" => {
                    let ids: Vec<u64> = match args["ids"].as_array() {
                        Some(a) => a.iter().filter_map(|v| v.as_u64()).collect(),
                        None => return Err("'ids' must be an array of integers".into()),
                    };
                    if ids.is_empty() {
                        return Err("'ids' must not be empty".into());
                    }
                    let mut updated = 0u64;
                    for item in &mut items {
                        if ids.contains(&item["id"].as_u64().unwrap_or(0)) {
                            item["done"] = json!(true);
                            updated += 1;
                        }
                    }
                    std::fs::write(&todo_path, serde_json::to_string_pretty(&items).unwrap())?;
                    ui.show(Ev::Todo(format!("Marked {updated} item(s) as complete.")));
                    Ok(format!("Marked {updated} item(s) as complete."))
                }
                "todo_remove" => {
                    let ids: Vec<u64> = match args["ids"].as_array() {
                        Some(a) => a.iter().filter_map(|v| v.as_u64()).collect(),
                        None => return Err("'ids' must be an array of integers".into()),
                    };
                    if ids.is_empty() {
                        return Err("'ids' must not be empty".into());
                    }
                    let before = items.len();
                    items.retain(|v| !ids.contains(&v["id"].as_u64().unwrap_or(0)));
                    let removed = before - items.len();
                    std::fs::write(&todo_path, serde_json::to_string_pretty(&items).unwrap())?;
                    ui.show(Ev::Todo(format!("Removed {removed} item(s).")));
                    Ok(format!("Removed {removed} item(s)."))
                }
                _ => unreachable!(),
            }
        }
        other => Err(format!("unknown tool '{other}'").into()),
    }
}

/// Models trained on other agents' tools often name the path file_path or similar, or put it inside each item
/// of edit_file's edits. Moves the first such value to `path`.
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

/// Mistakes PowerShell reports in its own words, and what to do instead.
const SHELL_HINTS: &[(&str, &str)] = &[
    ("is not a valid statement separator", "PowerShell 5.1 has no && or ||. Use `a; b`, or `a; if ($?) { b }` to run b only if a worked."),
    ("The '<' operator is reserved", "PowerShell has no < redirection or << here-documents. Pipe with `Get-Content f | cmd`, or write text with write_file."),
    ("is not recognized as the name of a cmdlet", "No such command in PowerShell 5.1. Equivalents: grep → the grep tool or Select-String; touch → New-Item; rm -rf → Remove-Item -Recurse -Force; which → Get-Command; export X=1 → $env:X = '1'."),
    ("Missing argument in parameter list", "Check the quoting: use single quotes for literal text, and double quotes only where $variables should expand."),
];

pub fn run_shell(cwd: &Path, cmd: &str, timeout: Duration) -> Res<String> {
    // PowerShell 5.1 writes the OEM code page to a pipe unless told otherwise, and progress bars as noise on stderr.
    let script = format!("[Console]::OutputEncoding = [Text.Encoding]::UTF8; $ProgressPreference = 'SilentlyContinue'\n{cmd}");
    // -EncodedCommand passes the script as base64 UTF-16. With -Command, Windows' command-line parsing
    // strips or mangles the script's double quotes before PowerShell sees them.
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64(&utf16);
    if encoded.len() > 30_000 {
        return Err("the command is too long for one shell call; write a script with write_file and run that".into());
    }
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &encoded])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let drain = |mut r: Box<dyn Read + Send>| {
        thread::spawn(move || {
            let mut b = Vec::new();
            r.read_to_end(&mut b).ok();
            b
        })
    };
    let out = drain(Box::new(child.stdout.take().unwrap()));
    let err = drain(Box::new(child.stderr.take().unwrap()));

    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if start.elapsed() > timeout {
            // Kill the whole tree: PowerShell's own children would otherwise keep running.
            let _ = Command::new("taskkill").args(["/T", "/F", "/PID", &child.id().to_string()]).output();
            child.kill().ok();
            child.wait().ok();
            break None;
        }
        thread::sleep(Duration::from_millis(50));
    };
    let Some(status) = status else {
        return Ok(format!("timed out after {}s and was stopped", timeout.as_secs()));
    };
    let mut text = String::from_utf8_lossy(&out.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err.join().unwrap_or_default()).into_owned();
    if !stderr.trim().is_empty() {
        text.push_str("\n[stderr]\n");
        text.push_str(&stderr);
    }
    for (needle, hint) in SHELL_HINTS {
        if text.contains(needle) {
            text.push_str(&format!("\n[hint] {hint}"));
        }
    }
    text.push_str(&format!("\n[exit code {}]", status.code().unwrap_or(-1)));
    Ok(text)
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = |i: usize| *chunk.get(i).unwrap_or(&0) as u32;
        let n = b(0) << 16 | b(1) << 8 | b(2);
        for i in 0..4 {
            out.push(if i <= chunk.len() { TABLE[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    out
}

fn resolve(cwd: &Path, p: &str) -> PathBuf {
    let p = PathBuf::from(p);
    if p.is_absolute() { p } else { cwd.join(p) }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Approves everything and shows nothing.
    struct Yes;
    impl Ui for Yes {
        fn show(&self, _: Ev) {}
        fn approve(&self) -> Option<String> {
            None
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
        let result = run(&dir, &call, &Yes);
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
        let result = run(&dir, &call, &Yes);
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
    fn missing_path_names_what_was_sent() {
        let (r, after) = raw_edit("nopath", json!({"target": "f.txt", "old_string": "a", "new_string": "x"}));
        let err = r.unwrap_err().to_string();
        assert!(err.contains("missing string argument 'path'") && err.contains("new_string, old_string, target"), "{err}");
        assert_eq!(after, "a b c");
    }

    #[test]
    fn base64_matches_known_values() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn crlf_file_keeps_crlf() {
        let (r, after) = edit("crlf", "a\r\nb\r\nc\r\n", json!({"old_string": "a\nb", "new_string": "x\ny"}));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(after, "x\r\ny\r\nc\r\n");
    }

    #[test]
    fn shell_keeps_double_quotes() {
        let out = run_shell(&std::env::temp_dir(), r#"Write-Output 'say "hi" now'"#, Duration::from_secs(60)).unwrap();
        assert!(out.contains(r#"say "hi" now"#), "{out}");
    }

    #[test]
    fn shell_hints_at_double_ampersand() {
        let out = run_shell(&std::env::temp_dir(), "echo a && echo b", Duration::from_secs(60)).unwrap();
        assert!(out.contains("[hint] PowerShell 5.1 has no &&"), "{out}");
    }

    #[test]
    fn grep_finds_lines() {
        let dir = std::env::temp_dir().join(format!("harness-test-{}-grep", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn one() {}\nfn Two() {}\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "two\n").unwrap();
        let call = |args: Value| {
            run(&dir, &ToolCall { id: "1".into(), name: "grep".into(), args: args.to_string() }, &Yes).unwrap()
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
    fn todo_add_list_complete_remove() {
        let dir = std::env::temp_dir().join(format!("harness-test-{}-todo", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let call = |name: &str, args: Value| {
            run(&dir, &ToolCall { id: "1".into(), name: name.into(), args: args.to_string() }, &Yes).unwrap()
        };
        // Start with an empty list
        let out = call("todo_list", json!({}));
        assert_eq!(out, "No TODO items yet.");
        // Add items
        let out = call("todo_add", json!({"items": [{"title": "fix the build"}, {"title": "write tests"}]}));
        assert!(out.contains("Added 2 item(s)"));
        assert!(out.contains("fix the build") && out.contains("write tests"));
        // List them
        let out = call("todo_list", json!({}));
        assert!(out.contains("[ ] fix the build") && out.contains("[ ] write tests"));
        // Complete item 1
        let out = call("todo_complete", json!({"ids": [1]}));
        assert!(out.contains("1 item(s) as complete"));
        let out = call("todo_list", json!({}));
        assert!(out.contains("[x] fix the build") && out.contains("[ ] write tests"));
        // Remove item 2
        let out = call("todo_remove", json!({"ids": [2]}));
        assert!(out.contains("1 item(s)"));
        let out = call("todo_list", json!({}));
        assert!(out.contains("[x] fix the build") && !out.contains("write tests"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
