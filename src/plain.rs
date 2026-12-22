//! Line-based frontend, used when input is piped or with --plain. Handy for scripted tests:
//!   printf 'what is 2+2?\n/quit\n' | ./target/debug/harness.exe --plain

use crate::Res;
use crate::agent::{Config, DECLINED, Ev, ServerInfo, Shared, ToAgent, decline_with, set_think};
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Receiver, Sender};

struct Out {
    color: bool,
    mid_line: bool,
}

impl Out {
    fn c(&self, code: &'static str) -> &'static str {
        if self.color { code } else { "" }
    }

    /// Streamed text: no newline added.
    fn stream(&mut self, code: &'static str, s: &str) {
        print!("{}{s}{}", self.c(code), self.c("\x1b[0m"));
        self.mid_line = !s.ends_with('\n');
        io::stdout().flush().ok();
    }

    /// A whole line, starting on a fresh line.
    fn line(&mut self, code: &'static str, s: &str) {
        if self.mid_line {
            println!();
        }
        println!("{}{s}{}", self.c(code), self.c("\x1b[0m"));
        self.mid_line = false;
    }
}

const DIM: &str = "\x1b[2m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";

fn read_line() -> Option<String> {
    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim().to_string()),
    }
}

pub fn run(cfg: &Config, info: &ServerInfo, shared: &Shared, tx: &Sender<ToAgent>, rx: &Receiver<Ev>) -> Res<()> {
    let mut out = Out { color: io::stdout().is_terminal(), mid_line: false };
    out.line("", &format!("harness · {} · cwd {}", info.model, cfg.cwd.display()));
    if let Some(offline) = crate::offline::summary() {
        out.line("", &offline);
    }
    loop {
        print!("\n> ");
        io::stdout().flush().ok();
        let Some(input) = read_line() else { break };
        match input.as_str() {
            "" => continue,
            "/quit" | "/exit" => break,
            "/reset" => {
                let _ = tx.send(ToAgent::Reset);
                out.line(DIM, "new conversation");
                continue;
            }
            "/yolo" => {
                let on = !shared.yolo.load(Relaxed);
                shared.yolo.store(on, Relaxed);
                out.line(DIM, &format!("auto-approve {}", if on { "on" } else { "off" }));
                continue;
            }
            "/preserve" => {
                let on = !shared.preserve.load(Relaxed);
                shared.preserve.store(on, Relaxed);
                out.line(DIM, &format!("preserve reasoning {}", if on { "on" } else { "off" }));
                continue;
            }
            _ => {}
        }
        if let Some(arg) = input.strip_prefix("/think").filter(|r| r.is_empty() || r.starts_with(' ')) {
            match set_think(shared, Some(arg.trim()).filter(|a| !a.is_empty())) {
                Ok(msg) => out.line(DIM, &msg),
                Err(e) => out.line(YELLOW, &e),
            }
            continue;
        }
        let msg = if input == "/compact" { ToAgent::Compact } else { ToAgent::User(input) };
        tx.send(msg).map_err(|_| "the agent thread stopped")?;
        loop {
            match rx.recv().map_err(|_| "the agent thread stopped")? {
                Ev::Reasoning(s) => out.stream(DIM, &s),
                Ev::Text(s) => out.stream("", &s),
                Ev::ToolCall(s) => out.line(YELLOW, &s),
                Ev::Diff { old, new } => {
                    old.lines().for_each(|l| out.line(RED, &format!("- {l}")));
                    new.lines().for_each(|l| out.line(GREEN, &format!("+ {l}")));
                }
                Ev::ToolOutput(s) => s.lines().for_each(|l| out.line(DIM, &format!("  {l}"))),
                Ev::Notice(s) => out.line(DIM, &s),
                Ev::Preparing(_) => {}
                Ev::Warn(s) => out.line(YELLOW, &s),
                Ev::Error(s) => out.line(RED, &format!("error: {s}")),
                Ev::Usage { prompt, generated, secs } => {
                    out.line(DIM, &format!("[context {prompt} tok · generated {generated} tok in {secs:.1}s]"))
                }
                Ev::NeedApproval { origin, id } => {
                    if out.mid_line {
                        println!();
                    }
                    let who = if origin.is_empty() { String::new() } else { format!("subagent {origin}: ") };
                    print!("{who}allow? [y]es / [a]lways / [n]o, or type what to do instead: ");
                    io::stdout().flush().ok();
                    out.mid_line = false;
                    let answer = match read_line() {
                        None => Some(DECLINED.to_string()),
                        Some(a) => match a.to_lowercase().as_str() {
                            "y" | "yes" => None,
                            "a" | "always" => {
                                shared.yolo.store(true, Relaxed);
                                None
                            }
                            "" | "n" | "no" => Some(DECLINED.to_string()),
                            _ => Some(decline_with(&a)),
                        },
                    };
                    // Answer through Shared, not the agent inbox: a blocked main agent
                    // cannot drain its inbox until this approval returns.
                    shared.resolve(&id, answer);
                }
                Ev::TurnDone => {
                    if out.mid_line {
                        println!();
                        out.mid_line = false;
                    }
                    break;
                }
                Ev::Todo(text) => text.lines().for_each(|l| out.line(DIM, &format!("  {l}"))),
                Ev::SubagentNew(id) => out.line(DIM, &format!("subagent {id} spawned")),
                Ev::SubagentMessage { id, text } => out.line(DIM, &format!("[subagent {id}] {text}")),
                Ev::SubagentResult { id, result } => out.line(YELLOW, &format!("subagent {id} done: {result}")),
                Ev::SubagentKilled(id) => out.line(YELLOW, &format!("subagent {id} killed")),
            }
        }
    }
    Ok(())
}
