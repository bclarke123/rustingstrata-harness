//! harness: a small coding agent for a local OpenAI-compatible server (RustingStrata).
//!
//! The agent runs on its own thread (agent.rs) and talks to a frontend through two channels:
//! the full-screen TUI (tui.rs) in a terminal, or a line-based mode (plain.rs) when input is piped.

mod agent;
mod edit;
mod html;
mod md;
mod offline;
mod plain;
mod server;
mod shell;
mod todo;
mod tools;
mod tui;

use agent::{Config, Shared};
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64};

pub type Res<T> = Result<T, Box<dyn std::error::Error>>;

const USAGE: &str = "usage: harness [--cwd DIR] [--url URL] [--model NAME] [--think] [--yolo] [--plain] [--no-serve]

  --cwd DIR     folder to work in (default: the current folder)
  --url URL     server base URL (default: http://127.0.0.1:8080/v1)
  --think [N|LEVEL]
                turn the model's reasoning on, at most N tokens per reply (default 2048; 0 = no limit; on by default),
                or at LEVEL: low, medium, high or xhigh (Muse Glimmer)
  --yolo        run commands and file changes without asking
  --plain       line-based mode instead of the full-screen UI (automatic when input is piped)
  --no-serve    do not start RustingStrata if the server is not running
  --ctx N       act as if the context window were N tokens (compacts sooner; for testing)
  --check [CMD] after each step that changes files, run CMD and show the model the result
                (off by default; --check alone runs cargo build in a Rust project)
  --no-preserve don't send earlier reasoning back to the model (sent by default)
  --shell NAME  bash or powershell for run_shell (default: bash; on Windows, Git Bash)
  --api-key KEY sent to the server as a bearer token (or set HARNESS_API_KEY)";

struct Opts {
    cfg: Config,
    think: bool,
    think_budget: u64,
    effort: String,
    preserve: bool,
    yolo: bool,
    plain: bool,
    serve: bool,
    ctx: Option<u64>,
}

fn main() {
    let opts = parse_args().unwrap_or_else(|e| {
        eprintln!("{e}\n\n{USAGE}");
        std::process::exit(2);
    });
    if opts.serve {
        if let Err(e) = server::ensure_running(&opts.cfg.url, opts.cfg.api_key.as_deref(), opts.cfg.local_server()) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
    let mut info = server::info(&opts.cfg.url, opts.cfg.api_key.as_deref());
    if let Some(n) = opts.ctx {
        info.max_ctx = if info.max_ctx > 0 { n.min(info.max_ctx) } else { n };
    }
    let shared = Arc::new(Shared {
        think: AtomicBool::new(opts.think),
        think_budget: AtomicU64::new(opts.think_budget),
        effort: Mutex::new(opts.effort.clone()),
        preserve: AtomicBool::new(opts.preserve),
        yolo: AtomicBool::new(opts.yolo),
        cancel: AtomicBool::new(false),
        ev: Mutex::new(None),
        pending: Mutex::new(std::collections::HashMap::new()),
        next_id: std::sync::atomic::AtomicU64::new(0),
        sub_cancel: Mutex::new(std::collections::HashMap::new()),
    });
    let (tx, rx) = agent::spawn(opts.cfg.clone(), info.clone(), shared.clone());

    let plain = opts.plain || !io::stdin().is_terminal() || !io::stdout().is_terminal();
    let result = if plain {
        plain::run(&opts.cfg, &info, &shared, &tx, &rx)
    } else {
        tui::run(&opts.cfg, &info, &shared, &tx, &rx)
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn parse_args() -> Res<Opts> {
    let mut opts = Opts {
        cfg: Config {
            url: "http://127.0.0.1:8080/v1".into(),
            model: "local".into(),
            cwd: std::env::current_dir()?,
            check: None,
            shell: shell::Shell::PowerShell, // replaced below, once --shell is known
            api_key: std::env::var("HARNESS_API_KEY").ok().filter(|k| !k.is_empty()),
        },
        think: true,
        think_budget: agent::DEFAULT_THINK_BUDGET,
        effort: String::new(),
        preserve: true,
        yolo: false,
        plain: false,
        serve: true,
        ctx: None,
    };
    // None: no check. Some(None): --check alone, so the default for the project. Some(Some(cmd)): --check CMD.
    let mut check: Option<Option<String>> = None;
    let mut shell_choice: Option<String> = None;
    let mut args = std::env::args().skip(1).peekable();
    while let Some(a) = args.next() {
        // --check takes an optional command.
        if a == "--check" {
            check = Some(args.next_if(|s| !s.starts_with("--")));
            continue;
        }
        // --think takes an optional number or level.
        if a == "--think" {
            opts.think = true;
            if let Some(n) = args.peek().and_then(|s| s.parse().ok()) {
                opts.think_budget = n;
                args.next();
            } else if let Some(level) = args.next_if(|s| agent::EFFORTS.contains(&s.as_str())) {
                opts.effort = if level == "auto" { String::new() } else { level };
            }
            continue;
        }
        let mut value = || args.next().ok_or_else(|| format!("{a} needs a value"));
        match a.as_str() {
            "--url" => opts.cfg.url = value()?.trim_end_matches('/').to_string(),
            "--model" => opts.cfg.model = value()?,
            "--cwd" => {
                // canonicalize gives a \\?\ path on Windows, which some tools reject.
                let p = std::fs::canonicalize(value()?)?;
                let s = p.to_string_lossy();
                opts.cfg.cwd = PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s));
            }
            "--yolo" => opts.yolo = true,
            "--plain" => opts.plain = true,
            "--no-serve" => opts.serve = false,
            "--shell" => shell_choice = Some(value()?),
            "--api-key" => opts.cfg.api_key = Some(value()?),
            "--no-preserve" => opts.preserve = false,
            "--ctx" => opts.ctx = Some(value()?.parse().map_err(|_| "--ctx needs a number of tokens")?),
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            _ => return Err(format!("unknown argument: {a}").into()),
        }
    }
    // --check alone means `cargo build` in a Rust project. Short messages save context.
    let cargo = opts.cfg.cwd.join("Cargo.toml").exists();
    opts.cfg.check = match check {
        Some(Some(cmd)) => Some(cmd),
        Some(None) if cargo => Some("cargo build --quiet --message-format short".into()),
        Some(None) => return Err("--check needs a command here: there is no Cargo.toml to default to cargo build".into()),
        None => None,
    };
    opts.cfg.shell = shell::Shell::pick(shell_choice.as_deref())?;
    Ok(opts)
}
