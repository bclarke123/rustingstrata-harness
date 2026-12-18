//! Line-based frontend, used when input is piped or with --plain. Handy for scripted tests:
//!   "what is 2+2?`n/quit" | .\target\debug\harness.exe --plain

use crate::Res;
use crate::agent::{Config, DECLINED, Ev, ServerInfo, Shared, ToAgent, ToAgentSender, decline_with};
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::Receiver;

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

pub fn run(cfg: &Config, info: &ServerInfo, shared: &Shared, tx: &ToAgentSender, rx: &Receiver<Ev>) -> Res<()> {
    let mut out = Out { color: io::stdout().is_terminal(), mid_line: false };
    out.line("", &format!("harness · {} · cwd {}", info.model, cfg.cwd.display()));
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
            "/think" | "/yolo" => {
                let flag = if input == "/think" { &shared.think } else { &shared.yolo };
                let on = !flag.load(Relaxed);
                flag.store(on, Relaxed);
                out.line(DIM, &format!("{} {}", &input[1..], if on { "on" } else { "off" }));
                continue;
            }
            _ => {}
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
                Ev::Warn(s) => out.line(YELLOW, &s),
                Ev::Error(s) => out.line(RED, &format!("error: {s}")),
                Ev::Usage { prompt, generated, secs } => {
                    out.line(DIM, &format!("[context {prompt} tok · generated {generated} tok in {secs:.1}s]"))
                }
                Ev::NeedApproval => {
                    if out.mid_line {
                        println!();
                    }
                    print!("allow? [y]es / [a]lways / [n]o, or type what to do instead: ");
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
                    let _ = tx.send(ToAgent::Answer(answer));
                }
                Ev::TurnDone => {
                    if out.mid_line {
                        println!();
                        out.mid_line = false;
                    }
                    break;
                }
                Ev::Incoming(s) => out.line(DIM, &s),
            }
        }
    }
    Ok(())
}
