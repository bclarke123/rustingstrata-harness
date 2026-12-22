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
use std::sync::Mutex;
use std::thread;
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Model/tool round trips allowed for one user message.
const MAX_ROUNDS: usize = 250;
/// Tool rounds between reminders of the plan.
const PLAN_EVERY: usize = 6;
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
    /// How hard to think, sent as reasoning_effort while thinking is on (Muse Glimmer: low, medium, high, xhigh).
    /// Empty leaves it to the server.
    pub effort: Mutex<String>,
    /// Send each reply's reasoning back with it (Qwen3.6's "preserve thinking").
    pub preserve: AtomicBool,
    pub yolo: AtomicBool,
    pub cancel: AtomicBool,
    /// Frontend event channel, set once in `spawn`. Any agent thread (main or subagent) can
    /// bubble an approval request straight to the user through it.
    pub ev: Mutex<Option<Sender<Ev>>>,
    /// Approval requests waiting for an answer, keyed by a unique request id (not origin: two
    /// approvals from the same agent/subagent can be pending at once).
    pub pending: Mutex<HashMap<String, (String, Sender<Option<String>>)> >,
    /// Next approval request id.
    pub next_id: AtomicU64,
    /// Per-subagent kill flags, keyed by subagent id. Separate from `cancel`, which is the user's
    /// cancel for the main agent's turn; killing one subagent must not cancel the parent.
    pub sub_cancel: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl Shared {
    /// Asks the user to approve an action. Auto-approves under `--yolo`; otherwise registers a
    /// pending request, sends `Ev::NeedApproval`, and blocks until the frontend answers via
    /// `resolve`. The frontend answers through `Shared` directly, not the agent's inbox, so a
    /// blocked main agent (waiting inside `run_turn`) cannot starve its own approval.
    /// `None` allows, `Some(text)` is the refusal the model sees.
    pub fn request_approval(&self, origin: &str) -> Option<String> {
        if self.yolo.load(Relaxed) {
            return None;
        }
        let id = self.next_id.fetch_add(1, Relaxed).to_string();
        let (tx, rx) = channel::<Option<String>>();
        self.pending.lock().unwrap().insert(id.clone(), (origin.to_string(), tx));
        if let Some(ev) = self.ev.lock().unwrap().as_ref() {
            let _ = ev.send(Ev::NeedApproval { origin: origin.to_string(), id });
        }
        match rx.recv() {
            Ok(a) => a,
            Err(_) => Some(DECLINED.into()),
        }
    }

    /// Delivers a frontend answer to the request waiting under `id`. Returns false if none is waiting.
    pub fn resolve(&self, id: &str, answer: Option<String>) -> bool {
        let Some((_, tx)) = self.pending.lock().unwrap().remove(id) else { return false };
        tx.send(answer).is_ok()
    }

    /// Flags a subagent for killing and declines any of its pending approvals, so a subagent
    /// blocked waiting for approval wakes up instead of hanging.
    pub fn kill_subagent(&self, id: &str) {
        if let Some(flag) = self.sub_cancel.lock().unwrap().get(id) {
            flag.store(true, Relaxed);
        }
        let mut pending = self.pending.lock().unwrap();
        let stale: Vec<String> = pending.iter().filter(|(_, (origin, _))| origin == &id).map(|(k, _)| k.clone()).collect();
        for k in stale {
            if let Some((_, tx)) = pending.remove(&k) {
                let _ = tx.send(Some(DECLINED.into()));
            }
        }
    }
}

pub const DEFAULT_THINK_BUDGET: u64 = 2048;

/// Reasoning levels for "/think LEVEL", as Muse Glimmer names them; "auto" leaves the level to the server.
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "auto"];

/// Applies "/think" (toggle), "/think on|off", "/think N" (on, at most N reasoning tokens; 0 = no limit) or "/think LEVEL"
/// (on, at that level).
pub fn set_think(shared: &Shared, arg: Option<&str>) -> Result<String, String> {
    match arg {
        None => shared.think.store(!shared.think.load(Relaxed), Relaxed),
        Some(on @ ("on" | "off")) => shared.think.store(on == "on", Relaxed),
        Some(level) if EFFORTS.contains(&level) => {
            *shared.effort.lock().unwrap() = if level == "auto" { String::new() } else { level.to_string() };
            shared.think.store(true, Relaxed);
        }
        Some(n) => {
            let n: u64 = n
                .parse()
                .map_err(|_| format!("/think takes a number of tokens or a level ({}), or on/off, not '{n}'", EFFORTS.join(", ")))?;
            shared.think_budget.store(n, Relaxed);
            shared.think.store(true, Relaxed);
        }
    }
    if !shared.think.load(Relaxed) {
        return Ok("reasoning off".into());
    }
    let effort = shared.effort.lock().unwrap().clone();
    let level = if effort.is_empty() { String::new() } else { format!(", level {effort}") };
    Ok(match shared.think_budget.load(Relaxed) {
        0 => format!("reasoning on{level}, no limit"),
        n => format!("reasoning on{level}, up to {n} tokens per reply"),
    })
}

/// Frontend → agent.
pub enum ToAgent {
    User(String),
    Reset,
    Compact,
    /// Spawn a subagent with the given id and task.
    SubagentSpawn(String, String),
    /// Send a message to a subagent by id.
    SubagentSend(String, String),
    /// Kill a subagent by id.
    SubagentKill(String),
}

/// Agent → frontend.
pub enum Ev {
    Reasoning(String),
    Text(String),
    /// A tool call's headline, such as "$ cargo check".
    ToolCall(String),
    Diff { old: String, new: String },
    ToolOutput(String),
    /// The model has started writing a call to this tool; its arguments are still streaming. Shown only
    /// while it lasts, since a long call (a whole file for write_file) can take a while.
    Preparing(String),
    Notice(String),
    Warn(String),
    Error(String),
    Usage { prompt: u64, generated: u64, secs: f64 },
    NeedApproval { origin: String, id: String },
    TurnDone,
    /// The model's plan changed: one line per step, "[x] done", "[>] active", "[ ] pending".
    Todo(String),
    /// A subagent was created with the given id.
    SubagentNew(String),
    /// A subagent sent a message (its output so far).
    SubagentMessage { id: String, text: String },
    /// A subagent finished with a result.
    SubagentResult { id: String, result: String },
    /// A subagent was killed.
    SubagentKilled(String),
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
            rounds_since_plan: 0,
            subagents: RefCell::new(HashMap::new()),
        };
        *agent.shared.ev.lock().unwrap() = Some(agent.tx.clone());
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
                    agent.rounds_since_plan = 0;
                    agent.messages.truncate(1);
                    agent.known_tokens = 0;
                    agent.known_len = 0;
                }
                ToAgent::SubagentSpawn(id, task) => {
                    if let Err(e) = agent.spawn_subagent(id, task) {
                        agent.send(Ev::Error(e.to_string()));
                    }
                }
                ToAgent::SubagentSend(id, msg) => {
                    if let Err(e) = agent.subagent_send(&id, &msg) {
                        agent.send(Ev::Error(e.to_string()));
                    }
                }
                ToAgent::SubagentKill(id) => {
                    if let Err(e) = agent.subagent_kill(&id) {
                        agent.send(Ev::Error(e.to_string()));
                    }
                }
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
    /// Tool rounds since the model last saw its plan.
    rounds_since_plan: usize,
    /// Active subagents: id → (sender to subagent, shared receiver for subagent events).
    subagents: RefCell<HashMap<String, (Sender<String>, Arc<Mutex<Receiver<Ev>>>)>>,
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
    /// when idle; approval answers go through `Shared::resolve` directly, not this inbox.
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

    // ---- subagent management ----

    /// Spawn a new subagent: a new conversation thread with the same config.
    fn spawn_subagent(&self, id: String, task: String) -> Res<String> {
        let (to_sub, _from_sub) = channel::<String>();
        let (to_main, from_main) = channel::<String>();
        let (ev_tx, ev_rx) = channel::<Ev>();
        let ev_rx = Arc::new(Mutex::new(ev_rx));

        // Clone senders for the listener thread (the subagent thread also needs to_sub).
        let to_sub_clone = to_sub.clone();

        // Clone config for the subagent. The subagent gets its own agent thread.
        let sub_cfg = self.cfg.clone();
        let sub_info = self.info.clone();
        // This subagent's own kill flag: killing it must not cancel the parent's turn.
        let sub_cancel = Arc::new(AtomicBool::new(false));
        self.shared.sub_cancel.lock().unwrap().insert(id.clone(), Arc::clone(&sub_cancel));
        let sub_shared = Arc::clone(&self.shared);

        // The subagent's system prompt includes its id so it knows it's a subagent.
        let sub_system = json!({"role": "system", "content": format!(
            "You are a subagent (id: {id}) of the harness coding agent. You run in your own context window. \
            Commands and file changes need the user's approval, bubbled up from you (unless auto-approve is on); \
            a refusal comes back as the tool result. \
            You have the same tools as the main agent. Your job is to complete the task given to you and report \
            back your results. When you are done, say \"[DONE]\" followed by a summary of what you did and the \
            results. Do not call the subagent tools — you are already a subagent."
        )});

        let sub_id = id.clone();
        thread::spawn(move || {
            // The subagent is a simplified agent: it has its own messages and runs turn loops,
            // but receives messages from `from_main` (String) instead of ToAgent.
            let mut messages = vec![sub_system];
            messages.push(json!({"role": "user", "content": task}));

            // Subagent's own Ui impl that sends events back through to_sub.
            struct SubAgentUi {
                tx: Sender<Ev>,
                to_sub: Sender<String>,
                shared: Arc<Shared>,
                id: String,
            }
            impl Ui for SubAgentUi {
                fn show(&self, ev: Ev) {
                    // Bubble the headline of a gated action up to the user, so a NeedApproval that
                    // follows is not a surprise. collect_subagent_messages skips ToolCall for this reason.
                    match &ev {
                        Ev::ToolCall(t) => {
                            if let Some(front) = self.shared.ev.lock().unwrap().as_ref() {
                                let _ = front.send(Ev::SubagentMessage { id: self.id.clone(), text: format!("[tool] {t}") });
                            }
                        }
                        Ev::Diff { old, new } => {
                            // Forward once, here, and drop the Ev::Diff copy below: the subagent
                            // channel has two drainers (listener thread and collect_subagent_messages),
                            // so forwarding both would show the diff twice.
                            if let Some(front) = self.shared.ev.lock().unwrap().as_ref() {
                                let mut text = String::new();
                                for l in old.lines() { text.push_str(&format!("- {l}\n")); }
                                for l in new.lines() { text.push_str(&format!("+ {l}\n")); }
                                let _ = front.send(Ev::SubagentMessage { id: self.id.clone(), text: text.trim_end().to_string() });
                            }
                            return;
                        }
                        _ => {}
                    }
                    self.tx.send(ev).ok();
                }
                fn approve(&self) -> Option<String> {
                    // Gated by yolo, or bubbled up to the user via the shared broker — same as the main agent.
                    self.shared.request_approval(&self.id)
                }
                fn send_to_agent(&self, _msg: ToAgent) -> Result<(), String> {
                    Err("subagents cannot send to agent".into())
                }
            }
            let ui = SubAgentUi { tx: ev_tx, to_sub, shared: Arc::clone(&sub_shared), id: sub_id };

            // Simple turn loop for the subagent.
            loop {
                let mut _changed = false;

                for _round in 0..MAX_ROUNDS {
                    if sub_cancel.load(Relaxed) || sub_shared.cancel.load(Relaxed) {
                        let _ = ui.to_sub.send("[killed]".to_string());
                        return;
                    }
                    // Check for [DONE] in the last assistant message.
                    if let Some(last) = messages.last() {
                        if last["role"] == "assistant" {
                            if let Some(content) = last["content"].as_str() {
                                if content.contains("[DONE]") {
                                    if let Some(pos) = content.find("[DONE]") {
                                        let summary = content[pos + 6..].trim();
                                        let _ = ui.to_sub.send(format!("[done]\n{summary}"));
                                    } else {
                                        let _ = ui.to_sub.send("[done]".to_string());
                                    }
                                    return;
                                }
                            }
                        }
                    }

                    // Stream a reply.
                    let body = json!({
                        "model": sub_cfg.model,
                        "messages": &messages,
                        "tools": tools::specs(&sub_cfg.shell),
                        "stream": true,
                        "stream_options": {"include_usage": true},
                        "max_tokens": if sub_info.max_ctx > 0 { MAX_TOKENS.min(sub_info.max_ctx / 4) } else { MAX_TOKENS },
                        "temperature": 0.7,
                        "top_p": 0.8,
                        "top_k": 20,
                        "min_p": 0.0,
                        "presence_penalty": 0.0,
                    });
                    let resp = match sub_cfg.post("/chat/completions").send(body.to_string()) {
                        Ok(r) => r,
                        Err(e) => {
                            let _ = ui.to_sub.send(format!("[error] server: {e}"));
                            return;
                        }
                    };

                    let mut reply_content = String::new();
                    let mut reply_calls: Vec<(String, String, String)> = Vec::new(); // id, name, args
                    let mut reply_reasoning = String::new();
                    let mut finish = String::new();

                    for line in BufReader::new(resp.into_body().into_reader()).lines() {
                        let line = match line {
                            Ok(l) => l,
                            Err(_) => break,
                        };
                        let Some(data) = line.strip_prefix("data:").map(str::trim) else { continue };
                        if data == "[DONE]" { break; }
                        let Ok(v) = serde_json::from_str::<Value>(data) else { continue };
                        if let Some(err) = v.get("error") {
                            let _ = ui.to_sub.send(format!("[error] server: {err}"));
                            return;
                        }
                        let choice = &v["choices"][0];
                        if let Some(f) = choice["finish_reason"].as_str() {
                            finish = f.to_string();
                        }
                        let delta = &choice["delta"];
                        if let Some(r) = delta["reasoning_content"].as_str().filter(|s| !s.is_empty()) {
                            reply_reasoning.push_str(r);
                            ui.show(Ev::Reasoning(r.to_string()));
                        }
                        if let Some(t) = delta["content"].as_str().filter(|s| !s.is_empty()) {
                            reply_content.push_str(t);
                            ui.show(Ev::Text(t.to_string()));
                        }
                        for tc in delta["tool_calls"].as_array().into_iter().flatten() {
                            let i = tc["index"].as_u64().unwrap_or(0) as usize;
                            while reply_calls.len() <= i {
                                reply_calls.push((String::new(), String::new(), String::new()));
                            }
                            let c = &mut reply_calls[i];
                            if let Some(cid) = tc["id"].as_str() { c.0 = cid.to_string(); }
                            if let Some(n) = tc["function"]["name"].as_str().filter(|s| !s.is_empty()) {
                                if c.1.is_empty() { ui.show(Ev::Preparing(n.to_string())); }
                                c.1.push_str(n);
                            }
                            if let Some(a) = tc["function"]["arguments"].as_str() {
                                c.2.push_str(a);
                            }
                        }
                    }

                    // Build the assistant message.
                    let mut msg = json!({"role": "assistant", "content": reply_content});
                    if !reply_reasoning.is_empty() {
                        msg["reasoning_content"] = json!(reply_reasoning);
                    }
                    // A call the server couldn't parse in the end (see run_turn) is not run.
                    let malformed = !reply_calls.is_empty() && finish == "stop";
                    if malformed {
                        reply_calls.clear();
                    }
                    if !reply_calls.is_empty() {
                        msg["tool_calls"] = reply_calls
                            .iter()
                            .map(|(cid, name, args)| json!({"id": cid, "type": "function", "function": {"name": name, "arguments": args}}))
                            .collect();
                    }
                    messages.push(msg);
                    if malformed {
                        messages.push(json!({"role": "user", "content": malformed_call_note(&reply_content)}));
                        continue;
                    }

                    // Run tool calls.
                    if reply_calls.is_empty() {
                        // No tool calls: turn is done, wait for more input.
                        break;
                    }

                    for (call_id, call_name, call_args) in reply_calls {
                        if sub_cancel.load(Relaxed) || sub_shared.cancel.load(Relaxed) {
                            let _ = ui.to_sub.send("[killed]".to_string());
                            return;
                        }
                        let result = if call_name.is_empty() {
                            "Not run: reply was cut off.".to_string()
                        } else {
                            let call = ToolCall { id: call_id.clone(), name: call_name.clone(), args: call_args };
                            let outcome = match call_name.as_str() {
                                "todo" => {
                                    // Skip todo — subagents don't use plans.
                                    "todo tool is not available in subagents".to_string()
                                }
                                _ => {
                                    match tools::run(&sub_cfg.cwd, &sub_cfg.shell, &call, &ui) {
                                        Ok(s) => s,
                                        Err(e) => {
                                            ui.show(Ev::Warn(format!("{call_name} failed: {e}")));
                                            format!("error: {e}")
                                        }
                                    }
                                }
                            };
                            outcome
                        };
                        let wrote = matches!(call_name.as_str(), "edit_file" | "write_file")
                            && (result.starts_with("edited ") || result.starts_with("wrote "));
                        _changed |= wrote;
                        messages.push(json!({"role": "tool", "tool_call_id": call_id, "content": tools::truncate(&result)}));
                    }
                }
                ui.show(Ev::Warn(format!("stopped after {MAX_ROUNDS} tool rounds")));

                // Wait for a new message from the parent.
                match from_main.recv() {
                    Ok(msg) => {
                        messages.push(json!({"role": "user", "content": msg}));
                    }
                    Err(_) => break, // parent dropped, subagent is done.
                }
            }
        });

        // Store the sender (to_main) so we can send messages to this subagent.
        self.subagents.borrow_mut().insert(id.clone(), (to_main, Arc::clone(&ev_rx)));

        // Start a listener thread for subagent events (progress messages).
        thread::spawn(move || {
            while let Ok(ev) = ev_rx.lock().unwrap().recv() {
                match ev {
                    Ev::Text(t) if !t.is_empty() => {
                        let _ = to_sub_clone.send(format!("[subagent_progress] {t}"));
                    }
                    Ev::Reasoning(r) if !r.is_empty() => {
                        let _ = to_sub_clone.send(format!("[subagent_reasoning] {r}"));
                    }
                    Ev::ToolCall(t) => {
                        let _ = to_sub_clone.send(format!("[subagent_tool] {t}"));
                    }
                    Ev::Notice(n) => {
                        let _ = to_sub_clone.send(format!("[subagent_notice] {n}"));
                    }
                    _ => {}
                }
            }
        });

        self.send(Ev::SubagentNew(id.clone()));
        Ok(format!("Subagent {id} spawned. You can now send it messages with subagent_send, check its status with subagent_status, or kill it with subagent_kill."))
    }

    /// Send a message to a subagent. Returns the subagent id or an error.
    fn subagent_send(&self, id: &str, message: &str) -> Res<String> {
        let senders = self.subagents.borrow();
        let (tx, _) = senders.get(id).ok_or_else(|| format!("no subagent with id '{id}'"))?;
        tx.send(message.to_string()).map_err(|e| format!("failed to send to subagent {id}: {e}"))?;
        Ok(format!("Message sent to subagent {id}"))
    }

    /// Kill a subagent by id.
    fn subagent_kill(&self, id: &str) -> Res<String> {
        let mut senders = self.subagents.borrow_mut();
        if senders.remove(id).is_some() {
            self.shared.kill_subagent(id);
            self.send(Ev::SubagentKilled(id.to_string()));
            Ok(format!("Subagent {id} killed."))
        } else {
            Err(format!("no subagent with id '{id}'").into())
        }
    }

    /// Process any pending subagent messages from the channel. Called at the start of each turn.
    fn collect_subagent_messages(&mut self) {
        let mut senders = self.subagents.borrow_mut();
        let mut done = Vec::new();
        for (id, (_tx, ev_rx)) in senders.iter_mut() {
            while let Ok(ev) = ev_rx.lock().unwrap().try_recv() {
                match ev {
                    Ev::Text(t) if !t.is_empty() => {
                        self.send(Ev::SubagentMessage { id: id.clone(), text: t });
                    }
                    Ev::Reasoning(r) if !r.is_empty() => {
                        self.send(Ev::SubagentMessage { id: id.clone(), text: format!("[thinking] {r}") });
                    }
                    Ev::ToolCall(_) => {} // already forwarded live by SubAgentUi::show
                    Ev::Notice(n) => {
                        self.send(Ev::SubagentMessage { id: id.clone(), text: format!("[notice] {n}") });
                    }
                    Ev::Error(e) => {
                        self.send(Ev::SubagentMessage { id: id.clone(), text: format!("[error] {e}") });
                        done.push(id.clone());
                    }
                    _ => {}
                }
            }
        }
        // Remove completed subagents.
        for id in done {
            senders.remove(&id);
            self.send(Ev::SubagentResult { id: id.clone(), result: "Subagent ended (channel closed).".to_string() });
        }
    }

    /// The todo tool: replaces the plan and shows it.
    fn set_plan(&mut self, call: &ToolCall) -> Res<String> {
        let mut args = tools::parse_args(&call.args)?;
        tools::unwrap_json_strings(&mut args)?;
        self.plan = todo::parse(&args)?;
        let list = todo::render(&self.plan);
        self.send(Ev::Todo(list.clone()));
        Ok(format!("Plan saved:\n{list}"))
    }

    /// While the plan has open steps, repeats it after every few tool rounds, so a long task doesn't lose its
    /// place. It is added to the last tool result and kept there. Anything sent but not kept would make the
    /// next request differ from what the server cached, and it would read the whole conversation again (the
    /// model's linear-attention layers can't be rewound to a shared prefix).
    fn remind_plan(&mut self, calls: &[ToolCall]) {
        self.rounds_since_plan += 1;
        if calls.iter().any(|c| c.name == "todo") {
            // The todo result already shows the plan.
            self.rounds_since_plan = 0;
            return;
        }
        if self.rounds_since_plan < PLAN_EVERY {
            return;
        }
        let (Some(reminder), Some(last)) = (todo::reminder(&self.plan), self.messages.last_mut()) else { return };
        if last["role"] != "tool" {
            return;
        }
        let text = last["content"].as_str().unwrap_or("").to_string();
        last["content"] = json!(format!("{text}\n\n{reminder}"));
        self.rounds_since_plan = 0;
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
            "thinking_budget_tokens": 0,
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
        // Collect any subagent messages that arrived while we were idle.
        self.collect_subagent_messages();
        for _ in 0..MAX_ROUNDS {
            self.compact(false)?;
            let start = Instant::now();
            let mut changed = false;
            let mut reply = self.stream()?;
            let usage = (reply.usage["prompt_tokens"].as_u64(), reply.usage["completion_tokens"].as_u64());
            // RustingStrata streams a call's arguments while they are written, but when it can't parse the finished
            // call it sends the call's text as content and finishes with "stop". What was streamed of such a call
            // (often just "{") is not a call to run.
            let malformed = !reply.calls.is_empty() && reply.finish == "stop";
            if malformed {
                reply.calls.clear();
            }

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
            if malformed {
                self.send(Ev::Warn("the tool call was malformed, so it was not run; the model is asked to send it again".into()));
                self.messages.push(json!({"role": "user", "content": malformed_call_note(&reply.content)}));
                continue;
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
            self.remind_plan(&reply.calls);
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
            // Qwen turns thinking off with reasoning_effort "none". Muse Glimmer has no off level and falls back to
            // its strongest; a zero budget on llama-server ends its thinking before it starts.
            body["reasoning_effort"] = json!("none");
            body["thinking_budget_tokens"] = json!(0);
        } else {
            let effort = self.shared.effort.lock().unwrap().clone();
            if !effort.is_empty() {
                body["reasoning_effort"] = json!(effort);
            }
            if let budget @ 1.. = self.shared.think_budget.load(Relaxed) {
                // RustingStrata reads thinking_budget, llama.cpp's llama-server thinking_budget_tokens.
                body["thinking_budget"] = json!(budget);
                body["thinking_budget_tokens"] = json!(budget);
            }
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
                        self.send(Ev::Preparing(n.to_string()));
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
        self.shared.request_approval("")
    }

    fn send_to_agent(&self, msg: ToAgent) -> Result<(), String> {
        match msg {
            ToAgent::SubagentSpawn(id, task) => {
                self.spawn_subagent(id, task).map_err(|e| e.to_string()).map(|_| ())
            }
            ToAgent::SubagentSend(id, text) => {
                self.subagent_send(&id, &text).map_err(|e| e.to_string()).map(|_| ())
            }
            ToAgent::SubagentKill(id) => {
                self.subagent_kill(&id).map_err(|e| e.to_string()).map(|_| ())
            }
            _ => Err("only subagent_spawn, subagent_send and subagent_kill are supported from tools".into()),
        }
    }
}

/// Tells the model its tool call could not be read, and what looks wrong in it.
fn malformed_call_note(content: &str) -> String {
    let call = content.rfind("<tool_call>").map_or(content, |i| &content[i..]);
    let opened = call.matches("<parameter=").count();
    let closed = call.matches("</parameter>").count();
    let problem = if opened > closed {
        format!("it opens {opened} <parameter=...> but closes only {closed} with </parameter>")
    } else if !call.contains("<function=") {
        "it has no <function=name> line".to_string()
    } else if !call.contains("</function>") {
        "it does not end with </function>".to_string()
    } else if !call.contains("</tool_call>") {
        "it does not end with </tool_call>".to_string()
    } else {
        "something in it is out of place".to_string()
    };
    format!(
        "[harness] Your last tool call could not be read, so it was not run: {problem}. Write every parameter as \
         <parameter=name>, the value on the next lines, then </parameter>; all of them inside <function=name> ... \
         </function>, inside <tool_call> ... </tool_call>. Send the call again. For edit_file, a single path, \
         old_string and new_string is the safest form."
    )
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
        ("global_notes", global_notes_path().map_or("~/.harness/AGENTS.md".into(), |p| p.display().to_string().replace('\\', "/"))),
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
    // Read once, when the session starts: the prompt must not change during a session, or the server's cache
    // of the conversation no longer matches and it reads everything again.
    if let Some(notes) = global_notes_path().and_then(|p| std::fs::read_to_string(p).ok()) {
        s.push_str("\n\n# Notes for every project, from the global AGENTS.md\n\n");
        s.push_str(&notes);
    }
    if let Ok(notes) = std::fs::read_to_string(cfg.cwd.join("AGENTS.md")) {
        s.push_str("\n\n# Project notes from AGENTS.md in the working directory\n\n");
        s.push_str(&notes);
    }
    s
}

/// ~/.harness/AGENTS.md: notes that hold in every project.
fn global_notes_path() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(home).join(".harness").join("AGENTS.md"))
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

    #[test]
    fn think_takes_a_budget_or_a_level() {
        let shared = Shared {
            think: AtomicBool::new(false),
            think_budget: AtomicU64::new(DEFAULT_THINK_BUDGET),
            effort: Mutex::new(String::new()),
            preserve: AtomicBool::new(true),
            yolo: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            ev: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
            sub_cancel: Mutex::new(HashMap::new()),
        };
        assert_eq!(set_think(&shared, Some("low")).unwrap(), "reasoning on, level low, up to 2048 tokens per reply");
        assert_eq!(set_think(&shared, Some("0")).unwrap(), "reasoning on, level low, no limit");
        assert_eq!(set_think(&shared, None).unwrap(), "reasoning off");
        assert_eq!(set_think(&shared, Some("on")).unwrap(), "reasoning on, level low, no limit");
        assert_eq!(set_think(&shared, Some("off")).unwrap(), "reasoning off");
        assert_eq!(set_think(&shared, Some("auto")).unwrap(), "reasoning on, no limit");
        assert!(set_think(&shared, Some("max")).unwrap_err().contains("low, medium, high, xhigh"));
    }

    #[test]
    fn malformed_call_note_names_the_problem() {
        let unclosed = "Let me edit.\n<tool_call>\n<function=edit_file>\n<parameter=path>\nsrc/a.rs\n</parameter>\n\
                        <parameter=edits>\n[]\n</function>\n</tool_call>";
        assert!(malformed_call_note(unclosed).contains("opens 2 <parameter=...> but closes only 1"));
        let no_end = "<tool_call>\n<function=grep>\n<parameter=pattern>\nx\n</parameter>\n</tool_call>";
        assert!(malformed_call_note(no_end).contains("does not end with </function>"));
    }

    fn make_shared(yolo: bool) -> Shared {
        Shared {
            think: AtomicBool::new(false),
            think_budget: AtomicU64::new(DEFAULT_THINK_BUDGET),
            effort: Mutex::new(String::new()),
            preserve: AtomicBool::new(true),
            yolo: AtomicBool::new(yolo),
            cancel: AtomicBool::new(false),
            ev: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
            sub_cancel: Mutex::new(HashMap::new()),
        }
    }

    #[test]
    fn approval_broker_yolo_resolve_and_decline() {
        let shared = make_shared(true);
        assert_eq!(shared.request_approval("sub1"), None, "yolo auto-approves");
        let shared = Arc::new(make_shared(false));
        let (ev_tx, ev_rx) = channel::<Ev>();
        *shared.ev.lock().unwrap() = Some(ev_tx);
        // Two approvals from the same origin at once must not overwrite each other.
        let s1 = Arc::clone(&shared);
        let h1 = thread::spawn(move || s1.request_approval("sub1"));
        let s2 = Arc::clone(&shared);
        let h2 = thread::spawn(move || s2.request_approval("sub1"));
        let mut ids = Vec::new();
        for _ in 0..2 {
            match ev_rx.recv().unwrap() {
                Ev::NeedApproval { origin, id } => { assert_eq!(origin, "sub1"); ids.push(id); }
                _ => panic!("expected NeedApproval"),
            }
        }
        assert_ne!(ids[0], ids[1], "concurrent requests get distinct ids");
        assert!(!shared.resolve("no-such-id", None));
        assert!(shared.resolve(&ids[0], Some("nope".into())));
        assert_eq!(h1.join().unwrap(), Some("nope".into()));
        assert!(shared.resolve(&ids[1], None), "second request still pending after first answered");
        assert_eq!(h2.join().unwrap(), None);
        // Killing a subagent declines its pending approval instead of leaving it hanging.
        let flag = Arc::new(AtomicBool::new(false));
        shared.sub_cancel.lock().unwrap().insert("sub1".into(), Arc::clone(&flag));
        let s3 = Arc::clone(&shared);
        let h3 = thread::spawn(move || s3.request_approval("sub1"));
        let Ev::NeedApproval { id, .. } = ev_rx.recv().unwrap() else { panic!("expected NeedApproval") };
        let _ = id;
        shared.kill_subagent("sub1");
        assert!(flag.load(Relaxed));
        assert_eq!(h3.join().unwrap(), Some(DECLINED.into()));
        // If the reply sender is dropped (frontend/Shared gone), the waiter declines, not hangs.
        let s4 = Arc::clone(&shared);
        let h4 = thread::spawn(move || s4.request_approval("sub1"));
        let Ev::NeedApproval { id, .. } = ev_rx.recv().unwrap() else { panic!("expected NeedApproval") };
        drop(shared.pending.lock().unwrap().remove(&id).map(|(_, tx)| tx));
        assert_eq!(h4.join().unwrap(), Some(DECLINED.into()));
    }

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
