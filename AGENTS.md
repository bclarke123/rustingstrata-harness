# Notes for the agent working on this project

This is harness, a terminal coding agent written in Rust. It talks to RustingStrata, a local LLM server, at
http://127.0.0.1:8080/v1. You are running inside a built copy of this program, so here you are working on your
own harness.

## Layout

- `src/main.rs`: arguments and startup; picks the TUI or plain mode.
- `src/agent.rs`: the agent thread. System prompt, streaming `/chat/completions`, the tool loop, context
  compaction, and subagents (each a separate agent thread, managed in `spawn_subagent` etc.). It sends `Ev`
  events to the frontend and receives `ToAgent` messages from it.
- `src/prompt.md`: the system prompt, as plain text. `{model}`, `{cwd}` and the other placeholders are filled in by
  `prompt_values` in `agent.rs`; a test checks that every placeholder is one it knows.
- `src/tools.rs`: the tool definitions (`specs`) and their implementations (`run`). Guardrails live here:
  tool results are capped at 30,000 bytes, `find_files`/`tree` skip `.git`, `target`, `node_modules`, and
  `write_file` refuses to overwrite a file over 300 lines unless `force` is set.
- `src/edit.rs`: how edit_file finds old_string, including its fallbacks.
- `src/todo.rs`: the todo tool's plan. The plan lives in the agent, not in a file.
- `src/md.rs`: minimal markdown rendering for the TUI (headings, lists, code blocks, inline styles).
- `src/shell.rs`: the shell behind `run_shell` — Git Bash by default, PowerShell 5.1 via `--shell powershell`;
  `HARNESS_BASH` names a bash binary. Error hints translate shell complaints (e.g. ": command not found").
- `src/tui.rs`: the ratatui full-screen interface.
- `src/plain.rs`: line-based mode, used when stdin or stdout is not a terminal, or with `--plain`.
- `src/server.rs`: health checks, and starting RustingStrata when nothing answers. Its default exe/preset paths
  are hardcoded to this machine (`C:\Users\jamin\src\offline\...`); `HARNESS_STRATA` / `HARNESS_PRESET` override them.
- `src/offline.rs`: the wiki, places, route and map tools, for offline data servers (kiwix-serve, Photon, GraphHopper, mapserve);
  each is offered only when its server answers at startup (`detect`).
- `src/html.rs`: HTML to readable text, for web_fetch and wiki.

To add a tool: add its definition in `specs()` and a match arm in `run()`, both in `tools.rs`.
To show something new in the UI: add an `Ev` variant in `agent.rs`, then handle it in both `tui.rs` and `plain.rs`.

## Flags and environment

`main.rs` parses the flags; `--help` lists them. Notable ones: `--url` (default `http://127.0.0.1:8080/v1`),
`--model`, `--think [N]` (on by default, 2048-token budget), `--yolo`, `--plain`, `--no-serve`, `--ctx N`
(simulate a small context window), `--check [CMD]` (run after file changes; alone, `cargo build --quiet
--message-format short` in a Rust project), `--no-preserve`, `--shell bash|powershell`, `--api-key`.
Environment: `HARNESS_API_KEY` (bearer token), `HARNESS_STRATA`, `HARNESS_PRESET`, `HARNESS_BASH`, and for the
offline tools `HARNESS_KIWIX` (8090), `HARNESS_PHOTON` (2322), `HARNESS_GRAPHHOPPER` (8989), `HARNESS_MAP`
(8070), `HARNESS_NO_BROWSER` (map tool saves without opening a browser).

## Offline data

`offline/` holds the PowerShell setup scripts and configs for the four offline servers, installed under
`D:\offline-data` (see `OFFLINE.md` for the from-scratch setup; ~120 GB of data once downloaded). Start them
with `D:\offline-data\start-offline.ps1`, stop with `-Stop`. `offline/map/index.html` is the map viewer;
`mapserve` itself lives in the sibling `../mapserve` repo.

## Tests and dependencies

61 unit tests across `agent`, `edit`, `html`, `md`, `offline`, `shell`, `todo`, `tools` and `tui` — run
`cargo test` before committing. Dependencies are deliberately few: `globset`, `ratatui` 0.29, `serde_json`,
`ureq` 3, `walkdir`. No async runtime, no HTTP server framework.

## Working rules

- Never change files with run_shell (sed -i, echo >, PowerShell): shell edits are easy to get subtly wrong, and
  they skip the diff the user reviews. If
  edit_file keeps failing, read its error (it shows the nearest lines in the file) and copy old_string from there.
- Change files in small steps with edit_file. Do not rewrite a whole file with write_file: a long reply gets cut
  off at the output limit and the change is lost.
- Prefer the simplest design that handles the cases at hand. If a change needs more than about 150 new lines,
  stop and describe your plan to the user first.
- After each change, run `cargo build` and fix every error and warning before moving on. (If the harness was
  started with `--check`, it runs the build for you and adds the result to your last tool result instead.)
- Tests must call the code under test, not check constants. Run `cargo test` before committing.
- Never run `cargo build --release`. The harness you are running is `target\release\harness.exe`, and Windows
  locks a running program, so the build fails. Debug builds go to `target\debug\harness.exe`.
- Test in plain mode by piping input in, for example:
  `printf 'list the files here\n/quit\n' | ./target/debug/harness.exe --plain --no-serve --yolo`
  `--ctx 6000` makes it act as if the context were small, to test compaction.
  The TUI needs a real terminal and cannot be tested through run_shell; tell the user what to check instead.
- This folder is a git repository. When a change builds and works, commit it:
  `git add -A; git commit -m "what changed"`. If an edit goes wrong, `git diff` shows what changed and
  `git checkout -- <file>` undoes it.
- Keep dependencies few. Add one only when it saves real work.

## Example: how a good change goes

Task: "add a context argument to grep that also shows N lines around each match".

1. Find the code: `grep` for `"grep" =>` with glob `src/*.rs` → `src/tools.rs:279: "grep" => {`.
2. Read only that part: `read_file` on src/tools.rs with offset 275, limit 50. Find where the tool is described the
   same way: `grep` for `f("grep"`.
3. Make one small edit with `edit_file`, copying `old_string` exactly from what you just read. Two places in one file
   go in one call, as an `edits` array.
4. Run `cargo build`. If it fails, read the error, look at the line it names, and fix that one thing. Do not
   rewrite the function.
5. Add or update a test that calls the changed code, then run `cargo test` with `run_shell`.
6. Commit: `git add -A; git commit -m "grep: add context lines"`.
7. Reply in two or three sentences: what changed, and how you checked it.

If `edit_file` says old_string was not found, it shows the nearest lines in the file: copy from those. Don't guess
again. If the same step fails twice, stop and tell the user what is going wrong.
