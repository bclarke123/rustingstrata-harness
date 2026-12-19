# Project Memory

## About this file

This file contains important context about the project that you should remember
across sessions. Read it at the start of every session.

## Project: harness

A terminal coding agent written in Rust. It runs locally on the user's machine,
talking to RustingStrata (a local LLM server) at http://127.0.0.1:8080/v1.

### Layout
- `src/main.rs`: arguments and startup
- `src/agent.rs`: agent thread, system prompt, tool loop, context compaction
- `src/prompt.md`: system prompt as plain text
- `src/tools.rs`: tool definitions and implementations
- `src/edit.rs`: edit_file logic
- `src/todo.rs`: todo tool plan
- `src/tui.rs`: ratatui full-screen interface
- `src/plain.rs`: line-based mode
- `src/server.rs`: health checks and server management

### Working rules
- Never change files with run_shell — use edit_file and write_file only
- Change files in small steps
- Prefer the simplest design that handles the cases
- After each change, run `cargo build` and fix every error and warning
- Tests must call the code under test, not check constants
- Never run `cargo build --release` (Windows file locking)
- Test in plain mode: `printf '...\n' | ./target/debug/harness.exe --plain --no-serve --yolo`
- Commit with `git add -A; git commit -m "message"`
