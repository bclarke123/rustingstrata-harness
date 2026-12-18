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
- After each change, run `cargo build` and fix every error and warning before moving on.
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
