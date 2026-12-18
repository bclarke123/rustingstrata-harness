//! Full-screen terminal UI: a scrolling transcript, a status bar and an input line.

use crate::Res;
use crate::agent::{Config, DECLINED, Ev, ServerInfo, Shared, ToAgent, ToAgentSender, decline_with};
use crate::md;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Position};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

/// Transcript lines kept on screen (before wrapping); older ones scroll away.
const MAX_LINES: usize = 5000;
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const HELP: &str = "Enter sends · Up/Down recall earlier messages · PgUp/PgDn scroll · Ctrl+End jumps to the bottom
Esc cancels the current reply · Ctrl+C cancels, or quits when idle
/reset new conversation · /compact summarise to free context · /think reasoning on/off · /yolo auto-approve on/off
/help · /quit";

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
    tx: &'a ToAgentSender,
    entries: Vec<Entry>,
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
    quit: bool,
}

pub fn run(cfg: &Config, info: &ServerInfo, shared: &Shared, tx: &ToAgentSender, rx: &Receiver<Ev>) -> Res<()> {
    let mut app = App {
        info,
        shared,
        tx,
        entries: Vec::new(),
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
        quit: false,
    };
    app.push(Kind::Info, format!("harness · {} · cwd {}", info.model, cfg.cwd.display()));
    app.push(Kind::Info, HELP.into());

    // init() enters the alternate screen and raw mode, and restores the terminal on panic.
    let mut terminal = ratatui::init();
    let result = app.event_loop(&mut terminal, rx);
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
                if let Event::Key(k) = event::read()? {
                    self.on_key(k);
                }
                dirty = true;
            }
        }
        Ok(())
    }

    fn push(&mut self, kind: Kind, text: String) {
        self.entries.push(Entry { kind, text });
    }

    /// Streamed text joins the previous entry when it is of the same kind.
    fn stream(&mut self, kind: Kind, s: &str) {
        match self.entries.last_mut() {
            Some(e) if e.kind == kind => e.text.push_str(s),
            _ => {
                let s = s.trim_start_matches('\n');
                if !s.is_empty() {
                    self.push(kind, s.to_string());
                }
            }
        }
    }

    fn on_event(&mut self, ev: Ev) {
        match ev {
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
            Ev::Incoming(s) => self.push(Kind::Info, s),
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
                let _ = self.tx.send(ToAgent::User(text));
                self.clear_input();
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
                self.push(Kind::Info, "new conversation".into());
            }
            "/think" | "/yolo" => {
                let flag = if text.starts_with("/think") { &self.shared.think } else { &self.shared.yolo };
                let on = !flag.load(Relaxed);
                flag.store(on, Relaxed);
                let what = if text.starts_with("/think") { "reasoning" } else { "auto-approve" };
                self.push(Kind::Info, format!("{what} {}", if on { "on" } else { "off" }));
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
        let [main, status, input] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1), Constraint::Length(3)]).areas(f.area());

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
        spans.push(Span::styled(
            format!(" · think {} · yolo {}", on_off(self.shared.think.load(Relaxed)), on_off(self.shared.yolo.load(Relaxed))),
            dim,
        ));
        if let Some(r) = self.rate {
            spans.push(Span::styled(format!(" · {r:.0} tok/s"), dim));
        }
        match self.state {
            State::Busy => {
                let t = self.busy_since.elapsed();
                let frame = SPINNER[(t.as_millis() / 100) as usize % SPINNER.len()];
                spans.push(Span::styled(format!("  {frame} working {}s", t.as_secs()), Style::new().fg(Color::Cyan)));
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
            State::Idle => (" message · Enter sends · /help ", Color::DarkGray),
            State::Busy => (" working · Esc cancels ", Color::DarkGray),
            State::Approval => (" allow?  y yes · a always · n no · or type what to do instead and press Enter ", Color::Yellow),
        };
        let block = Block::bordered().title(title).border_style(Style::new().fg(color));
        let inner = block.inner(area);
        // Scroll the line sideways so the cursor stays visible.
        let width = inner.width.max(1) as usize;
        let start = (self.cursor + 1).saturating_sub(width);
        let visible: String = self.input.iter().skip(start).take(width).collect();
        f.render_widget(Paragraph::new(visible).block(block), area);
        f.set_cursor_position(Position::new(inner.x + (self.cursor - start) as u16, inner.y));
    }
}

fn kilo(n: u64) -> String {
    if n >= 1000 { format!("{:.1}k", n as f64 / 1000.0) } else { n.to_string() }
}
