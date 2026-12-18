# Notes for the agent working on this project

This is harness, a terminal coding agent written in Rust. It talks to RustingStrata, a local LLM server, at
http://127.0.0.1:8080/v1. You are running inside a built copy of this program, so here you are working on your
own harness.

## Layout

- `src/main.rs`: arguments and startup; picks the TUI or plain mode.
- `src/agent.rs`: the agent thread. System prompt, streaming `/chat/completions`, the tool loop, context
  compaction. It sends `Ev` events to the frontend and receives `ToAgent` messages from it.
- `src/tools.rs`: the tool definitions (`specs`) and their implementations (`run`).
- `src/tui.rs`: the ratatui full-screen interface.
- `src/plain.rs`: line-based mode, used when stdin or stdout is not a terminal, or with `--plain`.
- `src/server.rs`: health checks, and starting RustingStrata when nothing answers.

To add a tool: add its definition in `specs()` and a match arm in `run()`, both in `tools.rs`.
To show something new in the UI: add an `Ev` variant in `agent.rs`, then handle it in both `tui.rs` and `plain.rs`.

## Working rules

- Change files in small steps with edit_file. Do not rewrite a whole file with write_file: a long reply gets cut
  off at the output limit and the change is lost.
- Prefer the simplest design that handles the cases at hand. If a change needs more than about 150 new lines,
  stop and describe your plan to the user first.
- After each step that changes files, the harness runs `cargo build` for you and adds the result to your last
  tool result. When it reports an error or warning, fix that before anything else.
- Tests must call the code under test, not check constants. Run `cargo test` before committing.
- Never run `cargo build --release`. The harness you are running is `target\release\harness.exe`, and Windows
  locks a running program, so the build fails. Debug builds go to `target\debug\harness.exe`.
- Test in plain mode by piping input in, for example:
  `"list the files here`n/quit" | .\target\debug\harness.exe --plain --no-serve --yolo`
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
4. Read the check result at the end of the tool result. If it fails, read the error, look at the line it names, and
   fix that one thing. Do not rewrite the function.
5. Add or update a test that calls the changed code, then run `cargo test` with `run_shell`.
6. Commit: `git add -A; git commit -m "grep: add context lines"`.
7. Reply in two or three sentences: what changed, and how you checked it.

If `edit_file` says old_string was not found, it shows the nearest lines in the file: copy from those. Don't guess
again. If the same step fails twice, stop and tell the user what is going wrong.
