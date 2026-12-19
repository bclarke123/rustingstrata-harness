//! Full-screen terminal UI: a scrolling transcript, a status bar and an input line.

use crate::Res;
use crate::agent::{Config, DECLINED, Ev, ServerInfo, Shared, ToAgent, decline_with, set_think};
use crate::md;
use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Position};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use std::io::{self, Write};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

/// Transcript lines kept on screen (before wrapping); older ones scroll away.
const MAX_LINES: usize = 5000;
/// Lines moved per notch of the mouse wheel.
const SCROLL_LINES: usize = 3;
/// The input box grows with its text up to this many rows, then scrolls.
const INPUT_MAX_ROWS: usize = 8;
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Reasoning lines shown under the header while the model is still thinking.
const REASONING_TAIL: usize = 3;
const HELP: &str = "Enter sends (also while it works: the model sees it after its current step) · Shift+Enter adds a newline
Up/Down recall · PgUp/PgDn scroll · Ctrl+End jumps to the bottom · Ctrl+R shows or folds reasoning
Esc cancels the current reply · Ctrl+C cancels, or quits when idle
/think toggles reasoning · /think N caps it at N tokens per reply (0 = no cap) · /yolo auto-approve on/off
/preserve toggles sending earlier reasoning back to the model
/reset new conversation · /compact summarise to free context · /help · /quit";

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    User,
    Assistant,
    Reasoning,
    Tool,
    Output,
    Del,
    Add,
    Info,
    Warn,
    Error,
}

struct Entry {
    kind: Kind,
    text: String,
    /// Streamed pieces; the server sends about one token per piece.
    tokens: usize,
}

#[derive(PartialEq)]
enum State {
    Idle,
    Busy,
    Approval,
}

struct App<'a> {
    info: &'a ServerInfo,
    shared: &'a Shared,
    tx: &'a Sender<ToAgent>,
    entries: Vec<Entry>,
    /// Ctrl+R: show reasoning in full instead of folded to one line.
    show_reasoning: bool,
    input: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    hist_pos: Option<usize>,
    /// Lines scrolled up from the bottom; 0 follows new output.
    scroll_back: usize,
    page: usize,
    state: State,
    busy_since: Instant,
    ctx_used: u64,
    rate: Option<f64>,
    /// Steps done and total in the model's plan.
    plan: Option<(usize, usize)>,
    /// The tool the model is writing a call to, shown by the spinner until the call runs.
    preparing: Option<String>,
    quit: bool,
}

pub fn run(cfg: &Config, info: &ServerInfo, shared: &Shared, tx: &Sender<ToAgent>, rx: &Receiver<Ev>) -> Res<()> {
    let mut app = App {
        info,
        shared,
        tx,
        entries: Vec::new(),
        show_reasoning: false,
        input: Vec::new(),
        cursor: 0,
        history: Vec::new(),
        hist_pos: None,
        scroll_back: 0,
        page: 10,
        state: State::Idle,
        busy_since: Instant::now(),
        ctx_used: 0,
        rate: None,
        plan: None,
        preparing: None,
        quit: false,
    };
    app.push(Kind::Info, format!("harness · {} · cwd {}", info.model, cfg.cwd.display()));
    app.push(Kind::Info, HELP.into());

    // init() enters the alternate screen and raw mode, and restores the terminal on panic.
    let mut terminal = ratatui::init();
    // Enable only button/drag tracking (modes 1000+1002) so mouse moves are not captured
    // and the terminal can still use them for text selection.  Mode 1003 (all events)
    // is deliberately omitted.
    let _ = io::stdout().lock().write_all(b"\x1b[?1000h\x1b[?1002h");
    let _ = io::stdout().lock().flush();
    let result = app.event_loop(&mut terminal, rx);
    let _ = io::stdout().lock().write_all(b"\x1b[?1002l\x1b[?1000l");
    let _ = io::stdout().lock().flush();
    ratatui::restore();
    result
}

impl App<'_> {
    fn event_loop(&mut self, terminal: &mut DefaultTerminal, rx: &Receiver<Ev>) -> Res<()> {
        let mut dirty = true;
        let mut last_draw = Instant::now();
        while !self.quit {
            loop {
                match rx.try_recv() {
                    Ok(ev) => {
                        self.on_event(ev);
                        dirty = true;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Err("the agent thread stopped".into()),
                }
            }
            // Redraw on change, and every 100 ms while busy to move the spinner.
            if dirty || (self.state != State::Idle && last_draw.elapsed() > Duration::from_millis(100)) {
                terminal.draw(|f| self.draw(f))?;
                dirty = false;
                last_draw = Instant::now();
            }
            if event::poll(Duration::from_millis(30))? {
                match event::read()? {
                    Event::Key(k) => self.on_key(k),
                    Event::Mouse(m) => match m.kind {
                        MouseEventKind::ScrollUp => self.scroll_back += SCROLL_LINES,
                        MouseEventKind::ScrollDown => self.scroll_back = self.scroll_back.saturating_sub(SCROLL_LINES),
                        // Mouse moves and clicks change nothing, so they don't need a redraw.
                        _ => continue,
                    },
                    _ => {}
                }
                dirty = true;
            }
        }
        Ok(())
    }

    fn push(&mut self, kind: Kind, text: String) {
        self.entries.push(Entry { kind, text, tokens: 0 });
    }

    /// Streamed text joins the previous entry when it is of the same kind.
    fn stream(&mut self, kind: Kind, s: &str) {
        match self.entries.last_mut() {
            Some(e) if e.kind == kind => {
                e.text.push_str(s);
                e.tokens += 1;
            }
            _ => {
                let s = s.trim_start_matches('\n');
                if !s.is_empty() {
                    self.entries.push(Entry { kind, text: s.to_string(), tokens: 1 });
                }
            }
        }
    }

    fn on_event(&mut self, ev: Ev) {
        if !matches!(ev, Ev::Preparing(_) | Ev::Usage { .. }) {
            self.preparing = None;
        }
        match ev {
            Ev::Preparing(name) => self.preparing = Some(name),
            Ev::Reasoning(s) => self.stream(Kind::Reasoning, &s),
            Ev::Text(s) => self.stream(Kind::Assistant, &s),
            Ev::ToolCall(s) => self.push(Kind::Tool, s),
            Ev::Diff { old, new } => {
                self.push(Kind::Del, old.lines().map(|l| format!("- {l}")).collect::<Vec<_>>().join("\n"));
                self.push(Kind::Add, new.lines().map(|l| format!("+ {l}")).collect::<Vec<_>>().join("\n"));
            }
            Ev::ToolOutput(s) => self.push(Kind::Output, s),
            Ev::Notice(s) => self.push(Kind::Info, s),
            Ev::Warn(s) => self.push(Kind::Warn, s),
            Ev::Error(s) => self.push(Kind::Error, format!("error: {s}")),
            Ev::Usage { prompt, generated, secs } => {
                self.ctx_used = prompt + generated;
                if secs > 0.0 && generated > 0 {
                    self.rate = Some(generated as f64 / secs);
                }
            }
            Ev::NeedApproval => self.state = State::Approval,
            Ev::TurnDone => self.state = State::Idle,
            Ev::Todo(text) => {
                let done = text.lines().filter(|l| l.starts_with("[x]")).count();
                self.plan = Some((done, text.lines().count()));
                self.push(Kind::Tool, "plan".into());
                self.push(Kind::Output, text);
            }
            Ev::SubagentNew(id) => self.push(Kind::Info, format!("subagent {id} spawned")),
            Ev::SubagentMessage { id, text } => self.push(Kind::Output, format!("[subagent {id}] {text}")),
            Ev::SubagentResult { id, result } => self.push(Kind::Warn, format!("subagent {id} done: {result}")),
            Ev::SubagentKilled(id) => self.push(Kind::Warn, format!("subagent {id} killed")),
            }
    }

    // ------------------------------------------------------------ keys

    fn on_key(&mut self, k: KeyEvent) {
        // Windows reports key releases too.
        if k.kind != KeyEventKind::Press {
            return;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('c') if ctrl => {
                if self.state == State::Idle { self.quit = true } else { self.cancel() }
                return;
            }
            KeyCode::Char('r') if ctrl => {
                self.show_reasoning = !self.show_reasoning;
                return;
            }
            KeyCode::Char('d') if ctrl && self.input.is_empty() => {
                self.quit = true;
                return;
            }
            KeyCode::Esc => {
                if self.state == State::Idle { self.clear_input() } else { self.cancel() }
                return;
            }
            KeyCode::PageUp => self.scroll_back += self.page,
            KeyCode::PageDown => self.scroll_back = self.scroll_back.saturating_sub(self.page),
            KeyCode::Up if ctrl => self.scroll_back += 1,
            KeyCode::Down if ctrl => self.scroll_back = self.scroll_back.saturating_sub(1),
            KeyCode::End if ctrl => self.scroll_back = 0,
            _ => {}
        }
        if matches!(k.code, KeyCode::PageUp | KeyCode::PageDown) || (ctrl && matches!(k.code, KeyCode::Up | KeyCode::Down | KeyCode::End)) {
            return;
        }

        // While a tool waits for approval, y / a / n on an empty line answer at once.
        if self.state == State::Approval && self.input.is_empty() {
            if let KeyCode::Char(c) = k.code {
                match c.to_ascii_lowercase() {
                    'y' => return self.answer(None, "allowed"),
                    'a' => {
                        self.shared.yolo.store(true, Relaxed);
                        return self.answer(None, "allowed; auto-approve is now on (/yolo turns it off)");
                    }
                    'n' => return self.answer(Some(DECLINED.into()), "declined"),
                    _ => {}
                }
            }
        }

        // AltGr arrives as Ctrl+Alt on Windows, and types characters.
        let typing = !ctrl || k.modifiers.contains(KeyModifiers::ALT);
        match k.code {
            // Some terminals don't report Shift+Enter, so Alt+Enter works too.
            KeyCode::Enter if k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {
                self.input.insert(self.cursor, '\n');
                self.cursor += 1;
            }
            KeyCode::Enter => self.submit(),
            KeyCode::Char(c) if typing => {
                self.input.insert(self.cursor, c);
                self.cursor += 1;
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.input.remove(self.cursor);
            }
            KeyCode::Delete if self.cursor < self.input.len() => {
                self.input.remove(self.cursor);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.input.len()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.len(),
            KeyCode::Up => self.recall(-1),
            KeyCode::Down => self.recall(1),
            _ => {}
        }
    }

    fn recall(&mut self, step: isize) {
        if self.history.is_empty() {
            return;
        }
        let next = match (self.hist_pos, step < 0) {
            (None, true) => Some(self.history.len() - 1),
            (None, false) => None,
            (Some(p), true) => Some(p.saturating_sub(1)),
            (Some(p), false) => (p + 1 < self.history.len()).then_some(p + 1),
        };
        self.hist_pos = next;
        self.input = next.map(|p| self.history[p].chars().collect()).unwrap_or_default();
        self.cursor = self.input.len();
    }

    fn clear_input(&mut self) {
        self.input.clear();
        self.cursor = 0;
        self.hist_pos = None;
    }

    fn submit(&mut self) {
        let text = self.input.iter().collect::<String>().trim().to_string();
        if text.is_empty() {
            return;
        }
        match self.state {
            State::Busy => {
                self.clear_input();
                self.history.push(text.clone());
                if text.starts_with('/') {
                    // Settings can change mid-turn; anything else waits for the turn to end.
                    let name = text.split_whitespace().next().unwrap_or("");
                    if matches!(name, "/think" | "/yolo" | "/preserve" | "/help") {
                        return self.command(&text);
                    }
                    return self.push(Kind::Warn, format!("{name} works once the current reply is done"));
                }
                self.push(Kind::User, text.clone());
                self.push(Kind::Info, "queued: the model sees this after its current step".into());
                let _ = self.tx.send(ToAgent::User(text));
            }
            State::Approval => {
                self.clear_input();
                self.push(Kind::User, text.clone());
                self.answer(Some(decline_with(&text)), "");
            }
            State::Idle => {
                self.clear_input();
                self.history.push(text.clone());
                self.scroll_back = 0;
                if text.starts_with('/') {
                    return self.command(&text);
                }
                self.push(Kind::User, text.clone());
                self.state = State::Busy;
                self.busy_since = Instant::now();
                let _ = self.tx.send(ToAgent::User(text));
            }
        }
    }

    fn answer(&mut self, answer: Option<String>, note: &str) {
        let _ = self.tx.send(ToAgent::Answer(answer));
        if !note.is_empty() {
            self.push(Kind::Info, note.into());
        }
        self.state = State::Busy;
    }

    fn cancel(&mut self) {
        self.shared.cancel.store(true, Relaxed);
        if self.state == State::Approval {
            self.answer(Some("The user cancelled this action.".into()), "");
        }
        self.push(Kind::Warn, "cancelling …".into());
    }

    fn command(&mut self, text: &str) {
        match text.split_whitespace().next().unwrap_or("") {
            "/quit" | "/exit" => self.quit = true,
            "/reset" => {
                let _ = self.tx.send(ToAgent::Reset);
                self.entries.clear();
                self.ctx_used = 0;
                self.plan = None;
                self.push(Kind::Info, "new conversation".into());
            }
            "/think" => match set_think(self.shared, text.split_whitespace().nth(1)) {
                Ok(msg) => self.push(Kind::Info, msg),
                Err(e) => self.push(Kind::Warn, e),
            },
            "/yolo" => {
                let on = !self.shared.yolo.load(Relaxed);
                self.shared.yolo.store(on, Relaxed);
                self.push(Kind::Info, format!("auto-approve {}", if on { "on" } else { "off" }));
            }
            "/preserve" => {
                let on = !self.shared.preserve.load(Relaxed);
                self.shared.preserve.store(on, Relaxed);
                self.push(Kind::Info, format!("earlier reasoning {} sent back to the model", if on { "is" } else { "is not" }));
            }
            "/compact" => {
                self.state = State::Busy;
                self.busy_since = Instant::now();
                let _ = self.tx.send(ToAgent::Compact);
            }
            "/help" => self.push(Kind::Info, HELP.into()),
            other => self.push(Kind::Warn, format!("unknown command {other}; /help lists them")),
        }
    }

    // ------------------------------------------------------------ drawing

    fn draw(&mut self, f: &mut Frame) {
        let [status, main, input] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(1), Constraint::Length(input_rows(&self.input, f.area().width) + 2)])
                .areas(f.area());

        let para = Paragraph::new(self.transcript()).wrap(Wrap { trim: false });
        let total = para.line_count(main.width);
        let height = main.height as usize;
        let max = total.saturating_sub(height);
        self.scroll_back = self.scroll_back.min(max);
        self.page = height.saturating_sub(2).max(1);
        let top = (max - self.scroll_back).min(u16::MAX as usize) as u16;
        f.render_widget(para.scroll((top, 0)), main);

        f.render_widget(self.status_line(), status);
        self.draw_input(f, input);
    }

    fn transcript(&self) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        for (i, e) in self.entries.iter().enumerate() {
            let (style, first, rest) = match e.kind {
                Kind::User => (Style::new().fg(Color::Cyan).bold(), "› ", "  "),
                Kind::Assistant => (Style::new(), "", ""),
                Kind::Reasoning => (Style::new().fg(Color::DarkGray).italic(), "", ""),
                Kind::Tool => (Style::new().fg(Color::Yellow), "", ""),
                Kind::Output => (Style::new().fg(Color::DarkGray), "  ", "  "),
                Kind::Del => (Style::new().fg(Color::Red), "", ""),
                Kind::Add => (Style::new().fg(Color::Green), "", ""),
                Kind::Info => (Style::new().fg(Color::DarkGray), "", ""),
                Kind::Warn => (Style::new().fg(Color::Yellow), "", ""),
                Kind::Error => (Style::new().fg(Color::Red).bold(), "", ""),
            };
            if i > 0 && matches!(e.kind, Kind::User | Kind::Assistant | Kind::Reasoning | Kind::Tool) {
                out.push(Line::default());
            }
            if e.kind == Kind::Reasoning && !self.show_reasoning {
                // Folded: one header line, plus the last few lines while it is still thinking.
                let live = i + 1 == self.entries.len() && self.state != State::Idle;
                let header = if live {
                    format!("▾ thinking · {} tokens", e.tokens)
                } else {
                    let last = e.text.lines().last().unwrap_or("").trim();
                    if last.is_empty() {
                        format!("▸ thought · Ctrl+R shows")
                    } else {
                        format!("▸ {last} · Ctrl+R shows")
                    }
                };
                out.push(Line::styled(header, style));
                if live {
                    let lines = md::render(e.text.trim_end(), style);
                    out.extend(lines.into_iter().rev().take(REASONING_TAIL).rev());
                }
                continue;
            }
            if matches!(e.kind, Kind::Assistant | Kind::Reasoning) {
                out.extend(md::render(e.text.trim_end(), style));
                continue;
            }
            for (j, l) in e.text.trim_end().split('\n').enumerate() {
                let prefix = if j == 0 { first } else { rest };
                let l = l.trim_end_matches('\r').replace('\t', "    ");
                out.push(Line::styled(format!("{prefix}{l}"), style));
            }
        }
        if out.len() > MAX_LINES {
            out.drain(..out.len() - MAX_LINES);
        }
        out
    }

    fn status_line(&self) -> Line<'static> {
        let dim = Style::new().fg(Color::DarkGray);
        let on_off = |b: bool| if b { "on" } else { "off" };
        let mut spans = vec![Span::styled(format!(" {} ", self.info.model), Style::new().fg(Color::Black).bg(Color::Cyan))];

        let max = self.info.max_ctx;
        let pct = if max > 0 { self.ctx_used * 100 / max } else { 0 };
        let ctx_style = match pct {
            85.. => Style::new().fg(Color::Red).bold(),
            60.. => Style::new().fg(Color::Yellow),
            _ => dim,
        };
        spans.push(Span::styled(format!(" ctx {}/{} ({pct}%)", kilo(self.ctx_used), kilo(max)), ctx_style));
        let think = match (self.shared.think.load(Relaxed), self.shared.think_budget.load(Relaxed)) {
            (false, _) => "off".to_string(),
            (true, 0) => "∞".to_string(),
            (true, n) => kilo(n),
        };
        spans.push(Span::styled(
            format!(" · think {think} · yolo {}", on_off(self.shared.yolo.load(Relaxed))),
            dim,
        ));
        if let Some((done, total)) = self.plan.filter(|(d, t)| d < t) {
            spans.push(Span::styled(format!(" · plan {done}/{total}"), Style::new().fg(Color::Cyan)));
        }
        if let Some(r) = self.rate {
            spans.push(Span::styled(format!(" · {r:.0} tok/s"), dim));
        }
        match self.state {
            State::Busy => {
                let t = self.busy_since.elapsed();
                let frame = SPINNER[(t.as_millis() / 100) as usize % SPINNER.len()];
                let doing = self.preparing.as_ref().map_or("working".to_string(), |n| format!("writing {n} call"));
                spans.push(Span::styled(format!("  {frame} {doing} {}s", t.as_secs()), Style::new().fg(Color::Cyan)));
            }
            State::Approval => spans.push(Span::styled("  waiting for your approval", Style::new().fg(Color::Yellow).bold())),
            State::Idle => {}
        }
        if self.scroll_back > 0 {
            spans.push(Span::styled(format!("  ↑ {} lines up (Ctrl+End)", self.scroll_back), Style::new().fg(Color::Magenta)));
        }
        Line::from(spans)
    }

    fn draw_input(&self, f: &mut Frame, area: ratatui::layout::Rect) {
        let (title, color) = match self.state {
            State::Idle => (" message · Enter sends · Shift+Enter new line · /help ", Color::DarkGray),
            State::Busy => (" working · Esc cancels ", Color::DarkGray),
            State::Approval => (" allow?  y yes · a always · n no · or type what to do instead and press Enter ", Color::Yellow),
        };
        let block = Block::bordered().title(title).border_style(Style::new().fg(color));
        let inner = block.inner(area);
        let (lines, (row, col)) = wrap_input(&self.input, self.cursor, inner.width.max(1) as usize);
        // When the input is taller than the box, keep the cursor's line in view.
        let height = (inner.height as usize).max(1);
        let top = row.saturating_sub(height - 1);
        let shown: Vec<Line> = lines.into_iter().skip(top).take(height).map(Line::raw).collect();
        // The block goes on the paragraph, so the text is drawn inside the border, not under it.
        f.render_widget(Paragraph::new(shown).block(block), area);
        let col = col.min(inner.width.saturating_sub(1) as usize);
        f.set_cursor_position(Position::new(inner.x + col as u16, inner.y + (row - top) as u16));
    }
}

/// Rows of the input box drawn at this width, from 1 up to INPUT_MAX_ROWS.
fn input_rows(input: &[char], width: u16) -> u16 {
    let width = width.saturating_sub(2).max(1) as usize;
    wrap_input(input, 0, width).0.len().clamp(1, INPUT_MAX_ROWS) as u16
}

/// Splits the input into the rows it takes at this width: at each newline, and where a line is too long.
/// Also returns the cursor's (row, column).
fn wrap_input(input: &[char], cursor: usize, width: usize) -> (Vec<String>, (usize, usize)) {
    let width = width.max(1);
    let mut rows = vec![String::new()];
    let mut used = 0; // characters in the last row
    let mut at = None;
    for (i, &c) in input.iter().enumerate() {
        if c != '\n' && used == width {
            rows.push(String::new());
            used = 0;
        }
        if i == cursor {
            at = Some((rows.len() - 1, used));
        }
        if c == '\n' {
            rows.push(String::new());
            used = 0;
        } else {
            rows.last_mut().unwrap().push(c);
            used += 1;
        }
    }
    let at = at.unwrap_or_else(|| {
        // The cursor is after the last character; a full row means it starts the next one.
        if used == width {
            rows.push(String::new());
            (rows.len() - 1, 0)
        } else {
            (rows.len() - 1, used)
        }
    });
    (rows, at)
}

fn kilo(n: u64) -> String {
    if n >= 1000 { format!("{:.1}k", n as f64 / 1000.0) } else { n.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    #[test]
    fn input_wraps_at_newlines_and_width() {
        let (rows, at) = wrap_input(&chars("ab\ncdefg"), 8, 3);
        assert_eq!(rows, ["ab", "cde", "fg"]);
        assert_eq!(at, (2, 2)); // after the g
        assert_eq!(wrap_input(&chars("ab\ncd"), 2, 3).1, (0, 2)); // on the newline
        assert_eq!(wrap_input(&chars("ab\ncd"), 3, 3).1, (1, 0)); // start of the second line
    }

    #[test]
    fn cursor_after_a_full_row_starts_the_next() {
        let (rows, at) = wrap_input(&chars("abc"), 3, 3);
        assert_eq!(rows, ["abc", ""]);
        assert_eq!(at, (1, 0));
        assert_eq!(wrap_input(&[], 0, 3), (vec![String::new()], (0, 0)));
    }

    #[test]
    fn input_box_grows_then_stops() {
        assert_eq!(input_rows(&chars("hi"), 20), 1);
        assert_eq!(input_rows(&chars("a\nb\nc"), 20), 3);
        assert_eq!(input_rows(&chars(&"x\n".repeat(30)), 20), INPUT_MAX_ROWS as u16);
    }
}
