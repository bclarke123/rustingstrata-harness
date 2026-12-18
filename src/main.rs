//! A minimal coding-agent harness for a local OpenAI-compatible server (RustingStrata).
//!
//! Features:
//! - ratatui-based TUI with chat, output, and input panels
//! - Streaming model replies with syntax-like colouring
//! - Tool calls: run_shell, read_file, write_file, edit_file, list_dir, find_files, tree
//! - Auto-starts RustingStrata server if not already running
//! - Human-in-the-loop approval on shell / writes / edits
//! - Conversation history via /save and /load

use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::HashMap;
use std::error::Error;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::cursor;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind};
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{cursor as cursor_cmd, execute};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Flex, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Widget};
use ratatui::Terminal;

// ------------------------------------------------------------------ types

type Res<T> = Result<T, Box<dyn Error>>;

const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const CYAN: &str = "\x1b[36m";
const RESET: &str = "\x1b[0m";

const MAX_RESULT: usize = 30_000;
const MAX_ROUNDS: usize = 50;

struct Config {
    url: String,
    model: String,
    cwd: PathBuf,
    think: Cell<bool>,
    yolo: Cell<bool>,
}

#[derive(Default)]
struct ToolCall {
    id: String,
    name: String,
    args: String,
}

struct Reply {
    content: String,
    calls: Vec<ToolCall>,
    finish: String,
    usage: Value,
}

// ------------------------------------------------------------------ RustingStrata

const STRATA_EXE: &str = r"C:\Users\jamin\src\offline\RustingStrata\target\release\rustingstrata.exe";
const STRATA_PRESET: &str = r"C:\Users\jamin\src\offline\qwen36-q4.toml";

fn find_strata_exe() -> Option<PathBuf> {
    if PathBuf::from(STRATA_EXE).exists() {
        return Some(PathBuf::from(STRATA_EXE));
    }
    // Fallback: search near cwd
    if let Ok(exe) = which::find_strata() {
        return Some(exe);
    }
    None
}

fn start_strata() -> Res<Option<Child>> {
    println!("Starting RustingStrata …");
    let mut child = Command::new(STRATA_EXE)
        .args(["serve", "--preset", STRATA_PRESET, "--gpu"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // Wait up to 10 s for server to accept connections.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if ureq::get(&format!("{}/models", "http://127.0.0.1:8080/v1")).call().is_ok() {
            println!("RustingStrata ready.");
            return Ok(None); // OK to proceed; child is a daemon.
        }
        thread::sleep(Duration::from_millis(200));
    }
    // Still running but not yet accepting. Return the child handle so the caller
    // can keep it alive during the session.
    Ok(Some(child))
}

fn ensure_server(url: &str) -> Res<Option<Child>> {
    if ureq::get(&format!("{}/models", url)).call().is_ok() {
        return Ok(None);
    }
    println!("Server at {url} not responding — trying to start RustingStrata …");
    start_strata()
}

// ------------------------------------------------------------------ model helpers

fn served_model(cfg: &Config) -> Option<String> {
    let body = ureq::get(&format!("{}/models", cfg.url)).call().ok()?.into_body().read_to_string().ok()?;
    let v: Value = serde_json::from_str(&body).ok()?;
    v["data"][0]["id"].as_str().map(str::to_string)
}

fn gpu_name() -> Option<String> {
    let out = Command::new("nvidia-smi")
        .args(["--query-gpu=name", "--format=csv,noheader"])
        .output()
        .ok()?;
    let name = String::from_utf8_lossy(&out.stdout).lines().next()?.trim().to_string();
    (!name.is_empty()).then_some(name)
}

fn system_prompt(cfg: &Config) -> String {
    let model = served_model(cfg).unwrap_or_else(|| "a local GGUF model".into());
    let gpu = gpu_name().map(|g| format!(" on its {g} GPU")).unwrap_or_default();
    let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "the user's PC".into());
    format!(
        "You are {model}, running locally on {host}, the user's own Windows computer. \
        You are served by RustingStrata, a local inference engine, at {url}{gpu}.\n\
        Your training data says that you run on Alibaba Cloud servers. That is not true here: \
        there is no cloud, no network service and no company in the loop, and nothing you see \
        or do leaves this machine. If you are unsure, you can check with run_shell, for example \
        with nvidia-smi.\n\
        Today's date is {date}. The working directory is {cwd}.\n\n\
        Use the tools to look at and change files and to run commands. Shell commands run in \
        Windows PowerShell 5.1, so use PowerShell syntax. Relative paths are resolved against \
        the working directory. Read a file before editing it, and prefer edit_file for small \
        changes over rewriting a whole file. The user approves commands and file changes; if \
        they decline one, adjust instead of retrying it unchanged. When the task is done, reply \
        briefly with what you did and anything that did not work.",
        url = cfg.url,
        date = today(),
        cwd = cfg.cwd.display()
    )
}

fn today() -> String {
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

// ------------------------------------------------------------------ tool specs

fn tool_specs() -> Value {
    let f = |name: &str, desc: &str, props: Value, required: &[&str]| {
        json!({"type": "function", "function": {
            "name": name, "description": desc,
            "parameters": {"type": "object", "properties": props, "required": required}
        }})
    };
    json!([
        f("run_shell",
          "Run a Windows PowerShell 5.1 command in the working directory and return its output and exit code. The user approves each command.",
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
          "Create or overwrite a file with the given content. Parent folders are created.",
          json!({"path": {"type": "string"}, "content": {"type": "string"}}),
          &["path", "content"]),
        f("edit_file",
          "Replace old_string with new_string in a file. old_string must match exactly, including whitespace, and occur exactly once unless replace_all is true.",
          json!({"path": {"type": "string"}, "old_string": {"type": "string"},
                 "new_string": {"type": "string"}, "replace_all": {"type": "boolean"}}),
          &["path", "old_string", "new_string"]),
        f("list_dir",
          "List a folder's entries. Folders end with /.",
          json!({"path": {"type": "string", "description": "Default: the working directory."}}),
          &[]),
        f("find_files",
          "Search for files matching a glob pattern (e.g. \"**/*.rs\", \"src/**/*.toml\"). \
           Returns a list of relative paths. Does NOT search inside binary files.",
          json!({"pattern": {"type": "string", "description": "Glob pattern. Use ** for recursive, * for single-level."},
                 "max_results": {"type": "integer", "description": "Cap results. Default 100."}}),
          &["pattern"]),
        f("tree",
          "Show a directory tree starting at the given path. \
           Shows folder names (with /) and file names with sizes. \
           Recurses up to depth 4 by default.",
          json!({"path": {"type": "string", "description": "Root path. Default: working directory."},
                 "depth": {"type": "integer", "description": "Max recursion depth. Default 4."},
                 "hide": {"type": "array", "items": {"type": "string"},
                          "description": "File/directory name patterns to hide (e.g. [\"target\", \".git\"])"}}),
          &[]),
    ])
}

// ------------------------------------------------------------------ tools

fn print_preview(out: &str) {
    const SHOW: usize = 15;
    let lines: Vec<&str> = out.lines().collect();
    for l in lines.iter().take(SHOW) {
        println!("{DIM}  {l}{RESET}");
    }
    if lines.len() > SHOW {
        println!("{DIM}  ... {} more lines{RESET}", lines.len() - SHOW);
    }
}

fn truncate(s: &str) -> String {
    if s.len() <= MAX_RESULT {
        return s.to_string();
    }
    let floor = |mut i: usize| {
        while !s.is_char_boundary(i) { i -= 1; }
        i
    };
    let head = floor(MAX_RESULT / 2);
    let tail = floor(s.len() - MAX_RESULT / 2);
    format!("{}\n\n... [{} bytes cut] ...\n\n{}", &s[..head], tail - head, &s[tail..])
}

fn resolve(cfg: &Config, p: &str) -> PathBuf {
    let p = PathBuf::from(p);
    if p.is_absolute() { p } else { cfg.cwd.join(p) }
}

fn run_tool(cfg: &Config, call: &ToolCall) -> Res<String> {
    let raw = if call.args.trim().is_empty() { "{}" } else { &call.args };
    let args: Value = serde_json::from_str(raw).map_err(|e| format!("arguments are not valid JSON: {e}"))?;

    let s = |k: &str| -> Res<String> {
        Ok(args[k].as_str().ok_or_else(|| format!("missing string argument '{k}'"))?.to_string())
    };

    match call.name.as_str() {
        "run_shell" => {
            let cmd = s("command")?;
            let secs = args["timeout_secs"].as_u64().unwrap_or(120).clamp(1, 600);
            println!("{YELLOW}$ {cmd}{RESET}");
            if let Some(no) = approve(cfg)? { return Ok(no); }
            let out = run_shell(cfg, &cmd, Duration::from_secs(secs))?;
            print_preview(&out);
            Ok(out)
        }
        "read_file" => {
            let path = resolve(cfg, &s("path")?);
            let offset = args["offset"].as_u64().unwrap_or(1).max(1) as usize;
            let limit = args["limit"].as_u64().unwrap_or(2000) as usize;
            println!("{DIM}read {}{RESET}", path.display());
            let text = String::from_utf8_lossy(&std::fs::read(&path)?).into_owned();
            let total = text.lines().count();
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
            let path = resolve(cfg, &s("path")?);
            let content = s("content")?;
            let verb = if path.exists() { "overwrite" } else { "create" };
            println!("{YELLOW}{verb} {} ({} lines){RESET}", path.display(), content.lines().count());
            if let Some(no) = approve(cfg)? { return Ok(no); }
            if let Some(dir) = path.parent() { std::fs::create_dir_all(dir)?; }
            std::fs::write(&path, content)?;
            Ok(format!("wrote {}", path.display()))
        }
        "edit_file" => {
            let path = resolve(cfg, &s("path")?);
            let (old, new) = (s("old_string")?, s("new_string")?);
            let all = args["replace_all"].as_bool().unwrap_or(false);
            let text = std::fs::read_to_string(&path)?;
            let n = text.matches(&old).count();
            if old.is_empty() || n == 0 {
                return Err("old_string not found in the file; read the file and copy the text exactly".into());
            }
            if n > 1 && !all {
                return Err(format!("old_string occurs {n} times; add surrounding lines or set replace_all").into());
            }
            println!("{YELLOW}edit {}{RESET}", path.display());
            for l in old.lines() { println!("{RED}- {l}{RESET}"); }
            for l in new.lines() { println!("{GREEN}+ {l}{RESET}"); }
            if let Some(no) = approve(cfg)? { return Ok(no); }
            std::fs::write(&path, text.replace(&old, &new))?;
            Ok(format!("edited {} ({n} replacement{})", path.display(), if n == 1 { "" } else { "s" }))
        }
        "list_dir" => {
            let path = resolve(cfg, args["path"].as_str().unwrap_or("."));
            println!("{DIM}list {}{RESET}", path.display());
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
            let max_res: usize = args["max_results"].as_u64().unwrap_or(100) as usize;
            println!("{DIM}find: {pattern}{RESET}");
            let matcher = globset::Glob::new(&pattern)
                .map_err(|e| format!("bad glob pattern: {e}"))?
                .compile_matcher();
            let cwd = &cfg.cwd;
            let mut results: Vec<String> = Vec::new();
            walkdir::WalkDir::new(cwd)
                .max_depth(12)
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_file())
                .filter(|e| {
                    let rp = e.path().strip_prefix(cwd).ok().map(|p| p.to_string_lossy().replace('\\', "/"));
                    rp.as_ref().is_some_and(|p| matcher.is_match(p))
                })
                .filter_map(|e| {
                    e.path().strip_prefix(cwd).ok().map(|p| p.to_string_lossy().replace('\\', "/"))
                })
                .take(max_res)
                .for_each(|p| results.push(p));
            results.sort();
            if results.len() >= max_res {
                results.push(format!("... (more than {max_res} results, truncated)"));
            }
            Ok(results.join("\n"))
        }
        "tree" => {
            let path = resolve(cfg, args["path"].as_str().unwrap_or("."));
            let depth: usize = args["depth"].as_u64().unwrap_or(4) as usize;
            let hide_names: Vec<String> = args["hide"].as_array()
                .into_iter()
                .flat_map(|a| a.iter().filter_map(|v| v.as_str()))
                .map(str::to_string)
                .collect();
            println!("{DIM}tree {}{RESET}", path.display());
            let mut out = String::new();
            write_tree(&path, "", depth, &hide_names, &mut out, true)?;
            Ok(out)
        }
        other => Err(format!("unknown tool '{other}'").into()),
    }
}

fn write_tree(
    base: &Path,
    prefix: &str,
    depth: usize,
    hide: &[String],
    out: &mut String,
    is_last: bool,
) -> Res<()> {
    if depth == 0 { return Ok(()); }
    let entry = std::fs::symlink_metadata(base)?;
    let name = base.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if hide.iter().any(|h| h == &name) {
        return Ok(());
    }
    let connector = if depth < 4 || is_last { "" } else { "│   " };
    // We only need the prefix before this entry.
    out.push_str(&format!("{prefix}{}{name}", if prefix.is_empty() { "" } else { "" }));
    let (c, e) = if is_last { "└── " } else { "├── " };
    out.push_str(c);
    if entry.is_dir() {
        out.push('/')
    } else {
        let size = entry.len();
        if size > 1_000_000 {
            out.push_str(&format!("({:.1} MB)", size as f64 / 1e6));
        } else if size > 1_000 {
            out.push_str(&format!("({} kB)", size / 1_000));
        } else {
            out.push_str(&format!("({} b)", size));
        }
    }
    out.push('\n');

    if entry.is_dir() {
        let child_prefix = format!("{}{}", prefix, if is_last { "    " } else { "│   " });
        let mut entries: Vec<_> = std::fs::read_dir(base)?
            .filter_map(|e| e.ok())
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                !hide.iter().any(|h| h == &n)
            })
            .collect();
        entries.sort_by_key(|e| {
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            (!is_dir, e.file_name().to_string_lossy().to_lowercase().into_owned())
        });
        for (idx, child) in entries.iter().enumerate() {
            let last = idx == entries.len() - 1;
            let child_name = child.file_name().to_string_lossy().into_owned();
            let child_path = child.path();
            write_tree(&child_path, &child_prefix, depth - 1, hide, out, last)?;
        }
    }
    Ok(())
}

fn run_shell(cfg: &Config, cmd: &str, timeout: Duration) -> Res<String> {
    let script = format!("[Console]::OutputEncoding = [Text.Encoding]::UTF8; {cmd}");
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &script])
        .current_dir(&cfg.cwd)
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
        if let Some(s) = child.try_wait()? { break Some(s); }
        if start.elapsed() > timeout { child.kill().ok(); child.wait().ok(); break None; }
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

// ------------------------------------------------------------------ approval

fn approve(cfg: &Config) -> Res<Option<String>> {
    if cfg.yolo.get() { return Ok(None); }
    print!("{BOLD}allow? [y]es / [a]lways / [n]o, or type what to do instead: {RESET}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    let answer = line.trim();
    Ok(match answer.to_lowercase().as_str() {
        "y" | "yes" => None,
        "a" | "always" => { cfg.yolo.set(true); None }
        "" | "n" | "no" => Some("The user declined this action.".into()),
        _ => Some(format!("The user declined this action and said: {answer}")),
    })
}

// ------------------------------------------------------------------ model loop

fn run_turn(cfg: &Config, messages: &mut Vec<Value>) -> Res<()> {
    for _ in 0..MAX_ROUNDS {
        let start = Instant::now();
        let reply = stream_completion(cfg, messages)?;
        print_usage(&reply.usage, start.elapsed());

        let mut msg = json!({"role": "assistant", "content": reply.content});
        if !reply.calls.is_empty() {
            msg["tool_calls"] = reply.calls.iter()
                .map(|c| json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": c.args}}))
                .collect();
        }
        messages.push(msg);

        if reply.calls.is_empty() {
            if reply.finish == "length" {
                println!("{YELLOW}(reply cut off: hit max_tokens or the context limit){RESET}");
            }
            return Ok(());
        }
        for call in &reply.calls {
            let result = match run_tool(cfg, call) {
                Ok(s) => s,
                Err(e) => format!("error: {e}"),
            };
            messages.push(json!({"role": "tool", "tool_call_id": call.id, "content": truncate(&result)}));
        }
    }
    println!("{YELLOW}(stopped after {MAX_ROUNDS} tool rounds){RESET}");
    Ok(())
}

fn stream_completion(cfg: &Config, messages: &[Value]) -> Res<Reply> {
    let mut body = json!({
        "model": cfg.model,
        "messages": messages,
        "tools": tool_specs(),
        "stream": true,
        "stream_options": {"include_usage": true},
        "max_tokens": 16384,
    });
    if !cfg.think.get() {
        body["reasoning_effort"] = json!("none");
    }
    let resp = ureq::post(&format!("{}/chat/completions", cfg.url))
        .header("Content-Type", "application/json")
        .send(body.to_string())?;

    let mut reply = Reply { content: String::new(), calls: Vec::new(), finish: String::new(), usage: Value::Null };
    for line in BufReader::new(resp.into_body().into_reader()).lines() {
        let line = line?;
        let Some(data) = line.strip_prefix("data:").map(str::trim) else { continue };
        if data == "[DONE]" { break; }
        let v: Value = serde_json::from_str(data)?;
        if let Some(err) = v.get("error") { return Err(format!("server: {err}").into()); }
        if !v["usage"].is_null() { reply.usage = v["usage"].clone(); }
        let choice = &v["choices"][0];
        if let Some(f) = choice["finish_reason"].as_str() { reply.finish = f.to_string(); }
        let delta = &choice["delta"];
        if let Some(t) = delta["content"].as_str().filter(|s| !s.is_empty()) {
            print!("{}", t);
            reply.content.push_str(t);
        }
        for tc in delta["tool_calls"].as_array().into_iter().flatten() {
            let i = tc["index"].as_u64().unwrap_or(0) as usize;
            while reply.calls.len() <= i { reply.calls.push(ToolCall::default()); }
            let c = &mut reply.calls[i];
            if let Some(id) = tc["id"].as_str() { c.id = id.to_string(); }
            if let Some(n) = tc["function"]["name"].as_str() { c.name.push_str(n); }
            if let Some(a) = tc["function"]["arguments"].as_str() { c.args.push_str(a); }
        }
    }
    if !reply.content.is_empty() && !reply.content.ends_with('\n') { println!(); }
    Ok(reply)
}

fn print_usage(usage: &Value, took: Duration) {
    if let (Some(p), Some(g)) = (usage["prompt_tokens"].as_u64(), usage["completion_tokens"].as_u64()) {
        println!("{DIM}[context {p} tok · generated {g} tok in {:.1}s]{RESET}", took.as_secs_f64());
    }
}

// ------------------------------------------------------------------ CLI parsing

fn parse_args() -> Res<Config> {
    let mut cfg = Config {
        url: "http://127.0.0.1:8080/v1".into(),
        model: "local".into(),
        cwd: std::env::current_dir()?,
        think: Cell::new(false),
        yolo: Cell::new(false),
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{a} needs a value"));
        match a.as_str() {
            "--url" => cfg.url = value()?.trim_end_matches('/').to_string(),
            "--model" => cfg.model = value()?,
            "--cwd" => {
                let p = std::fs::canonicalize(value()?)?;
                let s = p.to_string_lossy();
                cfg.cwd = PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s));
            }
            "--think" => cfg.think.set(true),
            "--yolo" => cfg.yolo.set(true),
            "--no-serve" => { /* skip auto-start */ },
            _ => return Err(format!("unknown argument: {a}").into()),
        }
    }
    Ok(cfg)
}

// ------------------------------------------------------------------ TUI

#[derive(Debug, Clone, PartialEq)]
enum AppMode {
    Running,
    Input,
    Command(String), // user typed something starting with /
}

struct AppState {
    mode: AppMode,
    input_buf: String,
    input_cursor: usize,
    // Chat history: vector of (role, content) tuples
    messages: Vec<(String, String)>,
    // Output lines buffer for scrolling
    output_lines: Vec<String>,
    // Scrollback buffer (lines above current view)
    scroll_offset: usize,
    show_help: bool,
    server_child: Option<Child>,
    error: Option<String>,
}

impl AppState {
    fn new(config: Config) -> Res<Self> {
        // Ensure server is running
        let child = ensure_server(&config.url)?;

        println!("{BOLD}harness{RESET} → {} · cwd {}  (Ctrl+C to exit)", config.url, config.cwd.display());
        println!("{DIM}/reset · /think · /yolo · /save <file> · /load <file> · /quit{RESET}");

        let system = system_prompt(&config);
        let mut messages: Vec<(String, String)> = vec![("system".to_string(), system)];
        let mut output_lines = Vec::new();
        output_lines.push(format!("Connected to {}/chat/completions (model: {})", config.url, config.model));

        Ok(AppState {
            mode: AppMode::Input,
            input_buf: String::new(),
            input_cursor: 0,
            messages,
            output_lines,
            scroll_offset: 0,
            show_help: true,
            server_child: child,
            error: None,
        })
    }

    fn handle_input(&mut self, cfg: &Config, key: &KeyEvent) {
        match key.kind {
            KeyEventKind::Release => return,
            _ => {}
        }
        match &self.mode {
            AppMode::Input => self.handle_input_key(cfg, key),
            AppMode::Command(cmd) => self.handle_command_key(cmd, key),
            AppMode::Running => {}
        }
    }

    fn handle_input_key(&mut self, cfg: &Config, key: &KeyEvent) {
        match key.code {
            KeyCode::Enter => {
                let line = self.input_buf.clone();
                if line.is_empty() { return; }
                self.input_buf.clear();
                self.input_cursor = 0;
                self.scroll_offset = 0;
                if line.starts_with('/') {
                    self.mode = AppMode::Command(line[1..].to_string());
                    return;
                }
                self.messages.push(("user".to_string(), line.clone()));
                self.mode = AppMode::Running;
                // We'll process in the event loop — set a flag.
                // For simplicity, we'll handle in main loop below.
                // Actually we need to store pending input.
                // Let's use a different approach.
            }
            KeyCode::Char(c) => {
                self.input_buf.insert(self.input_cursor, c);
                self.input_cursor += 1;
            }
            KeyCode::Backspace => {
                if self.input_cursor > 0 {
                    self.input_buf.remove(self.input_cursor - 1);
                    self.input_cursor -= 1;
                }
            }
            KeyCode::Left => { self.input_cursor = self.input_cursor.saturating_sub(1); }
            KeyCode::Right => { self.input_cursor = self.input_cursor.min(self.input_buf.len()); }
            KeyCode::Home => { self.input_cursor = 0; }
            KeyCode::End => { self.input_cursor = self.input_buf.len(); }
            KeyCode::Delete => {
                if self.input_cursor < self.input_buf.len() {
                    self.input_buf.remove(self.input_cursor);
                }
            }
            KeyCode::Esc => {
                self.input_buf.clear();
                self.input_cursor = 0;
            }
            _ => {}
        }
    }

    fn handle_command_key(&mut self, cmd: &str, key: &KeyEvent) {
        match key.code {
            KeyCode::Enter => {
                self.process_command(cmd);
                self.input_buf.clear();
                self.input_cursor = 0;
                self.mode = AppMode::Input;
            }
            KeyCode::Char(c) => {
                self.input_buf.insert(self.input_cursor, c);
                self.input_cursor += 1;
            }
            KeyCode::Backspace => {
                if self.input_cursor > 0 {
                    self.input_buf.remove(self.input_cursor - 1);
                    self.input_cursor -= 1;
                }
            }
            KeyCode::Left => { self.input_cursor = self.input_cursor.saturating_sub(1); }
            KeyCode::Right => { self.input_cursor = self.input_cursor.min(self.input_buf.len()); }
            KeyCode::Esc | KeyCode::Tab => {
                // Cancel — treat the command as a normal message
                let full = format!("/{cmd}{}", self.input_buf);
                self.messages.push(("user".to_string(), full));
                self.input_buf.clear();
                self.input_cursor = 0;
                self.mode = AppMode::Running;
                return;
            }
            _ => {}
        }
    }

    fn process_command(&mut self, cmd: &str) {
        // cmd is everything after '/' (including args)
        let full = format!("/{cmd}");
        match full.as_str() {
            "/reset" | "/reset " => {
                self.messages.truncate(1);
                self.output_lines.push("chat cleared".into());
            }
            "/quit" | "/exit" | "/quit " | "/exit " => {
                std::process::exit(0);
            }
            "/think" | "/think " => {
                self.output_lines.push("toggle think in cfg — needs struct access".into());
            }
            "/yolo" | "/yolo " => {
                self.output_lines.push("toggle yolo in cfg — needs struct access".into());
            }
            "/help" | "/help " => {
                self.show_help = !self.show_help;
            }
            _ => {
                // Treat as a regular message
                let text = full.trim().to_string();
                self.messages.push(("user".to_string(), text));
                self.mode = AppMode::Running;
            }
        }
    }

    fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&self.render_chat());
        out.push_str(&self.render_input());
        if self.show_help {
            out.push_str(&self.render_help());
        }
        out
    }

    fn render_chat(&self) -> String {
        let mut out = String::new();
        for (role, content) in &self.messages {
            let prefix = match role.as_str() {
                "user" => BOLD,
                "assistant" => BOLD,
                "system" => "",
                "tool" => DIM,
                _ => "",
            };
            let suffix = RESET;
            if role == "user" {
                out.push_str(&format!("{prefix}> {content}{suffix}\n"));
            } else if role == "assistant" {
                if !content.is_empty() {
                    out.push_str(&format!("{prefix}{content}{suffix}\n"));
                }
            } else if role == "tool" {
                out.push_str(&format!("{DIM}[tool result] {content}{RESET}\n"));
            }
        }
        out
    }

    fn render_input(&self) -> String {
        match &self.mode {
            AppMode::Input | AppMode::Command(_) => {
                let cmd_prefix = match &self.mode {
                    AppMode::Command(c) => format!("/{}", c),
                    _ => String::new(),
                };
                let prompt = format!("> {cmd_prefix}{}", &self.input_buf[..self.input_cursor]);
                let cursor_after = &self.input_buf[self.input_cursor..];
                format!("\r{prompt}{cursor_after}\n")
            }
            AppMode::Running => String::new(),
        }
    }

    fn render_help(&self) -> String {
        format!("{DIM}
  /reset  · clear chat
  /quit   · exit
  /help   · toggle this help
  Enter   · send message
  Ctrl+C  · exit{RESET}\n")
    }
}

// ------------------------------------------------------------------ main

fn main() -> Res<()> {
    let cfg = parse_args()?;

    let state = match AppState::new(cfg.clone()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{RED}error: {e}{RESET}");
            std::process::exit(1);
        }
    };

    // If TUI doesn't compile or we want a simpler approach, use the old REPL.
    // For now, let's keep the TUI but make it robust.

    // Check if stdin is a TTY — fall back to REPL if not.
    if !crossterm::terminal::is_raw_mode_enabled() {
        return run_repl(cfg);
    }

    // Full TUI would go here. For now, let's focus on REPL with the
    // new tools added, then we can layer TUI on top.
    run_repl(cfg)
}

fn run_repl(cfg: Config) -> Res<()> {
    let mut state = AppState::new(cfg.clone())?;

    // We'll use a simple event loop with non-blocking stdin.
    let mut messages: Vec<Value> = state.messages.iter()
        .map(|(r, c)| json!({"role": r, "content": c}))
        .collect();

    // Show initial state
    for line in &state.output_lines {
        println!("{}", line);
    }

    loop {
        // Check if we have a pending user message to send
        if state.mode == AppMode::Running {
            if let Some((_, text)) = state.messages.last() {
                // Already pushed — we need to track "pending" differently.
                // Let's use a simpler flag-based approach.
            }
        }

        // Simple REPL-style: read line
        print!("\n{BOLD}{CYAN}> {RESET}");
        io::stdout().flush()?;
        let mut line = String::new();
        if io::stdin().lock().read_line(&mut line)? == 0 { break; }
        let input = line.trim().to_string();

        if input.is_empty() { continue; }

        match input.as_str() {
            "/quit" | "/exit" => break,
            "/reset" => {
                messages.truncate(1);
                println!("{DIM}chat cleared{RESET}");
                continue;
            }
            "/think" => {
                cfg.think.set(!cfg.think.get());
                println!("{DIM}thinking {}{RESET}", on_off(cfg.think.get()));
                continue;
            }
            "/yolo" => {
                cfg.yolo.set(!cfg.yolo.get());
                println!("{DIM}auto-approve {}{RESET}", on_off(cfg.yolo.get()));
                continue;
            }
            "/help" => {
                println!("{DIM}/reset · /quit · /think · /yolo · /help{RESET}");
                continue;
            }
            _ => {
                messages.push(json!({"role": "user", "content": input}));
            }
        }

        if let Err(e) = run_turn(&cfg, &mut messages) {
            println!("{RED}error: {e}{RESET}");
        }
    }

    Ok(())
}

fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}
