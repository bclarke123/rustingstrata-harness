# harness

A terminal coding agent that talks to a local LLM server (RustingStrata) and helps you write, edit, and debug code — all from your own machine, no cloud.

## What it does

You type a request. The agent reasons about it, calls tools (read files, edit files, run shell commands, search your project), shows you what it's doing, and asks your approval before making changes. With `--check`, it also runs a check command (e.g. `cargo build`) after every file change and feeds the result back to itself so it can fix errors.

It runs in two modes:

- **TUI** — a full-screen ratatui interface with a scrolling transcript, syntax-highlighted markdown, and a status bar.
- **Plain** — a line-based mode for piped input or scripted testing (`--plain`).

## Build

```powershell
cargo build
```

Produces `target\debug\harness.exe`.

## What it needs

A local LLM server speaking the OpenAI-compatible `/chat/completions` API. This project ships with [RustingStrata](https://github.com/RustingStrata), a local inference engine that runs on your own GPU. Harness can also connect to any other compatible server via `--url`.

## Quick start

```powershell
# From the project you want to work on:
.\target\debug\harness.exe
```

If RustingStrata isn't already running, harness starts it automatically. With `--check`, `cargo build --quiet --message-format short` runs after every file change in a Rust project.

### Key flags

| Flag | What it does |
|---|---|
| `--cwd DIR` | Working directory (default: current folder) |
| `--url URL` | Server URL (default: `http://127.0.0.1:8080/v1`) |
| `--model NAME` | Model name to send to the server |
| `--think [N\|LEVEL]` | Enable reasoning mode, cap at N tokens (default 2048; `0` = no cap), or set its level: `low`, `medium`, `high`, `xhigh` (Muse Glimmer). In the session: `/think`, `/think on\|off`, `/think N`, `/think LEVEL` |
| `--yolo` | Auto-approve all commands and file changes |
| `--plain` | Line-based mode (also automatic when stdin/stdout are not terminals) |
| `--no-serve` | Don't start RustingStrata if it's not running |
| `--ctx N` | Act as if the context window were N tokens (for testing compaction) |
| `--check [CMD]` | Run a check after file changes (off by default; alone, `cargo build` in a Rust project) |
| `--no-preserve` | Don't send earlier reasoning back to the model |
| `--shell NAME` | `bash` (default; Git Bash on Windows) or `powershell` for the model's shell commands |
| `--api-key KEY` | Sent to the server as a bearer token; or set `HARNESS_API_KEY` |

## Tools

The agent's tools:

| Tool | Description |
|---|---|
| `read_file` | Read a text file with optional offset and line limit |
| `write_file` | Create or overwrite a file (parent directories created automatically) |
| `edit_file` | Replace text in a file. Supports batched edits in one call. Forgiving: handles escaped quotes, curly quotes, and indentation differences |
| `run_shell` | Run a command in Git Bash, or PowerShell when there is no Bash (with timeout, user approval, and helpful error hints) |
| `list_dir` | List a folder's entries with sizes |
| `find_files` | Glob-based file search (skips `.git`, `target`, `node_modules`) |
| `grep` | Plain-text search across files with glob filtering |
| `tree` | Show a folder tree with file sizes |
| `todo` | Keep a short step-by-step plan for a long task |
| `subagent` | Hand a task to a helper agent |
| `web_fetch` | Fetch a web page as text |

### Offline data

Four more tools are offered when their server answers at startup (the banner lists them). Start the servers with
`D:\offline-data\start-offline.ps1`, stop them with `-Stop`. To set the data and servers up from scratch, see
[OFFLINE.md](OFFLINE.md).

| Tool | Server | Description |
|---|---|---|
| `wiki` | kiwix-serve, `HARNESS_KIWIX` (default `http://127.0.0.1:8090`) | Search and read an offline Wikipedia |
| `places` | Photon, `HARNESS_PHOTON` (default `http://127.0.0.1:2322`) | Places and addresses from OpenStreetMap; nearby search; the address at a point |
| `route` | GraphHopper, `HARNESS_GRAPHHOPPER` (default `http://127.0.0.1:8989`) | Directions by car, on foot or by bike |
| `map` | mapserve (`../mapserve`), `HARNESS_MAP` (default `http://127.0.0.1:8070`) | Shows places, and a route through them, on an offline map in the browser; `HARNESS_NO_BROWSER` saves without opening it |

## Conversation management

- **Context compaction** — when the conversation nears the context window, the agent summarises the earlier exchange and continues from the summary.
- **Cancel** — press `Esc` in the TUI or cancel the reply to stop the current turn.
- **Reset** — `/reset` starts a new conversation; `/compact` forces a summary.
- **Preserve thinking** — by default, earlier reasoning is sent back to the model so it can build on its own thoughts. Toggle with `--no-preserve` or `/preserve`.

## Plain mode

Pipe input for scripted testing:

```bash
printf 'list the files here\n/quit\n' | ./target/debug/harness.exe --plain --no-serve --yolo
```

Use `--ctx 6000` to simulate a small context window and test compaction.

## License

Unlicense — do whatever you want with it.
