//! The shell behind run_shell: bash (Git Bash on Windows, /bin/bash elsewhere), or Windows PowerShell 5.1.
//!
//! Bash is the default: models know it far better than PowerShell, and it is the same shell on every machine.

use crate::Res;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub enum Shell {
    Bash(PathBuf),
    PowerShell,
}

/// Mistakes a shell reports in its own words, and what to do instead.
const BASH_HINTS: &[(&str, &str)] = &[(
    ": command not found",
    "That command doesn't exist here. This shell is bash, not PowerShell: use ls, cat, grep, find, sed. \
     For files, prefer the read_file, grep and edit_file tools.",
)];
const POWERSHELL_HINTS: &[(&str, &str)] = &[
    ("is not a valid statement separator", "PowerShell 5.1 has no && or ||. Use `a; b`, or `a; if ($?) { b }` to run b only if a worked."),
    ("The '<' operator is reserved", "PowerShell has no < redirection or << here-documents. Pipe with `Get-Content f | cmd`, or write text with write_file."),
    ("is not recognized as the name of a cmdlet", "No such command in PowerShell 5.1. Equivalents: grep → the grep tool or Select-String; touch → New-Item; rm -rf → Remove-Item -Recurse -Force; which → Get-Command; export X=1 → $env:X = '1'."),
    ("Missing argument in parameter list", "Check the quoting: use single quotes for literal text, and double quotes only where $variables should expand."),
];

impl Shell {
    /// `choice` is --shell's value: "bash", "powershell", or None for the default (bash when it can be found).
    pub fn pick(choice: Option<&str>) -> Result<Shell, String> {
        let missing = "no bash found. On Windows, install Git for Windows, or set HARNESS_BASH to its bin\\bash.exe";
        match choice {
            Some("bash") => find_bash().map(Shell::Bash).ok_or_else(|| missing.to_string()),
            Some("powershell") if cfg!(windows) => Ok(Shell::PowerShell),
            Some("powershell") => Err("--shell powershell is only for Windows".into()),
            Some(other) => Err(format!("--shell takes bash or powershell, not '{other}'")),
            None => match find_bash() {
                Some(p) => Ok(Shell::Bash(p)),
                None if cfg!(windows) => Ok(Shell::PowerShell),
                None => Err(missing.into()),
            },
        }
    }

    /// For the system prompt: which shell it is and how to write for it.
    pub fn prompt_note(&self) -> &'static str {
        match self {
            Shell::Bash(_) if cfg!(windows) => {
                "Shell commands run in Git Bash, a bash for Windows, so use bash syntax. Windows programs such as \
                 cargo and git run as usual. Write paths with forward slashes, like C:/Users/name/project, or relative ones."
            }
            Shell::Bash(_) => "Shell commands run in bash, so use bash syntax.",
            Shell::PowerShell => "Shell commands run in Windows PowerShell 5.1, so use PowerShell syntax.",
        }
    }

    /// run_shell's description for the model.
    pub fn tool_description(&self) -> &'static str {
        match self {
            Shell::Bash(_) => {
                "Run a bash command in the working directory and return its output and exit code. The user \
                 approves each command. To create or change files, use write_file and edit_file rather than shell \
                 commands."
            }
            Shell::PowerShell => {
                "Run a Windows PowerShell 5.1 command in the working directory and return its output and exit code. \
                 The user approves each command. PowerShell is not bash: there is no && or || (use `a; if ($?) { b }`), \
                 no < or << (pipe with Get-Content), and environment variables are $env:NAME. Put literal text in \
                 single quotes. To create or change files, use write_file and edit_file rather than shell commands."
            }
        }
    }

    /// Runs `cmd` in `cwd`. Output, stderr, hints and the exit code come back as one text for the model.
    pub fn run(&self, cwd: &Path, cmd: &str, timeout: Duration) -> Res<String> {
        // The command goes in a script file rather than on the command line, where Windows' quoting rules
        // would mangle its quotes before the shell saw them.
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let (mut command, script, hints) = match self {
            Shell::Bash(bash) => {
                let script = std::env::temp_dir().join(format!("harness-{}-{n}.sh", std::process::id()));
                std::fs::write(&script, cmd)?;
                let mut c = Command::new(bash);
                // Forward slashes: Git Bash reads C:/Users/... but not every backslash path.
                c.args(["--noprofile", "--norc"]).arg(script.to_string_lossy().replace('\\', "/"));
                (c, script, BASH_HINTS)
            }
            Shell::PowerShell => {
                // PowerShell 5.1 writes the OEM code page to a pipe unless told otherwise, and progress bars as
                // noise on stderr. A UTF-8 BOM makes it read the script itself as UTF-8.
                let script = std::env::temp_dir().join(format!("harness-{}-{n}.ps1", std::process::id()));
                let body = format!("[Console]::OutputEncoding = [Text.Encoding]::UTF8; $ProgressPreference = 'SilentlyContinue'\n{cmd}");
                std::fs::write(&script, format!("\u{feff}{body}"))?;
                let mut c = Command::new("powershell");
                c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"]).arg(&script);
                (c, script, POWERSHELL_HINTS)
            }
        };
        let result = execute(&mut command, cwd, timeout, hints);
        let _ = std::fs::remove_file(script);
        result
    }
}

/// Git Bash on Windows (never System32\bash.exe, which is WSL and sees other paths), /bin/bash elsewhere.
/// HARNESS_BASH names another one.
pub fn find_bash() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("HARNESS_BASH").map(PathBuf::from) {
        return p.exists().then_some(p);
    }
    let mut candidates = Vec::new();
    if cfg!(windows) {
        for var in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
            if let Some(dir) = std::env::var_os(var) {
                candidates.push(PathBuf::from(dir).join(r"Git\bin\bash.exe"));
            }
        }
        if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(PathBuf::from(dir).join(r"Programs\Git\bin\bash.exe"));
        }
        // From git on the PATH: ...\Git\cmd\git.exe → ...\Git\bin\bash.exe
        if let Ok(out) = Command::new("where").arg("git").output() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if let Some(root) = Path::new(line.trim()).parent().and_then(Path::parent) {
                    candidates.push(root.join(r"bin\bash.exe"));
                }
            }
        }
    } else {
        candidates.extend(["/bin/bash", "/usr/bin/bash", "/usr/local/bin/bash"].map(PathBuf::from));
    }
    candidates.into_iter().find(|p| p.exists())
}

fn execute(command: &mut Command, cwd: &Path, timeout: Duration, hints: &[(&str, &str)]) -> Res<String> {
    command.current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // Its own process group, so a timeout can stop everything the command started.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn()?;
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
            kill_tree(child.id());
            child.kill().ok();
            child.wait().ok();
            break None;
        }
        thread::sleep(Duration::from_millis(50));
    };
    let Some(status) = status else {
        // A grandchild may still hold the pipes open, so the reader threads are left behind.
        return Ok(format!("timed out after {}s and was stopped", timeout.as_secs()));
    };
    let mut text = String::from_utf8_lossy(&out.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err.join().unwrap_or_default()).into_owned();
    if !stderr.trim().is_empty() {
        text.push_str("\n[stderr]\n");
        text.push_str(&stderr);
    }
    for (needle, hint) in hints {
        if text.contains(needle) {
            text.push_str(&format!("\n[hint] {hint}"));
        }
    }
    text.push_str(&format!("\n[exit code {}]", status.code().unwrap_or(-1)));
    Ok(text)
}

fn kill_tree(pid: u32) {
    if cfg!(windows) {
        let _ = Command::new("taskkill").args(["/T", "/F", "/PID", &pid.to_string()]).output();
    } else {
        let _ = Command::new("kill").args(["-9", &format!("-{pid}")]).output();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash() -> Shell {
        Shell::pick(Some("bash")).expect("these tests need bash")
    }

    #[test]
    fn bash_keeps_quotes_and_runs_and_and() {
        let out = bash().run(&std::env::temp_dir(), r#"echo 'say "hi" now' && echo "it's $((1 + 1))""#, Duration::from_secs(60)).unwrap();
        assert!(out.contains(r#"say "hi" now"#) && out.contains("it's 2") && out.ends_with("[exit code 0]"), "{out}");
    }

    #[test]
    fn bash_reports_exit_codes_and_hints() {
        let out = bash().run(&std::env::temp_dir(), "Get-ChildItem", Duration::from_secs(60)).unwrap();
        assert!(out.contains("[hint] That command doesn't exist here") && out.ends_with("[exit code 127]"), "{out}");
    }

    #[test]
    fn bash_runs_in_the_working_directory() {
        let dir = std::env::temp_dir().join(format!("harness-test-{}-cwd", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("marker.txt"), "here").unwrap();
        let out = bash().run(&dir, "cat marker.txt", Duration::from_secs(60)).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert!(out.starts_with("here"), "{out}");
    }

    #[test]
    fn bash_is_never_wsl() {
        let Shell::Bash(path) = bash() else { unreachable!() };
        assert!(!path.to_string_lossy().to_lowercase().contains("system32"), "{}", path.display());
    }

    #[cfg(windows)]
    #[test]
    fn powershell_keeps_quotes_and_hints_at_and_and() {
        let ps = Shell::PowerShell;
        let out = ps.run(&std::env::temp_dir(), r#"Write-Output 'say "hi" now'"#, Duration::from_secs(60)).unwrap();
        assert!(out.contains(r#"say "hi" now"#), "{out}");
        let out = ps.run(&std::env::temp_dir(), "echo a && echo b", Duration::from_secs(60)).unwrap();
        assert!(out.contains("[hint] PowerShell 5.1 has no &&"), "{out}");
    }

    #[test]
    fn timeout_stops_the_command() {
        let out = bash().run(&std::env::temp_dir(), "sleep 30", Duration::from_secs(1)).unwrap();
        assert!(out.starts_with("timed out after 1s"), "{out}");
    }
}
