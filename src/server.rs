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

fn get_json(url: &str) -> Option<Value> {
    let body = ureq::get(url).call().ok()?.into_body().read_to_string().ok()?;
    serde_json::from_str(&body).ok()
}

fn health(url: &str) -> Option<Value> {
    get_json(&format!("{}/health", base(url)))
}

fn ready(url: &str) -> bool {
    health(url).is_some_and(|h| h["status"] == "ok")
}

pub fn info(url: &str) -> ServerInfo {
    let model = get_json(&format!("{url}/models"))
        .and_then(|v| v["data"][0]["id"].as_str().map(String::from))
        .unwrap_or_else(|| "local model".into());
    let max_ctx = health(url).and_then(|h| h["max_context"].as_u64()).unwrap_or(0);
    ServerInfo { model, max_ctx, gpu: gpu_name() }
}

fn gpu_name() -> Option<String> {
    let out = Command::new("nvidia-smi").args(["--query-gpu=name", "--format=csv,noheader"]).output().ok()?;
    let name = String::from_utf8_lossy(&out.stdout).lines().next()?.trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// Returns once the server answers /health with "ok", starting RustingStrata first if nothing answers.
pub fn ensure_running(url: &str) -> Res<()> {
    if ready(url) {
        return Ok(());
    }
    if health(url).is_some() {
        println!("the server at {url} is still loading");
        return wait(url, None);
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
    wait(url, Some(child))
}

fn wait(url: &str, mut child: Option<Child>) -> Res<()> {
    let start = Instant::now();
    print!("loading the model");
    while start.elapsed() < LOAD_TIMEOUT {
        if let Some(c) = child.as_mut() {
            if let Some(status) = c.try_wait()? {
                println!();
                return Err(format!("RustingStrata stopped while loading ({status}); see its log").into());
            }
        }
        if ready(url) {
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
