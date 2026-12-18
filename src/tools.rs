//! The tools the model can call: their definitions (`specs`) and implementations (`run`).

use crate::Res;
use crate::agent::Ev;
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
        "description": "Multiple edits to apply sequentially to the file. Prefer this over separate tool calls."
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
           The user approves each command.",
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
           and occur exactly once unless replace_all is true. You can make multiple edits in one call by passing \
           multiple {old_string, new_string} pairs in an `edits` array instead — this is much better for context \
           than separate tool calls. When using `edits`, the tool applies all edits sequentially (in order) to the \
           file content. `replace_all` applies to each edit individually. Always prefer batched edits to \
           separate calls.",
          json!({"path": {"type": "string"}, "old_string": {"type": "string"},
                 "new_string": {"type": "string"}, "replace_all": {"type": "boolean"},
                 "edits": edits_prop}),
          &["path", "edits"]),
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
        f("tree",
          "Show a folder tree with file sizes. Skips .git, target and node_modules unless hide is given.",
          json!({"path": {"type": "string", "description": "Default: the working directory."},
                 "depth": {"type": "integer", "description": "Default 4."},
                 "hide": {"type": "array", "items": {"type": "string"},
                          "description": "Folder or file names to leave out."}}),
          &[]),
    ])
}

pub fn run(cwd: &Path, call: &ToolCall, ui: &dyn Ui) -> Res<String> {
    let raw = if call.args.trim().is_empty() { "{}" } else { &call.args };
    let args: Value = serde_json::from_str(raw).map_err(|e| format!("arguments are not valid JSON: {e}"))?;
    let s = |k: &str| -> Res<String> {
        Ok(args[k].as_str().ok_or_else(|| format!("missing string argument '{k}'"))?.to_string())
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
            let existing = std::fs::read_to_string(&path).ok().map(|t| t.lines().count());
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
            let text = std::fs::read_to_string(&path)?;
            let edits_val = &args["edits"];

            // Support legacy single-edit (old_string/new_string) for backwards compat
            if edits_val.is_array() {
                let edits: Vec<(String, String, bool)> = edits_val
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| {
                        let old = e["old_string"].as_str().unwrap_or("").to_string();
                        let new = e["new_string"].as_str().unwrap_or("").to_string();
                        let all = e["replace_all"].as_bool().unwrap_or(false);
                        (old, new, all)
                    })
                    .collect();
                let mut total = 0usize;
                let mut result = text.clone();
                for (old, new, all) in &edits {
                    if old.is_empty() { continue; }
                    let n = result.matches(old).count();
                    if n == 0 {
                        return Err(format!("batch edit 1: old_string not found in the file; read the file and copy the text exactly").into());
                    }
                    if n > 1 && !all {
                        return Err(format!("batch edit: old_string occurs {} times; add surrounding lines or set replace_all", n).into());
                    }
                    result = result.replace(old, new);
                    total += n;
                }
                ui.show(Ev::ToolCall(format!("edit {} ({} edits)", path.display(), edits.len())));
                for (_i, (old, new, _all)) in edits.iter().enumerate() {
                    ui.show(Ev::Diff { old: old.clone(), new: new.clone() });
                }
                if let Some(no) = ui.approve() {
                    return Ok(no);
                }
                std::fs::write(&path, result)?;
                Ok(format!("edited {} ({} edits, {} replacement{})", path.display(), edits.len(), total, if total == 1 { "" } else { "s" }))
            } else {
                // Legacy single-edit mode
                let (old, new) = (s("old_string")?, s("new_string")?);
                let all = args["replace_all"].as_bool().unwrap_or(false);
                let n = if old.is_empty() { 0 } else { text.matches(&old).count() };
                if n == 0 {
                    return Err("old_string not found in the file; read the file and copy the text exactly".into());
                }
                if n > 1 && !all {
                    return Err(format!("old_string occurs {n} times; add surrounding lines or set replace_all").into());
                }
                ui.show(Ev::ToolCall(format!("edit {}", path.display())));
                ui.show(Ev::Diff { old: old.clone(), new: new.clone() });
                if let Some(no) = ui.approve() {
                    return Ok(no);
                }
                std::fs::write(&path, text.replace(&old, &new))?;
                Ok(format!("edited {} ({n} replacement{})", path.display(), if n == 1 { "" } else { "s" }))
            }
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
        other => Err(format!("unknown tool '{other}'").into()),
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

fn run_shell(cwd: &Path, cmd: &str, timeout: Duration) -> Res<String> {
    // PowerShell 5.1 writes the OEM code page to a pipe unless told otherwise.
    let script = format!("[Console]::OutputEncoding = [Text.Encoding]::UTF8; {cmd}");
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &script])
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
    text.push_str(&format!("\n[exit code {}]", status.code().unwrap_or(-1)));
    Ok(text)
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
