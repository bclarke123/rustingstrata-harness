//! The agent thread: keeps the conversation, streams replies from the server, runs tool calls
//! and reports everything to the frontend as `Ev` events. The frontend sends `ToAgent` messages.

use crate::Res;
use crate::shell::Shell;
use crate::todo;
use crate::tools::{self, ToolCall, Ui};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Model/tool round trips allowed for one user message.
const MAX_ROUNDS: usize = 50;
/// Output limit for one reply, in tokens; small context windows get a quarter of the window instead.
const MAX_TOKENS: u64 = 16384;
/// Compact when the conversation plus room for one reply passes this share of the context window.
const COMPACT_AT: f64 = 0.85;
/// Tool results among this many most recent messages are never shrunk.
const KEEP_RECENT: usize = 8;
/// Rough characters per token, on the low side so the estimate errs high.
const CHARS_PER_TOKEN: u64 = 3;
const SUMMARY_TOKENS: u64 = 3000;
const CHECK_TIMEOUT: Duration = Duration::from_secs(300);
/// Lines of check output passed to the model; the first errors are the ones that matter.
const CHECK_LINES: usize = 60;
/// Times a turn may be sent back because the check still fails.
const MAX_CHECK_RETRIES: usize = 2;

const SUMMARY_REQUEST: &str = "Your context window is nearly full, so this conversation will now be replaced by \
the summary you write here. Write it so that you can carry on without the original messages: the user's requests \
and goals, decisions made, files created or changed (with paths) and what state they are in, commands that worked \
or failed and why, and exactly what remains to do next. Be specific: keep exact names, paths and error messages \
that matter. Do not call any tools.";

pub const DECLINED: &str = "The user declined this action.";

const CUT_OFF: &str = "Not run: your reply was cut off (output limit or full context) before this tool call was \
complete, so nothing was changed. Work in smaller steps, for example several edit_file calls instead of rewriting \
a whole file.";

#[derive(Clone)]
pub struct Config {
    pub url: String,
    pub model: String,
    pub cwd: PathBuf,
    /// Run after every round that changes files, such as `cargo build`.
    pub check: Option<String>,
    /// The shell behind run_shell.
    pub shell: Shell,
    /// Sent as `Authorization: Bearer KEY`, for a server started with --api-key.
    pub api_key: Option<String>,
}

impl Config {
    /// A POST to the server, with the API key when there is one.
    pub fn post(&self, path: &str) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
        let req = ureq::post(&format!("{}{path}", self.url)).header("Content-Type", "application/json");
        match &self.api_key {
            Some(key) => req.header("Authorization", &format!("Bearer {key}")),
            None => req,
        }
    }

    /// Whether the server runs on this machine, judging by its address.
    pub fn local_server(&self) -> bool {
        let host = self.url.split("://").nth(1).unwrap_or(&self.url);
        ["127.0.0.1", "localhost", "[::1]"].iter().any(|h| host.starts_with(h))
    }
}

/// What the server and machine told us at startup.
#[derive(Clone, Default)]
pub struct ServerInfo {
    pub model: String,
    pub max_ctx: u64,
    pub gpu: Option<String>,
}

/// Switches the frontend flips while the agent runs.
pub struct Shared {
    pub think: AtomicBool,
    /// Most reasoning tokens per reply; the server then ends the thinking. 0 means no limit.
    pub think_budget: AtomicU64,
    /// Send each reply's reasoning back with it (Qwen3.6's "preserve thinking").
    pub preserve: AtomicBool,
    pub yolo: AtomicBool,
    pub cancel: AtomicBool,
}

pub const DEFAULT_THINK_BUDGET: u64 = 2048;

/// Applies "/think" (toggle) or "/think N" (on, at most N reasoning tokens; 0 = no limit).
pub fn set_think(shared: &Shared, arg: Option<&str>) -> Result<String, String> {
    match arg {
        None => shared.think.store(!shared.think.load(Relaxed), Relaxed),
        Some(n) => {
            let n: u64 = n.parse().map_err(|_| format!("/think takes a number of tokens, not '{n}'"))?;
            shared.think_budget.store(n, Relaxed);
            shared.think.store(true, Relaxed);
        }
    }
    Ok(match (shared.think.load(Relaxed), shared.think_budget.load(Relaxed)) {
        (false, _) => "reasoning off".into(),
        (true, 0) => "reasoning on, no limit".into(),
        (true, n) => format!("reasoning on, up to {n} tokens per reply"),
    })
}

/// Frontend → agent.
pub enum ToAgent {
    User(String),
    Reset,
    Compact,
    /// The answer to `Ev::NeedApproval`: `None` allows, `Some(text)` is the refusal the model sees.
    Answer(Option<String>),
}

/// Agent → frontend.
pub enum Ev {
    Reasoning(String),
    Text(String),
    /// A tool call's headline, such as "$ cargo check".
    ToolCall(String),
    Diff { old: String, new: String },
    ToolOutput(String),
    Notice(String),
    Warn(String),
    Error(String),
    Usage { prompt: u64, generated: u64, secs: f64 },
    NeedApproval,
    TurnDone,
    /// The model's plan changed: one line per step, "[x] done", "[>] active", "[ ] pending".
    Todo(String),
}

pub fn decline_with(text: &str) -> String {
    format!("The user declined this action and said: {text}")
}

pub fn spawn(cfg: Config, info: ServerInfo, shared: Arc<Shared>) -> (Sender<ToAgent>, Receiver<Ev>) {
    // Unbounded, so the UI never blocks on send.
    let (to_agent, agent_rx) = channel();
    let (ev_tx, ev_rx) = channel();
    thread::spawn(move || {
        let system = json!({"role": "system", "content": system_prompt(&cfg, &info)});
        let mut agent = Agent {
            cfg,
            info,
            shared,
            tx: ev_tx,
            rx: agent_rx,
            messages: vec![system],
            known_tokens: 0,
            known_len: 0,
            queued: RefCell::new(Vec::new()),
            check_failure: None,
            plan: Vec::new(),
        };
        while let Ok(msg) = agent.rx.recv() {
            match msg {
                ToAgent::User(text) => {
                    agent.shared.cancel.store(false, Relaxed);
                    // Anything left queued from the last turn was sent before this message, so it goes first.
                    // (Not deliver_queued: that would also pull in messages sent after this one.)
                    let left = std::mem::take(&mut *agent.queued.borrow_mut());
                    for q in left {
                        agent.messages.push(json!({"role": "user", "content": q}));
                    }
                    agent.messages.push(json!({"role": "user", "content": text}));
                    if let Err(e) = agent.run_turn() {
                        agent.send(Ev::Error(e.to_string()));
                    }
                    agent.send(Ev::TurnDone);
                }
                ToAgent::Compact => {
                    if let Err(e) = agent.compact(true) {
                        agent.send(Ev::Error(format!("compaction failed: {e}")));
                    }
                    agent.send(Ev::TurnDone);
                }
                ToAgent::Reset => {
                    agent.queued.borrow_mut().clear();
                    agent.plan.clear();
                    agent.messages.truncate(1);
                    agent.known_tokens = 0;
                    agent.known_len = 0;
                }
                ToAgent::Answer(_) => {}
            }
        }
    });
    (to_agent, ev_rx)
}

struct Agent {
    cfg: Config,
    info: ServerInfo,
    shared: Arc<Shared>,
    tx: Sender<Ev>,
    rx: Receiver<ToAgent>,
    messages: Vec<Value>,
    /// The server's exact token count for `messages[..known_len]`, from the last reply's usage.
    known_tokens: u64,
    known_len: usize,
    /// Messages the user sent while a turn was running, waiting for the next model call.
    queued: RefCell<Vec<String>>,
    /// The report of the last check, while it fails.
    check_failure: Option<String>,
    /// The model's plan from the todo tool. It survives compaction, since it isn't part of `messages`.
    plan: Vec<todo::Item>,
}

#[derive(Default)]
struct Reply {
    content: String,
    reasoning: String,
    calls: Vec<ToolCall>,
    finish: String,
    usage: Value,
    cancelled: bool,
}

impl Agent {
    fn send(&self, ev: Ev) {
        let _ = self.tx.send(ev);
    }

    /// Moves user messages waiting in the channel into `queued`. The UI sends Reset and Compact only
    /// when idle, and an Answer with no approval pending has nothing to answer, so those are dropped.
    fn collect_queued(&self) {
        while let Ok(msg) = self.rx.try_recv() {
            if let ToAgent::User(text) = msg {
                self.queued.borrow_mut().push(text);
            }
        }
    }

    /// Adds queued messages to the conversation. Returns whether there were any.
    fn deliver_queued(&mut self) -> bool {
        self.collect_queued();
        let queued = std::mem::take(&mut *self.queued.borrow_mut());
        for text in &queued {
            self.messages.push(json!({"role": "user", "content": text}));
        }
        queued.len() > 0
    }

    /// After a cancel, queued messages are dropped rather than run.
    fn discard_queued(&self) {
        self.collect_queued();
        let n = std::mem::take(&mut *self.queued.borrow_mut()).len();
        if n > 0 {
            self.send(Ev::Warn(format!("dropped {n} queued message{}", if n == 1 { "" } else { "s" })));
        }
    }

    fn cancelled(&self) -> bool {
        self.shared.cancel.load(Relaxed)
    }

    /// The todo tool: replaces the plan and shows it.
    fn set_plan(&mut self, call: &ToolCall) -> Res<String> {
        let args: Value = serde_json::from_str(&call.args).map_err(|e| format!("arguments are not valid JSON: {e}"))?;
        self.plan = todo::parse(&args)?;
        let list = todo::render(&self.plan);
        self.send(Ev::Todo(list.clone()));
        Ok(format!("Plan saved:\n{list}"))
    }

    /// Runs the check command and returns a report for the model, or None when there is no check.
    fn run_check(&mut self) -> Option<String> {
        let cmd = self.cfg.check.clone()?;
        self.send(Ev::ToolCall(format!("check: {cmd}")));
        let out = self.cfg.shell.run(&self.cfg.cwd, &cmd, CHECK_TIMEOUT).unwrap_or_else(|e| format!("could not run it: {e}"));
        let (body, exit) = match out.trim_end().rsplit_once("\n[exit code ") {
            Some((body, code)) => (body.trim().to_string(), code.trim_end_matches(']').to_string()),
            None => (out.trim().to_string(), "unknown".into()),
        };
        let lines: Vec<&str> = body.lines().collect();
        let mut shown = lines.iter().take(CHECK_LINES).copied().collect::<Vec<_>>().join("\n");
        if lines.len() > CHECK_LINES {
            shown.push_str(&format!("\n... {} more lines", lines.len() - CHECK_LINES));
        }

        let report = if exit != "0" {
            self.send(Ev::Warn("check failed".into()));
            self.send(Ev::ToolOutput(shown.lines().take(15).collect::<Vec<_>>().join("\n")));
            let r = format!("[automatic check `{cmd}`: FAILED (exit code {exit}). Fix this before anything else.]\n{shown}");
            self.check_failure = Some(r.clone());
            r
        } else if body.is_empty() {
            self.send(Ev::Notice("check passed".into()));
            self.check_failure = None;
            format!("[automatic check `{cmd}`: passed]")
        } else {
            self.send(Ev::Notice("check passed, with output (warnings?)".into()));
            self.check_failure = None;
            format!("[automatic check `{cmd}`: passed, with this output. Fix any warnings.]\n{shown}")
        };
        Some(report)
    }

    /// Output limit for one reply: MAX_TOKENS, or a quarter of a small context window.
    fn reply_limit(&self) -> u64 {
        if self.info.max_ctx > 0 { MAX_TOKENS.min(self.info.max_ctx / 4) } else { MAX_TOKENS }
    }

    /// Tokens the conversation takes: the server's last exact count, plus an estimate for messages added since.
    fn estimate(&self) -> u64 {
        let new_chars: usize = self.messages[self.known_len..].iter().map(|m| m.to_string().len()).sum();
        let mut tokens = self.known_tokens + new_chars as u64 / CHARS_PER_TOKEN;
        if self.known_len == 0 {
            tokens += tools::specs(&self.cfg.shell).to_string().len() as u64 / CHARS_PER_TOKEN;
        }
        tokens
    }

    fn forget_count(&mut self) {
        self.known_tokens = 0;
        self.known_len = 0;
    }

    /// Makes room before a request when the conversation plus one reply would come close to the window.
    /// With `force` (the /compact command) it summarises whatever the size.
    fn compact(&mut self, force: bool) -> Res<()> {
        let max = self.info.max_ctx;
        if max == 0 && !force {
            return Ok(());
        }
        let limit = (max as f64 * COMPACT_AT) as u64;
        let over = |a: &Self| a.estimate() + a.reply_limit() > limit;
        if !force && !over(self) {
            return Ok(());
        }
        let before = self.estimate();

        // Stage 1: drop old reasoning and shrink old tool results: most of a long session, and cheap to lose.
        if !force {
            let keep_from = self.messages.len().saturating_sub(KEEP_RECENT).max(1);
            let mut shrunk = 0;
            for m in &mut self.messages[1..keep_from] {
                if let Some(obj) = m.as_object_mut() {
                    shrunk += obj.remove("reasoning_content").is_some() as usize;
                }
                let long = m["content"].as_str().is_some_and(|c| c.len() > 600);
                if m["role"] == "tool" && long {
                    m["content"] = json!("[output removed to save context; run the tool again if you need it]");
                    shrunk += 1;
                }
            }
            if shrunk > 0 {
                self.forget_count();
                self.send(Ev::Notice(format!(
                    "context: removed {shrunk} old tool results and reasoning (~{} → ~{} tokens)",
                    before,
                    self.estimate()
                )));
                self.send(Ev::Usage { prompt: self.estimate(), generated: 0, secs: 0.0 });
                if !over(self) {
                    return Ok(());
                }
            }
        }

        // Stage 2: have the model summarise the conversation, and start again from the summary.
        if self.messages.len() <= 2 {
            return Ok(());
        }
        self.send(Ev::Notice("context nearly full: summarising the conversation …".into()));
        let last_request = self.messages.iter().rev().find(|m| m["role"] == "user").and_then(|m| m["content"].as_str()).map(String::from);
        let mut request = self.messages.clone();
        request.push(json!({"role": "user", "content": SUMMARY_REQUEST}));
        let body = json!({
            "model": self.cfg.model,
            "messages": request,
            "max_tokens": SUMMARY_TOKENS,
            "reasoning_effort": "none",
        });
        let resp = self.cfg.post("/chat/completions").send(body.to_string())?;
        let v: Value = serde_json::from_str(&resp.into_body().read_to_string()?)?;
        let summary = v["choices"][0]["message"]["content"].as_str().unwrap_or("").trim().to_string();
        if summary.is_empty() {
            return Err("the model returned an empty summary".into());
        }

        let mut text = format!("[The earlier conversation was compacted to save context. Your summary of it:]\n\n{summary}");
        if let Some(req) = last_request.filter(|_| !force) {
            text.push_str(&format!("\n\n[The user's latest request, verbatim:]\n{req}\n\nContinue the work."));
        }
        self.messages.truncate(1);
        self.messages.push(json!({"role": "user", "content": text}));
        self.forget_count();
        self.send(Ev::Notice(format!("compacted: ~{before} → ~{} tokens", self.estimate())));
        self.send(Ev::Usage { prompt: self.estimate(), generated: 0, secs: 0.0 });
        Ok(())
    }

    /// Runs model/tool rounds until the model replies without calling a tool.
    fn run_turn(&mut self) -> Res<()> {
        let mut checked = false;
        let mut retries = 0;
        let mut last_failure: Option<(String, String)> = None;
        for _ in 0..MAX_ROUNDS {
            self.compact(false)?;
            let start = Instant::now();
            let mut changed = false;
            let reply = self.stream()?;
            let usage = (reply.usage["prompt_tokens"].as_u64(), reply.usage["completion_tokens"].as_u64());

            let mut msg = json!({"role": "assistant", "content": reply.content});
            // Qwen3.6 is trained to use its earlier reasoning. Sending it back also keeps the history identical
            // to what the server has cached, so it doesn't reprocess everything after the first dropped block.
            if self.shared.preserve.load(Relaxed) && !reply.reasoning.is_empty() {
                msg["reasoning_content"] = json!(reply.reasoning);
            }
            if !reply.calls.is_empty() {
                msg["tool_calls"] = reply
                    .calls
                    .iter()
                    .map(|c| json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": c.args}}))
                    .collect();
            }
            self.messages.push(msg);
            if let (Some(p), Some(g)) = usage {
                self.known_tokens = p + g;
                self.known_len = self.messages.len();
                self.send(Ev::Usage { prompt: p, generated: g, secs: start.elapsed().as_secs_f64() });
            }

            if reply.cancelled {
                self.send(Ev::Warn("cancelled".into()));
                self.discard_queued();
                return Ok(());
            }
            let cut_off = reply.finish == "length";
            if reply.calls.is_empty() {
                if cut_off {
                    self.send(Ev::Warn("reply cut off: it hit the output limit or the context is full".into()));
                }
                // Messages sent during this reply get an answer in the same turn.
                if self.deliver_queued() {
                    continue;
                }
                // Finishing with a check this turn broke: send it back, a limited number of times.
                if let Some(failure) = self.check_failure.clone().filter(|_| checked && retries < MAX_CHECK_RETRIES) {
                    retries += 1;
                    self.send(Ev::Warn("the check still fails, so the model is asked to fix it".into()));
                    self.messages.push(json!({"role": "user", "content": format!(
                        "[harness] You finished, but the automatic check still fails:\n{failure}\n\n\
                         Fix it. If you cannot, say exactly what is wrong and why."
                    )}));
                    continue;
                }
                return Ok(());
            }
            if cut_off {
                self.send(Ev::Error(
                    "reply cut off in the middle of a tool call (output limit or full context): the call was not run".into(),
                ));
            }
            // Every tool call needs an answer, even the ones that are not run.
            for call in &reply.calls {
                let result = if cut_off {
                    CUT_OFF.to_string()
                } else if self.cancelled() {
                    "Not run: the user cancelled.".to_string()
                } else {
                    let outcome = if call.name == "todo" { self.set_plan(call) } else { tools::run(&self.cfg.cwd, &self.cfg.shell, call, &*self) };
                    log_call(call, &outcome);
                    match outcome {
                        Ok(s) => {
                            last_failure = None;
                            s
                        }
                        Err(e) => {
                            self.send(Ev::Warn(format!("{} failed: {e}", call.name)));
                            let mut msg = format!("error: {e}");
                            // The exact same call failing again means the model is stuck in a loop.
                            let this = (call.name.clone(), call.args.clone());
                            if last_failure.as_ref() == Some(&this) {
                                msg.push_str(
                                    "\nThis is the same call, with the same arguments, that just failed. Do not \
                                     send it again: read the file again, change the arguments, or try another way.",
                                );
                            }
                            last_failure = Some(this);
                            msg
                        }
                    }
                };
                let wrote = matches!(call.name.as_str(), "edit_file" | "write_file")
                    && (result.starts_with("edited ") || result.starts_with("wrote "));
                changed |= wrote;
                self.messages.push(json!({"role": "tool", "tool_call_id": call.id, "content": tools::truncate(&result)}));
            }
            if self.cancelled() {
                self.send(Ev::Warn("cancelled".into()));
                self.discard_queued();
                return Ok(());
            }
            if cut_off {
                return Ok(());
            }
            // After file changes, the check's result rides along with the last tool result.
            if changed {
                if let Some(report) = self.run_check() {
                    checked = true;
                    if let Some(last) = self.messages.last_mut() {
                        let text = last["content"].as_str().unwrap_or("").to_string();
                        last["content"] = json!(format!("{text}\n\n{report}"));
                    }
                }
            }
            // The model sees messages sent while it worked alongside these tool results.
            self.deliver_queued();
        }
        self.send(Ev::Warn(format!("stopped after {MAX_ROUNDS} tool rounds")));
        Ok(())
    }

    /// Sends the conversation and streams the reply as events, collecting its text and tool calls.
    fn stream(&self) -> Res<Reply> {
        let mut body = json!({
            "model": self.cfg.model,
            "messages": self.messages,
            "tools": tools::specs(&self.cfg.shell),
            "stream": true,
            "stream_options": {"include_usage": true},
            "max_tokens": self.reply_limit(),
        });
        // While the plan has open steps, show it last. It is sent with this request only, never stored, so
        // the conversation (and the server's cache of it) isn't filled with old copies.
        if let Some(reminder) = todo::reminder(&self.plan) {
            if let Some(m) = body["messages"].as_array_mut() {
                m.push(json!({"role": "user", "content": reminder}));
            }
        }
        // Sampling from the Qwen3.6 model card: its "precise coding" set when thinking, its instruct set otherwise.
        // presence_penalty stays 0 in both: it pushes away from tokens already used, and code repeats names.
        let (temperature, top_p) = if self.shared.think.load(Relaxed) { (0.6, 0.95) } else { (0.7, 0.8) };
        body["temperature"] = json!(temperature);
        body["top_p"] = json!(top_p);
        body["top_k"] = json!(20);
        body["min_p"] = json!(0.0);
        body["presence_penalty"] = json!(0.0);
        body["chat_template_kwargs"] = json!({"preserve_thinking": self.shared.preserve.load(Relaxed)});
        if !self.shared.think.load(Relaxed) {
            body["reasoning_effort"] = json!("none");
        } else if let budget @ 1.. = self.shared.think_budget.load(Relaxed) {
            body["thinking_budget"] = json!(budget);
        }
        let resp = self.cfg.post("/chat/completions").send(body.to_string())?;

        let mut reply = Reply::default();
        for line in BufReader::new(resp.into_body().into_reader()).lines() {
            if self.cancelled() {
                // Dropping the response closes the connection, which stops generation on the server.
                reply.cancelled = true;
                reply.calls.clear();
                break;
            }
            let line = line?;
            let Some(data) = line.strip_prefix("data:").map(str::trim) else { continue };
            if data == "[DONE]" {
                break;
            }
            let v: Value = serde_json::from_str(data)?;
            if let Some(err) = v.get("error") {
                return Err(format!("server: {err}").into());
            }
            if !v["usage"].is_null() {
                reply.usage = v["usage"].clone();
            }
            let choice = &v["choices"][0];
            if let Some(f) = choice["finish_reason"].as_str() {
                reply.finish = f.to_string();
            }
            let delta = &choice["delta"];
            if let Some(r) = delta["reasoning_content"].as_str().filter(|s| !s.is_empty()) {
                reply.reasoning.push_str(r);
                self.send(Ev::Reasoning(r.to_string()));
            }
            if let Some(t) = delta["content"].as_str().filter(|s| !s.is_empty()) {
                reply.content.push_str(t);
                self.send(Ev::Text(t.to_string()));
            }
            for tc in delta["tool_calls"].as_array().into_iter().flatten() {
                let i = tc["index"].as_u64().unwrap_or(0) as usize;
                while reply.calls.len() <= i {
                    reply.calls.push(ToolCall::default());
                }
                let c = &mut reply.calls[i];
                if let Some(id) = tc["id"].as_str() {
                    c.id = id.to_string();
                }
                if let Some(n) = tc["function"]["name"].as_str().filter(|s| !s.is_empty()) {
                    // Arguments can take a long time to stream (a whole file for write_file), so say what is coming.
                    if c.name.is_empty() {
                        self.send(Ev::Notice(format!("preparing {n} …")));
                    }
                    c.name.push_str(n);
                }
                if let Some(a) = tc["function"]["arguments"].as_str() {
                    c.args.push_str(a);
                }
            }
        }
        Ok(reply)
    }
}

impl Ui for Agent {
    fn show(&self, ev: Ev) {
        self.send(ev);
    }

    fn approve(&self) -> Option<String> {
        if self.shared.yolo.load(Relaxed) {
            return None;
        }
        self.send(Ev::NeedApproval);
        loop {
            match self.rx.recv() {
                Ok(ToAgent::Answer(a)) => return a,
                // Typed during an approval prompt without answering it: keep it for the next model call.
                Ok(ToAgent::User(text)) => self.queued.borrow_mut().push(text),
                Ok(_) => continue,
                Err(_) => return Some(DECLINED.into()),
            }
        }
    }
}

/// The system prompt's text. Placeholders such as {model} are filled in by `system_prompt`.
const PROMPT: &str = include_str!("prompt.md");

/// Replaces each `{key}` in `template` with its value. Text in braces that is not a key is left alone.
fn fill(template: &str, values: &[(&str, String)]) -> String {
    values.iter().fold(template.to_string(), |s, (k, v)| s.replace(&format!("{{{k}}}"), v))
}

/// This computer's name, for the prompt.
fn host_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| Command::new("hostname").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()))
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "the user's computer".into())
}

fn os_name() -> &'static str {
    match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        other => other,
    }
}

fn prompt_values(cfg: &Config, info: &ServerInfo) -> Vec<(&'static str, String)> {
    let host = host_name();
    let os = os_name();
    // The GPU name comes from this machine, so it only describes the server when the server is here too.
    let gpu = info.gpu.as_deref().filter(|_| cfg.local_server()).map(|g| format!(" on its {g} GPU")).unwrap_or_default();
    let place = if cfg.local_server() {
        format!("You run on {host}, the user's own {os} computer, served by RustingStrata, a local inference engine, at {}{gpu}.", cfg.url)
    } else {
        format!(
            "You are served by RustingStrata, a local inference engine, at {}, a computer on the user's own network. \
Your tools work on {host}, the user's {os} computer, where the files are.",
            cfg.url
        )
    };
    let ctx = if info.max_ctx > 0 { format!("{} tokens", info.max_ctx) } else { "a fixed number of tokens".into() };
    let reply = if info.max_ctx > 0 { MAX_TOKENS.min(info.max_ctx / 4) } else { MAX_TOKENS };
    vec![
        ("model", info.model.clone()),
        ("place", place),
        ("shell", cfg.shell.prompt_note().to_string()),
        ("date", today()),
        ("cwd", cfg.cwd.display().to_string()),
        ("reply", reply.to_string()),
        ("ctx", ctx),
    ]
}

fn system_prompt(cfg: &Config, info: &ServerInfo) -> String {
    let mut s = fill(PROMPT.trim_end(), &prompt_values(cfg, info));
    if let Some(check) = &cfg.check {
        s.push_str(&format!(
            "\n\nAfter each step in which you change files, the harness runs `{check}` itself and adds the result to \
your last tool result. You do not need to run it. If it fails, fixing it comes before anything else."
        ));
    }
    if let Ok(notes) = std::fs::read_to_string(cfg.cwd.join("AGENTS.md")) {
        s.push_str("\n\n# Project notes from AGENTS.md in the working directory\n\n");
        s.push_str(&notes);
    }
    s
}

/// Appends each tool call's raw arguments and the start of its result to %TEMP%\harness-tools.log, to debug
/// what the model actually sent.
fn log_call(call: &ToolCall, outcome: &Res<String>) {
    use std::io::Write;
    let clip = |s: &str, n: usize| -> String {
        if s.chars().count() <= n { s.to_string() } else { format!("{}… ({} chars)", s.chars().take(n).collect::<String>(), s.chars().count()) }
    };
    let result = match outcome {
        Ok(s) => clip(s, 300),
        Err(e) => format!("ERROR {e}"),
    };
    let line = format!("{} {}\n  args: {}\n  => {}\n\n", today(), call.name, clip(&call.args, 4000), result);
    let path = std::env::temp_dir().join("harness-tools.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Today's UTC date as YYYY-MM-DD (days-from-civil inverse, no date crate needed).
fn today() -> String {
    let days = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() / 86_400).unwrap_or(0) as i64;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A typo in prompt.md, like {modle}, would otherwise reach the model as literal text.
    #[test]
    fn prompt_placeholders_are_all_filled() {
        let cfg = Config {
            url: "http://x/v1".into(),
            model: "m".into(),
            cwd: PathBuf::from("."),
            check: None,
            shell: Shell::PowerShell,
            api_key: None,
        };
        let info = ServerInfo { model: "TestModel".into(), max_ctx: 1000, gpu: None };
        let values = prompt_values(&cfg, &info);
        let known: Vec<&str> = values.iter().map(|(k, _)| *k).collect();
        for (i, _) in PROMPT.match_indices('{') {
            let Some(len) = PROMPT[i + 1..].find('}') else { continue };
            let word = &PROMPT[i + 1..i + 1 + len];
            if !word.is_empty() && word.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                assert!(known.contains(&word), "prompt.md uses {{{word}}}, which prompt_values doesn't fill in");
            }
        }
        let prompt = fill(PROMPT, &values);
        assert!(prompt.starts_with("You are TestModel") && prompt.contains("on the user's own network"), "{prompt}");
    }
}
