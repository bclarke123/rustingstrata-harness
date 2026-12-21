//! Finding the server, and starting RustingStrata when it isn't running.

use crate::Res;
use crate::agent::ServerInfo;
use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Defaults for starting the server; HARNESS_STRATA and HARNESS_PRESET override them.
const STRATA_EXE: &str = r"C:\Users\jamin\src\offline\RustingStrata\target\release\rustingstrata.exe";
const STRATA_PRESET: &str = r"C:\Users\jamin\src\offline\qwen36-q4.toml";
/// Loading can include a first-run CUDA kernel compile, which takes minutes.
const LOAD_TIMEOUT: Duration = Duration::from_secs(600);

/// "http://127.0.0.1:8080/v1" → "http://127.0.0.1:8080"
fn base(url: &str) -> &str {
    url.trim_end_matches('/').trim_end_matches("/v1")
}

/// Why a request to the server failed.
#[derive(Debug, PartialEq)]
enum Fail {
    /// Nothing answered: no server at that address.
    Unreachable,
    /// A server answered with this HTTP status.
    Status(u16),
    /// A server answered, but not with JSON.
    Garbled,
}

fn get_json(url: &str, key: Option<&str>) -> Result<Value, Fail> {
    let mut req = ureq::get(url);
    if let Some(key) = key {
        req = req.header("Authorization", &format!("Bearer {key}"));
    }
    match req.call() {
        Ok(resp) => resp.into_body().read_to_string().ok().and_then(|b| serde_json::from_str(&b).ok()).ok_or(Fail::Garbled),
        Err(ureq::Error::StatusCode(code)) => Err(Fail::Status(code)),
        Err(_) => Err(Fail::Unreachable),
    }
}

fn health(url: &str, key: Option<&str>) -> Result<Value, Fail> {
    get_json(&format!("{}/health", base(url)), key)
}

fn ready(url: &str, key: Option<&str>) -> bool {
    health(url, key).is_ok_and(|h| h["status"] == "ok")
}

pub fn info(url: &str, key: Option<&str>) -> ServerInfo {
    let model = get_json(&format!("{url}/models"), key)
        .ok()
        .and_then(|v| v["data"][0]["id"].as_str().map(String::from))
        .unwrap_or_else(|| "local model".into());
    // RustingStrata reports its window in /health; llama.cpp's llama-server in /props.
    let max_ctx = health(url, key)
        .ok()
        .and_then(|h| h["max_context"].as_u64())
        .or_else(|| {
            get_json(&format!("{}/props", base(url)), key).ok().and_then(|p| p["default_generation_settings"]["n_ctx"].as_u64())
        })
        .unwrap_or(0);
    ServerInfo { model, max_ctx, gpu: gpu_name() }
}

fn gpu_name() -> Option<String> {
    let out = Command::new("nvidia-smi").args(["--query-gpu=name", "--format=csv,noheader"]).output().ok()?;
    let name = String::from_utf8_lossy(&out.stdout).lines().next()?.trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// Returns once the server answers /health with "ok". When nothing answers and the address is this machine,
/// starts RustingStrata first.
pub fn ensure_running(url: &str, key: Option<&str>, local: bool) -> Res<()> {
    match health(url, key) {
        Ok(h) if h["status"] == "ok" => return Ok(()),
        Ok(_) => {
            println!("the server at {url} is still loading");
            return wait(url, key, None);
        }
        Err(Fail::Status(401 | 403)) => {
            return Err(format!(
                "the server at {url} refused the request: it needs an API key. Pass --api-key KEY or set HARNESS_API_KEY."
            )
            .into());
        }
        Err(Fail::Status(code)) => return Err(format!("the server at {url} answered /health with HTTP {code}").into()),
        Err(Fail::Garbled) => return Err(format!("something at {url} answered, but it isn't a RustingStrata server").into()),
        Err(Fail::Unreachable) if !local => {
            return Err(format!("nothing answers at {url}. Start the server on that computer, or check --url.").into());
        }
        Err(Fail::Unreachable) => {}
    }
    let exe = PathBuf::from(std::env::var("HARNESS_STRATA").unwrap_or_else(|_| STRATA_EXE.into()));
    let preset = std::env::var("HARNESS_PRESET").unwrap_or_else(|_| STRATA_PRESET.into());
    if !exe.exists() {
        return Err(format!(
            "nothing answers at {url}, and RustingStrata is not at {}. Start a server yourself, set HARNESS_STRATA, \
             or check --url.",
            exe.display()
        )
        .into());
    }
    let addr = base(url).trim_start_matches("http://").to_string();
    let log_path = std::env::temp_dir().join("harness-rustingstrata.log");
    let log = std::fs::File::create(&log_path)?;

    let mut cmd = Command::new(&exe);
    cmd.args(["serve", "--preset", &preset, "--gpu", "--addr", &addr])
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // CUDA 13 keeps NVRTC in bin\x64, where RustingStrata does not look.
    if std::env::var_os("STRATA_NVRTC").is_none() {
        if let Some(cuda) = std::env::var_os("CUDA_PATH") {
            let dll = PathBuf::from(cuda).join(r"bin\x64\nvrtc64_130_0.dll");
            if dll.exists() {
                cmd.env("STRATA_NVRTC", dll);
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let child = cmd.spawn()?;
    println!("started RustingStrata (pid {}); its log is {}", child.id(), log_path.display());
    wait(url, key, Some(child))
}

fn wait(url: &str, key: Option<&str>, mut child: Option<Child>) -> Res<()> {
    let start = Instant::now();
    print!("loading the model");
    while start.elapsed() < LOAD_TIMEOUT {
        if let Some(c) = child.as_mut() {
            if let Some(status) = c.try_wait()? {
                println!();
                return Err(format!("RustingStrata stopped while loading ({status}); see its log").into());
            }
        }
        if ready(url, key) {
            println!(" ready after {}s", start.elapsed().as_secs());
            return Ok(());
        }
        print!(".");
        std::io::stdout().flush().ok();
        thread::sleep(Duration::from_secs(2));
    }
    println!();
    Err(format!("the server was not ready after {}s", LOAD_TIMEOUT.as_secs()).into())
}
