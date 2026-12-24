//! Optional full-screen view of the existing chat engine. No tool output or
//! arguments in the transcript; full arguments are displayed for approvals.
use async_trait::async_trait;
use crossterm::{
    event::{self, Event as KeyEvent, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Paragraph, Wrap},
    Terminal,
};
use ratatui_textarea::TextArea;
use soulsteads_harness::{
    events::{Envelope, Event, EventSink},
    interactive::{approval_details, terminal_safe},
    policy::{ApprovalDecision, ApprovalRequest, Approver},
};
use std::{
    collections::VecDeque,
    io::{self, IsTerminal, Stderr},
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

mod clipboard;
mod history;
mod markdown;

const INK: Color = Color::Rgb(221, 229, 238);
const MUTED: Color = Color::Rgb(150, 167, 188);
const TEAL: Color = Color::Rgb(108, 225, 196);
const AMBER: Color = Color::Rgb(248, 201, 111);
const EDGE: Color = Color::Rgb(100, 137, 187);
const MAX_TEXT: usize = 64 * 1024;
// Keep the latest original answer per retained turn, independently of its render.
const MAX_COPY_SOURCE: usize = 64 * 1024;
const MAX_TURNS: usize = 24;
const MAX_TOOLS: usize = 64;

type Screen = Terminal<CrosstermBackend<Stderr>>;
pub(crate) struct View(Mutex<State>);
struct State {
    screen: Option<Screen>,
    editor: TextArea<'static>,
    current: Option<Turn>,
    past: VecDeque<Turn>,
    notices: VecDeque<String>,
    label: String,
    workspace: String,
    session: String,
    dirty: bool,
    activity: Option<usize>,
    activity_expanded: bool,
    reveal_activity: bool,
    saved_summary: Option<String>,
    recall: Option<usize>,
    draft: String,
    command_choice: usize,
    redraw_at: std::time::Instant,
    scroll: u16,
    approval: Option<Approval>,
}
#[derive(Default)]
struct Turn {
    user: String,
    recall_user: Option<String>,
    messages: Vec<String>,
    copy_answer: Option<CopyAnswer>,
    delta: String,
    tools: Vec<Tool>,
    tool_total: usize,
    status: String,
    started: Option<std::time::Instant>,
    elapsed: Option<std::time::Duration>,
}
enum CopyAnswer {
    Exact(String),
    TooLarge,
}
struct Tool {
    id: String,
    name: String,
    status: String,
    started: Option<std::time::Instant>,
    elapsed: Option<std::time::Duration>,
}
impl Tool {
    fn recorded(id: &str, name: &str, status: &str) -> Self {
        Self {
            id: id.to_owned(),
            name: safe(name, 120, false),
            status: safe(status, 100, false),
            started: None,
            elapsed: None,
        }
    }
}

const COMMANDS: &[(&str, &str)] = &[
    ("/help", "Command guide"),
    ("/config", "Set up a new local LLM profile"),
    (
        "/copy",
        "Copy latest answer; /copy code copies its last code block",
    ),
    ("/status", "Session details"),
    ("/session", "Session ID"),
    ("/stop", "Cancel active work"),
    ("/compact", "Summarize context"),
    ("/skill", "Use a skill"),
    ("/retry", "Reattach Workboard goal"),
    ("/ack", "Acknowledge an uncertain attempt"),
    ("/exit", "Leave chat"),
];
struct Approval {
    detail: String,
    response: oneshot::Sender<bool>,
    scroll: u16,
    step: u16,
    at_end: bool,
    ready: bool,
    typed: String,
}

fn editor() -> TextArea<'static> {
    let mut e = TextArea::default();
    e.set_block(block(" Compose ", EDGE));
    e.set_cursor_line_style(Style::default());
    e.set_style(Style::default().fg(INK));
    e.set_placeholder_text("Message the agent…");
    e
}

fn block(title: &str, color: Color) -> Block<'_> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color))
        .title(title)
}

fn safe(s: &str, max: usize, multiline: bool) -> String {
    let end = s.floor_char_boundary(s.len().min(max));
    let mut text = terminal_safe(&s[..end], multiline).replace('\t', "    ");
    if end < s.len() {
        text.push_str(" …");
    }
    text
}

fn recall_text(text: &str) -> Option<String> {
    // Don't silently resubmit a truncated or display-escaped prompt.
    (!text.is_empty() && text.len() <= 4096 && safe(text, 4096, true) == text)
        .then(|| text.to_owned())
}

fn styled(s: impl Into<String>, fg: Color) -> Line<'static> {
    Line::from(Span::styled(s.into(), Style::default().fg(fg)))
}

impl View {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(State {
            screen: None,
            editor: editor(),
            current: None,
            past: VecDeque::new(),
            notices: VecDeque::new(),
            label: String::new(),
            workspace: String::new(),
            session: String::new(),
            dirty: true,
            activity: None,
            activity_expanded: false,
            reveal_activity: false,
            saved_summary: None,
            recall: None,
            draft: String::new(),
            command_choice: 0,
            redraw_at: std::time::Instant::now(),
            scroll: 0,
            approval: None,
        })))
    }
    pub(crate) fn supported() -> bool {
        io::stdin().is_terminal()
            && io::stdout().is_terminal()
            && io::stderr().is_terminal()
            && std::env::var("TERM").is_ok_and(|term| !term.is_empty() && term != "dumb")
    }
    pub(crate) fn open(
        &self,
        label: &str,
        workspace: &str,
        session: Option<&str>,
    ) -> io::Result<()> {
        let mut s = self.0.lock().unwrap();
        s.label = safe(label, 200, false);
        s.workspace = safe(workspace, 240, false);
        s.session = session.map_or_else(String::new, |id| safe(id, 80, false));
        if s.screen.is_some() {
            s.dirty = true;
            return Ok(());
        }
        terminal::enable_raw_mode()?;
        let result = (|| {
            execute!(
                io::stderr(),
                EnterAlternateScreen,
                event::EnableBracketedPaste
            )?;
            s.screen = Some(Terminal::new(CrosstermBackend::new(io::stderr()))?);
            Ok(())
        })();
        if result.is_err() {
            restore();
        }
        result
    }
    pub(crate) fn restore_history(
        &self,
        store: &soulsteads_harness::journal::SessionStore,
        session: &str,
    ) -> String {
        let history = history::History::load(store, session);
        let mut s = self.0.lock().unwrap();
        let summary = match history {
            Ok(h) => {
                s.past = h.turns;
                h.summary
            }
            Err(e) => format!(
                "Saved session is unavailable: {} · see show --human",
                safe(&e.to_string(), 190, false)
            ),
        };
        s.saved_summary = Some(summary.clone());
        s.dirty = true;
        summary
    }

    pub(crate) fn close(&self) {
        let mut s = self.0.lock().unwrap();
        if s.screen.take().is_some() {
            restore();
        }
    }
    pub(crate) fn notice(&self, text: String) {
        let mut s = self.0.lock().unwrap();
        s.notices.push_back(safe(&text, 8192, true));
        if s.notices.len() > 8 {
            s.notices.pop_front();
        }
        s.dirty = true;
    }
    pub(crate) fn begin_turn(&self, text: &str) {
        let mut s = self.0.lock().unwrap();
        if let Some(t) = s.current.take() {
            s.past.push_back(t);
        }
        if s.past.len() >= MAX_TURNS {
            s.past.pop_front();
        }
        s.notices.clear();
        s.scroll = 0;
        s.activity = None;
        s.activity_expanded = false;
        s.current = Some(Turn {
            user: safe(text, 4096, true),
            recall_user: recall_text(text),
            status: "Working".into(),
            started: Some(std::time::Instant::now()),
            ..Turn::default()
        });
        s.dirty = true;
    }
    pub(crate) fn end_turn(&self, outcome: &str) {
        let mut s = self.0.lock().unwrap();
        if let Some(t) = s.current.as_mut() {
            if let Some(start) = t.started.take() {
                t.elapsed = Some(start.elapsed());
                t.status = outcome.to_owned();
            }
        }
        s.dirty = true;
    }
    pub(crate) async fn next(&self) -> io::Result<Option<String>> {
        loop {
            if let Some(line) = self.tick()? {
                return Ok(Some(line));
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    /// Process bounded, already-buffered input before admitting the first turn.
    pub(crate) fn drain_ready_input(
        &self,
        mut submit: impl FnMut(String) -> bool,
    ) -> io::Result<()> {
        for _ in 0..256 {
            if !event::poll(std::time::Duration::ZERO)? {
                return Ok(());
            }
            if let Some(line) = self.tick()? {
                if !submit(line) {
                    return Ok(());
                }
            }
        }
        if event::poll(std::time::Duration::ZERO)? {
            return Err(io::Error::other(
                "terminal input limit reached before first dispatch",
            ));
        }
        Ok(())
    }

    fn tick(&self) -> io::Result<Option<String>> {
        let mut s = self.0.lock().unwrap();
        if s.dirty
            || (s.current.as_ref().is_some_and(|t| t.started.is_some())
                && s.redraw_at.elapsed().as_secs() >= 1)
        {
            s.redraw_at = std::time::Instant::now();
            s.draw()?;
        }
        if !event::poll(std::time::Duration::ZERO)? {
            return Ok(None);
        }
        let input = event::read()?;
        s.dirty = true;
        // Approval consumes its own keystrokes. Enter without a typed yes is a
        // denial. Pasted input, including terminal bracketed paste, is ignored.
        if let Some(a) = s.approval.as_mut() {
            if let KeyEvent::Key(k) = input {
                if k.kind == KeyEventKind::Release {
                    return Ok(None);
                }
                if interrupt(k) {
                    interrupt_process();
                    return Ok(None);
                }
                if !a.ready {
                    return Ok(None);
                }
                match k.code {
                    KeyCode::Esc => {
                        let a = s.approval.take().unwrap();
                        let _ = a.response.send(false);
                    }
                    KeyCode::PageDown if !a.at_end => {
                        a.scroll = a.scroll.saturating_add(a.step.max(1));
                        a.typed.clear();
                    }
                    KeyCode::PageUp => {
                        a.scroll = a.scroll.saturating_sub(a.step.max(1));
                        a.typed.clear();
                    }
                    KeyCode::Backspace => {
                        a.typed.pop();
                    }
                    KeyCode::Char(c)
                        if a.at_end
                            && c.is_ascii_alphabetic()
                            && a.typed.len() < 3
                            && k.modifiers.is_empty() =>
                    {
                        a.typed.push(c)
                    }
                    KeyCode::Enter => {
                        let a = s.approval.take().unwrap();
                        let _ = a.response.send(a.at_end && a.typed == "yes");
                    }
                    _ => {}
                }
            }
            return Ok(None);
        }
        match input {
            KeyEvent::Key(k) if k.kind != KeyEventKind::Release => {
                match k.code {
                    _ if interrupt(k) => interrupt_process(),
                    KeyCode::F(2) => s.toggle_activity(),
                    KeyCode::F(3) => s.move_activity(false),
                    KeyCode::F(4) => s.move_activity(true),
                    KeyCode::Char('p') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                        s.recall_prompt(false)
                    }
                    KeyCode::Char('n') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                        s.recall_prompt(true)
                    }
                    KeyCode::Up if !s.commands().is_empty() => {
                        s.command_choice = s.command_choice.saturating_sub(1)
                    }
                    KeyCode::Down if !s.commands().is_empty() => {
                        s.command_choice = (s.command_choice + 1).min(s.commands().len() - 1)
                    }
                    KeyCode::Tab if !s.commands().is_empty() => {
                        let command = s.commands()[s.command_choice.min(s.commands().len() - 1)].0;
                        s.editor = editor();
                        s.editor.insert_str(command);
                        s.editor.insert_str(" ");
                        s.command_choice = 0;
                    }
                    KeyCode::PageUp => s.scroll = s.scroll.saturating_add(8),
                    KeyCode::PageDown => s.scroll = s.scroll.saturating_sub(8),
                    KeyCode::Enter
                        if k.modifiers
                            .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
                    {
                        let len = s.editor.lines().iter().map(|l| l.len() + 1).sum::<usize>();
                        if len < MAX_TEXT {
                            s.editor.insert_newline();
                        }
                    }
                    KeyCode::Enter => {
                        let text = s.editor.lines().join("\n");
                        s.editor = editor();
                        s.recall = None;
                        s.draft.clear();
                        s.command_choice = 0;
                        if text.split_whitespace().next() == Some("/copy") {
                            let note = s.copy_latest(&text);
                            s.notices.push_back(note);
                            if s.notices.len() > 8 {
                                s.notices.pop_front();
                            }
                            return Ok(None);
                        }
                        return Ok(Some(text));
                    }
                    _ => {
                        // Bound input memory before handing the key to the widget.
                        let len = s.editor.lines().iter().map(|l| l.len() + 1).sum::<usize>();
                        if len < MAX_TEXT || !matches!(k.code, KeyCode::Char(_) | KeyCode::Tab) {
                            if s.editor.input(k) {
                                s.command_choice = 0;
                            }
                        }
                    }
                }
            }
            KeyEvent::Paste(text) if text.len() <= MAX_TEXT => {
                let len = s.editor.lines().iter().map(|l| l.len() + 1).sum::<usize>();
                if text.len() + len <= MAX_TEXT {
                    s.editor.insert_str(safe(&text, MAX_TEXT, true));
                }
            }
            _ => {}
        }
        Ok(None)
    }
}

impl Drop for View {
    fn drop(&mut self) {
        if let Ok(s) = self.0.get_mut() {
            if s.screen.take().is_some() {
                restore();
            }
        }
    }
}

fn restore() {
    let _ = execute!(
        io::stderr(),
        event::DisableBracketedPaste,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
    let _ = terminal::disable_raw_mode();
}

fn interrupt(k: event::KeyEvent) -> bool {
    k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL)
}
fn interrupt_process() {
    // SAFETY: signal the process's existing Tokio SIGINT handler.
    unsafe {
        libc::raise(libc::SIGINT);
    }
}

impl State {
    fn copy_latest(&self, command: &str) -> String {
        let args = command.split_whitespace().skip(1).collect::<Vec<_>>();
        let code = match args.as_slice() {
            [] => false,
            ["code"] => true,
            _ => return "Usage: /copy [code]".into(),
        };
        if self.current.as_ref().is_some_and(|t| t.started.is_some()) {
            return "Wait for the current answer before copying.".into();
        }
        let answer = self
            .current
            .iter()
            .chain(self.past.iter().rev())
            .find_map(|turn| turn.copy_answer.as_ref());
        let answer = match answer {
            Some(CopyAnswer::Exact(answer)) => answer,
            Some(CopyAnswer::TooLarge) => {
                return "The latest answer exceeds the exact-copy source limit (64 KiB).".into();
            }
            None => return "No answer to copy in the retained turns.".into(),
        };
        match clipboard::send(answer, code) {
            Ok(()) => "Copy sent to the terminal clipboard (OSC 52 support required).".into(),
            Err(reason) => reason,
        }
    }

    fn commands(&self) -> Vec<(&'static str, &'static str)> {
        let [input] = self.editor.lines() else {
            return Vec::new();
        };
        if !input.starts_with('/') || input.contains(char::is_whitespace) {
            return Vec::new();
        }
        COMMANDS
            .iter()
            .copied()
            .filter(|(name, _)| name.starts_with(input))
            .collect()
    }

    fn selected_activity(&self) -> Option<usize> {
        self.activity.or_else(|| {
            self.past
                .iter()
                .chain(self.current.iter())
                .enumerate()
                .filter(|(_, t)| t.tool_total > 0)
                .map(|(i, _)| i)
                .last()
        })
    }

    fn toggle_activity(&mut self) {
        if let Some(i) = self.selected_activity() {
            self.activity = Some(i);
            self.activity_expanded = !self.activity_expanded;
            self.reveal_activity = true;
        }
    }

    fn expanded_activity(&self) -> Option<usize> {
        self.selected_activity().filter(|_| self.activity_expanded)
    }

    fn move_activity(&mut self, forward: bool) {
        let Some(i) = self.selected_activity() else {
            return;
        };
        let choices: Vec<_> = self
            .past
            .iter()
            .chain(self.current.iter())
            .enumerate()
            .filter(|(_, t)| t.tool_total > 0)
            .map(|(i, _)| i)
            .collect();
        let next = if forward {
            choices.into_iter().find(|j| *j > i)
        } else {
            choices.into_iter().rev().find(|j| *j < i)
        }
        .unwrap_or(i);
        self.activity = Some(next);
        if next != i {
            self.activity_expanded = false;
        }
        self.reveal_activity = true;
    }

    fn recall_prompt(&mut self, forward: bool) {
        let prompts: Vec<_> = self
            .past
            .iter()
            .chain(self.current.iter())
            .filter_map(|t| t.recall_user.as_deref())
            .collect();
        if prompts.is_empty() || (forward && self.recall.is_none()) {
            return;
        }
        let i = match (self.recall, forward) {
            (None, _) => {
                self.draft = self.editor.lines().join("\n");
                prompts.len() - 1
            }
            (Some(i), false) => i.saturating_sub(1),
            (Some(i), true) => i.saturating_add(1),
        };
        self.recall = (i < prompts.len()).then_some(i);
        self.editor = editor();
        self.editor
            .insert_str(prompts.get(i).copied().unwrap_or(&self.draft));
        self.command_choice = 0;
    }

    fn draw(&mut self) -> io::Result<()> {
        let selected = self.selected_activity();
        let expanded = self.expanded_activity();
        let commands = self.commands();
        let suggestion = commands.get(self.command_choice.min(commands.len().saturating_sub(1)));
        let Some(screen) = self.screen.as_mut() else {
            return Ok(());
        };
        self.dirty = false;
        screen.draw(|frame| {
            let area = frame.area();
            if area.width < 28 || area.height < 10 {
                frame.render_widget(Paragraph::new("Enlarge terminal · Ctrl-C to exit"), area);
                if let Some(a) = self.approval.as_mut() {
                    a.ready = false;
                    a.at_end = false;
                }
                return;
            }
            let [header, body, suggestions, composer, footer] = Layout::vertical([
                Constraint::Length(if self.saved_summary.is_some() { 3 } else { 2 }),
                Constraint::Min(1),
                Constraint::Length(u16::from(suggestion.is_some() && self.approval.is_none())),
                Constraint::Length(5),
                Constraint::Length(1),
            ])
            .areas(area);
            let title = Line::from(vec![
                Span::styled(
                    "  SOULSTEADS  /  HARNESS",
                    Style::default().fg(TEAL).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("   {}", self.label), Style::default().fg(INK)),
            ]);
            let mut header_lines = vec![title, styled(format!("  {}", self.workspace), MUTED)];
            if let Some(summary) = &self.saved_summary {
                header_lines.push(styled(format!("  {summary}"), AMBER));
            }
            frame.render_widget(Paragraph::new(header_lines), header);
            if let Some(a) = self.approval.as_mut() {
                let [details, hint] = Layout::vertical([Constraint::Min(1), Constraint::Length(4)])
                    .areas(body.union(composer));
                let p = Paragraph::new(a.detail.as_str())
                    .wrap(Wrap { trim: false })
                    .style(Style::default().fg(INK));
                let height = details.height.saturating_sub(2);
                let limit = (p
                    .line_count(details.width.saturating_sub(2))
                    .min(u16::MAX as usize) as u16)
                    .saturating_sub(height);
                a.scroll = a.scroll.min(limit);
                a.step = height;
                a.at_end = a.scroll == limit;
                frame.render_widget(
                    p.scroll((a.scroll, 0))
                        .block(block(" Approval required ", AMBER)),
                    details,
                );
                let prompt = if a.at_end {
                    format!(
                        "Type yes, then Enter to allow once. Enter alone denies.\n> {}",
                        a.typed
                    )
                } else {
                    "Page Down to review all arguments before approving.".into()
                };
                frame.render_widget(
                    Paragraph::new(prompt)
                        .wrap(Wrap { trim: false })
                        .style(Style::default().fg(AMBER)),
                    hint,
                );
                frame.render_widget(
                    Paragraph::new("  Esc deny  ·  Ctrl-C cancel turn")
                        .style(Style::default().fg(MUTED)),
                    footer,
                );
                return;
            }
            let mut lines = Vec::new();
            let mut activity_line = None;
            for (i, t) in self.past.iter().chain(self.current.iter()).enumerate() {
                lines.push(styled("YOU  ", AMBER).right_aligned());
                lines.extend(
                    t.user
                        .lines()
                        .map(|line| styled(format!("{line}  "), INK).right_aligned()),
                );
                lines.push(Line::default());
                if t.tool_total > 0 {
                    let is_expanded = expanded == Some(i);
                    let chevron = if is_expanded { "▾" } else { "▸" };
                    let is_selected = selected == Some(i);
                    if is_selected {
                        activity_line = Some(lines.len());
                    }
                    let title = format!(
                        "  {chevron} Activity · {} tool call{}{}",
                        t.tool_total,
                        if t.tool_total == 1 { "" } else { "s" },
                        if is_selected { " · F2" } else { "" },
                    );
                    lines.push(styled(title, if is_selected { TEAL } else { MUTED }));
                    if is_expanded {
                        lines.extend(t.tools.iter().map(|tool| {
                            let time = duration_label(
                                tool.elapsed.or_else(|| tool.started.map(|a| a.elapsed())),
                            );
                            styled(
                                format!("    ├─ {}  ·  {}{time}", tool.name, tool.status),
                                MUTED,
                            )
                        }));
                        if t.tool_total > t.tools.len() {
                            lines.push(styled("    └─ More in the session journal", MUTED));
                        }
                    }
                    lines.push(Line::default());
                }
                if !t.messages.is_empty() || !t.delta.is_empty() {
                    lines.push(styled("  HARNESS", TEAL));
                    for text in t
                        .messages
                        .iter()
                        .map(String::as_str)
                        .chain((!t.delta.is_empty()).then_some(t.delta.as_str()))
                    {
                        lines.extend(markdown::render(text));
                    }
                }
                let time = duration_label(t.elapsed.or_else(|| t.started.map(|a| a.elapsed())));
                lines.push(styled(format!("  ── {}{time} ──", t.status), MUTED));
                lines.push(Line::default());
            }
            if lines.is_empty() {
                lines.extend([
                    Line::default(),
                    styled("  Your session starts here.", INK),
                    styled("  Ask a question or type /help for commands.", MUTED),
                ]);
            }
            for text in &self.notices {
                lines.extend(text.lines().map(|l| styled(format!("  {l}"), AMBER)));
            }
            let marker = if self.reveal_activity {
                self.reveal_activity = false;
                activity_line.map(|i| {
                    Paragraph::new(lines[..i].to_vec())
                        .wrap(Wrap { trim: false })
                        .line_count(body.width)
                        .min(u16::MAX as usize) as u16
                })
            } else {
                None
            };
            let p = Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(INK));
            let max = (p.line_count(body.width).min(u16::MAX as usize) as u16)
                .saturating_sub(body.height);
            self.scroll = self.scroll.min(max);
            if let Some(row) = marker {
                let start = max - self.scroll;
                if row < start || row >= start.saturating_add(body.height) {
                    self.scroll = max.saturating_sub(row.saturating_sub(2));
                }
            }
            frame.render_widget(p.scroll((max - self.scroll, 0)), body);
            if let Some((name, description)) = suggestion {
                frame.render_widget(
                    Paragraph::new(styled(
                        format!("  {name}  ·  {description}  (↑/↓ choose, Tab complete)"),
                        TEAL,
                    )),
                    suggestions,
                );
            }
            frame.render_widget(&self.editor, composer);
            let hints = "  Enter send · F2 activity · F3/F4 turn · PgUp/PgDn scroll · /help";
            let footer_text = if !self.session.is_empty() && footer.width >= 96 {
                format!(
                    "{hints} · {}",
                    self.session.chars().take(8).collect::<String>()
                )
            } else {
                hints.into()
            };
            frame.render_widget(
                Paragraph::new(footer_text).style(Style::default().fg(MUTED)),
                footer,
            );
        })?;
        if let Some(a) = self.approval.as_mut() {
            if !a.ready {
                // Drop any pending type-ahead on the transition to approval.
                // Don't arm until the prior input queue is empty.
                for _ in 0..64 {
                    if !event::poll(std::time::Duration::ZERO)? {
                        a.ready = true;
                        break;
                    }
                    let e = event::read()?;
                    if let KeyEvent::Key(k) = e {
                        if interrupt(k) {
                            interrupt_process();
                        }
                    }
                }
                if !a.ready {
                    self.dirty = true;
                }
            }
        }
        Ok(())
    }
}

impl EventSink for View {
    fn emit(&self, env: &Envelope) {
        let mut s = self.0.lock().unwrap();
        s.dirty = true;
        if let Event::SessionStarted { .. } = &env.event {
            s.session = safe(&env.session_id, 80, false);
        }
        let Some(t) = s.current.as_mut() else {
            return;
        };
        match &env.event {
            Event::ModelRequest { .. } => {
                t.delta.clear();
            }
            Event::AssistantDelta { text } if t.delta.len() < MAX_TEXT => {
                t.delta
                    .push_str(&safe(text, MAX_TEXT - t.delta.len(), true));
            }
            Event::AssistantMessage { content } => {
                t.delta.clear();
                if let Some(text) = content.as_deref().filter(|text| !text.trim().is_empty()) {
                    t.record_answer(text, false);
                }
            }
            Event::ToolProposed {
                call_id,
                name,
                approval,
                ..
            } => {
                t.tool_total += 1;
                if t.tools.len() < MAX_TOOLS {
                    t.tools.push(Tool::recorded(
                        call_id,
                        name,
                        if approval == "ask" {
                            "waiting for approval"
                        } else {
                            "proposed"
                        },
                    ));
                }
            }
            Event::ToolApproval {
                call_id, decision, ..
            } => t.tool(call_id, decision),
            Event::ToolAttempt { call_id, .. } => {
                if let Some(tool) = t.find_tool(call_id) {
                    tool.status = "running".into();
                    tool.started = Some(std::time::Instant::now());
                }
            }
            Event::ToolResult {
                call_id, status, ..
            } => t.tool(call_id, status),
            Event::ToolDenied { call_id, .. } => t.tool(call_id, "denied"),
            Event::ToolInterrupted { call_id, .. } => {
                t.tool(call_id, "interrupted · effect unknown")
            }
            Event::RunFinished {
                status, final_text, ..
            } => {
                if let Some(text) = final_text.as_deref().filter(|text| !text.trim().is_empty()) {
                    t.record_answer(text, true);
                }
                t.delta.clear();
                t.status = safe(status, 80, false);
                if let Some(start) = t.started.take() {
                    t.elapsed = Some(start.elapsed());
                }
            }
            _ => {}
        }
    }
}

fn duration_label(elapsed: Option<std::time::Duration>) -> String {
    elapsed.map_or_else(String::new, |t| format!(" · {:.1}s", t.as_secs_f64()))
}

impl Turn {
    fn record_answer(&mut self, text: &str, deduplicate_render: bool) {
        self.copy_answer = Some(if text.len() <= MAX_COPY_SOURCE {
            CopyAnswer::Exact(text.to_owned())
        } else {
            CopyAnswer::TooLarge
        });
        let displayed = safe(text, MAX_TEXT / 4, true);
        if deduplicate_render && self.messages.last() == Some(&displayed) {
            return;
        }
        if self.messages.len() >= 12 {
            self.messages.remove(0);
        }
        self.messages.push(displayed);
    }

    fn find_tool(&mut self, id: &str) -> Option<&mut Tool> {
        self.tools.iter_mut().rev().find(|t| t.id == id)
    }
    fn tool(&mut self, id: &str, status: &str) {
        if let Some(tool) = self.find_tool(id) {
            tool.status = safe(status, 100, false);
            if let Some(start) = tool.started.take() {
                tool.elapsed = Some(start.elapsed());
            }
        }
    }
}

#[async_trait]
impl Approver for View {
    async fn approve(&self, req: &ApprovalRequest, cancel: &CancellationToken) -> ApprovalDecision {
        let deny = |reason: String| ApprovalDecision::Deny {
            source: "tty".into(),
            reason,
        };
        let detail = match approval_details(req) {
            Ok(x) => x,
            Err(reason) => return deny(reason),
        };
        let (tx, rx) = oneshot::channel();
        {
            let mut s = self.0.lock().unwrap();
            if s.screen.is_none() || s.approval.is_some() {
                return deny("interactive approval unavailable".into());
            }
            s.approval = Some(Approval {
                detail: format!(
                    "{}\nEffect: {}\n\nComplete arguments\n{}",
                    safe(&req.tool, 200, false),
                    safe(&req.effect.to_string(), 200, false),
                    detail
                ),
                response: tx,
                scroll: 0,
                step: 1,
                at_end: false,
                ready: false,
                typed: String::new(),
            });
            s.dirty = true;
        }
        let result = tokio::select! { biased; _ = cancel.cancelled() => None, r = rx => Some(r.unwrap_or(false)) };
        let mut s = self.0.lock().unwrap();
        s.approval = None;
        s.dirty = true;
        match result {
            None => ApprovalDecision::Cancelled {
                source: "tty".into(),
            },
            Some(true) => ApprovalDecision::Allow {
                source: "tty".into(),
            },
            Some(false) => deny("declined on the terminal".into()),
        }
    }
}

#[cfg(test)]
mod activity_tests {
    use super::*;

    #[test]
    fn only_selected_turn_can_have_details_open() {
        let view = View::new();
        let mut state = view.0.lock().unwrap();
        for tool_total in [1, 0, 2] {
            state.past.push_back(Turn {
                tool_total,
                ..Turn::default()
            });
        }
        assert_eq!(state.selected_activity(), Some(2));
        state.toggle_activity();
        assert_eq!(state.expanded_activity(), Some(2));
        state.move_activity(false);
        assert_eq!(state.selected_activity(), Some(0));
        assert_eq!(state.expanded_activity(), None);
        state.toggle_activity();
        assert_eq!(state.expanded_activity(), Some(0));
        state.move_activity(true);
        assert_eq!(state.selected_activity(), Some(2));
        assert_eq!(state.expanded_activity(), None);
        state.toggle_activity();
        state.move_activity(true);
        assert_eq!(state.expanded_activity(), Some(2));
        state.toggle_activity();
        assert_eq!(state.expanded_activity(), None);
    }
}
