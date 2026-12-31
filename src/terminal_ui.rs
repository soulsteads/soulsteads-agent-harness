//! Optional full-screen view of the existing chat engine. No tool output or
//! arguments in the transcript; full arguments are displayed for approvals.
use crate::chat_input::Submission;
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
    provider::{OfflineIdentity, Provider},
};
use std::{
    collections::VecDeque,
    io::{self, IsTerminal, Stderr},
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

mod activity;
mod clipboard;
mod drafts;
mod history;
mod markdown;
mod review;
mod sessions;
mod transcript;

mod agents;

const INK: Color = Color::Rgb(221, 229, 238);
const MUTED: Color = Color::Rgb(150, 167, 188);
const TEAL: Color = Color::Rgb(108, 225, 196);
const AMBER: Color = Color::Rgb(248, 201, 111);
const EDGE: Color = Color::Rgb(100, 137, 187);
const BLUE: Color = Color::Rgb(133, 196, 255);
const VIOLET: Color = Color::Rgb(201, 165, 255);
const GREEN: Color = Color::Rgb(132, 222, 151);
const RED: Color = Color::Rgb(255, 134, 144);
const HIGHLIGHT: Color = Color::Rgb(38, 56, 79);
const MAX_TEXT: usize = 64 * 1024;
// Keep the latest original answer per retained turn, independently of its render.
const MAX_COPY_SOURCE: usize = 64 * 1024;
const MAX_TURNS: usize = 24;
const MAX_TOOLS: usize = 64;
const MIN_COLUMNS: u16 = 28;
const MIN_ROWS: u16 = 10;

// Crossterm's Unix poll backend skips both buffered input and polling for
// a zero timeout. Keep the wait bounded, including during approval prompts.
fn input_ready() -> io::Result<bool> {
    event::poll(std::time::Duration::from_micros(100))
}

// A short poll can expire before Crossterm checks its buffered keys if
// this thread is descheduled. Recheck with a longer deadline before arming
// a review or handing the keyboard back to the composer.
fn review_input_ready() -> io::Result<bool> {
    if input_ready()? {
        return Ok(true);
    }
    event::poll(std::time::Duration::from_millis(5))
}

// Each review and subsequent submission require a fresh gesture. A large
// paste must not overflow the bounded drain into a confirmation or submit.
fn discard_review_typeahead() -> io::Result<()> {
    if drain_review_input()? {
        return Ok(());
    }
    Err(io::Error::other("input limit reached during review"))
}

fn drain_review_input() -> io::Result<bool> {
    for _ in 0..256 {
        if !review_input_ready()? {
            return Ok(true);
        }
        if let KeyEvent::Key(key) = event::read()? {
            if interrupt(key) {
                interrupt_process();
            }
        }
    }
    Ok(false)
}

type Screen = Terminal<CrosstermBackend<Stderr>>;
pub(crate) struct View(Mutex<State>);

#[derive(PartialEq, Eq)]
struct ModelIdentity {
    model: String,
    provider: String,
    endpoint: String,
}

impl ModelIdentity {
    fn from_provider(provider: &dyn Provider) -> Self {
        Self {
            model: provider.model().to_owned(),
            provider: provider.capabilities().provider.to_owned(),
            endpoint: provider.endpoint_id(),
        }
    }
}

struct State {
    screen: Option<Screen>,
    editor: TextArea<'static>,
    current: Option<Turn>,
    past: VecDeque<Turn>,
    notices: VecDeque<String>,
    label: String,
    model: Option<ModelIdentity>,
    saved_model: Option<ModelIdentity>,
    profile: String,
    display: crate::settings_storage::Display,
    workspace: String,
    session: String,
    dirty: bool,
    activity: Option<usize>,
    activity_expanded: bool,
    focused_tool: Option<usize>,
    tool_icons: bool,
    reveal_activity: bool,
    saved_summary: Option<String>,
    recall: Option<usize>,
    draft: String,
    recall_draft_literal: bool,
    draft_store: Result<drafts::Store, String>,
    draft_menu: Option<DraftMenu>,
    literal_draft: bool,
    draft_review_pending: bool,
    command_choice: usize,
    redraw_at: std::time::Instant,
    scroll: u16,
    viewport: Option<(u16, u16, u16)>,
    keyboard_visible: bool,
    review: Option<review::Review>,
    sessions: Option<sessions::Picker>,
    reviewed_turn: Option<soulsteads_harness::journal::fork::TurnPoint>,
    storage_menu: Option<String>,
    transcript_panel: Option<transcript::Panel>,
}

enum DraftMenu {
    Actions,
    Delete,
}

pub(crate) const EDIT_DRAFT: &str = "\0edit-draft";
#[derive(Default)]
struct Turn {
    user: String,
    recall_user: Option<String>,
    messages: Vec<String>,
    copy_answer: Option<CopyAnswer>,
    delta: String,
    tools: Vec<Tool>,
    tool_total: usize,
    usage: soulsteads_harness::usage::Totals,
    usage_verified: bool,
    usage_selected_session: Option<String>,
    usage_identity: Option<(String, String)>,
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
    ("/find", "Search loaded prompts and replies"),
    ("/tools", "Filter tool calls by name or status"),
    ("/history", "Search saved conversations in this project"),
    ("/config", "Set up a new local LLM profile"),
    (
        "/copy",
        "Copy latest answer; /copy code copies its last code block",
    ),
    ("/status", "Session details"),
    ("/agents", "Inspect peers and session evidence (F10)"),
    ("/attach", "Review PATH:START-END for the draft"),
    ("/session", "Session ID"),
    ("/sessions", "Browse this project, all or archived sessions"),
    ("/rename", "Rename the current session"),
    ("/archive", "Hide this session from the picker"),
    ("/restore", "Return this session to the picker"),
    ("/parent", "Open the parent of this fork"),
    ("/branches", "Browse direct forks of this session"),
    ("/timeline", "Fork from a completed turn"),
    ("/resume", "Open a saved session by ID"),
    ("/new", "Start a clean chat with this profile"),
    ("/model", "Review saved model profiles"),
    ("/continue", "Review a child on another PROFILE.toml"),
    ("/storage", "Review terminal preferences storage"),
    ("/stop", "Cancel active work"),
    ("/compact", "Summarize context"),
    ("/skill", "Use a skill"),
    ("/retry", "Reattach Workboard goal"),
    ("/ack", "Acknowledge an uncertain attempt"),
    ("/exit", "Leave chat"),
];

fn render_commands(
    frame: &mut ratatui::Frame<'_>,
    suggestions: ratatui::layout::Rect,
    commands: &[(&str, &str)],
    choice: usize,
) {
    if suggestions.height > 0 && !commands.is_empty() {
        let count = usize::from(suggestions.height);
        let width = commands
            .iter()
            .map(|(name, _)| name.len())
            .max()
            .unwrap_or_default();
        let offset = choice
            .saturating_sub(count / 2)
            .min(commands.len().saturating_sub(count));
        for (row, (name, description)) in commands.iter().skip(offset).take(count).enumerate() {
            let active = offset + row == choice;
            let mark = if active { "›" } else { " " };
            let line = Line::from(vec![
                Span::styled(
                    format!(" {mark} {name:<width$} "),
                    Style::default().fg(if active { TEAL } else { BLUE }),
                ),
                Span::styled(
                    *description,
                    Style::default().fg(if active { INK } else { MUTED }),
                ),
            ]);
            let style = if active {
                Style::default().bg(HIGHLIGHT).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let mut rect = suggestions;
            rect.y += row as u16;
            rect.height = 1;
            frame.render_widget(Paragraph::new(line).style(style), rect);
        }
    }
}

fn editor() -> TextArea<'static> {
    let mut e = TextArea::default();
    e.set_placeholder_style(Style::default().fg(MUTED));
    e.set_cursor_line_style(Style::default());
    e.set_style(Style::default().fg(INK));
    e.set_placeholder_text("Message the agent…");
    e
}

fn block(title: &str, color: Color) -> Block<'_> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color))
        .title(Span::styled(
            title,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ))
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
            model: None,
            saved_model: None,
            profile: String::new(),
            display: crate::settings_storage::Display::default(),
            workspace: String::new(),
            session: String::new(),
            dirty: true,
            activity: None,
            activity_expanded: false,
            focused_tool: None,
            tool_icons: std::env::var_os("SOULSTEADS_HARNESS_NO_EMOJI").is_none(),
            reveal_activity: false,
            saved_summary: None,
            recall: None,
            draft: String::new(),
            recall_draft_literal: false,
            draft_store: Err("Draft scope is unavailable.".into()),
            draft_menu: None,
            literal_draft: false,
            draft_review_pending: false,
            command_choice: 0,
            redraw_at: std::time::Instant::now(),
            scroll: 0,
            viewport: None,
            keyboard_visible: false,
            review: None,
            sessions: None,
            reviewed_turn: None,
            storage_menu: None,
            transcript_panel: None,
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
        Self::enter(&mut s)
    }

    pub(crate) fn reopen(&self) -> io::Result<()> {
        Self::enter(&mut self.0.lock().unwrap())
    }

    fn enter(s: &mut State) -> io::Result<()> {
        s.dirty = true;
        if s.screen.is_some() {
            return Ok(());
        }
        terminal::enable_raw_mode()?;
        let result = (|| {
            execute!(
                io::stderr(),
                EnterAlternateScreen,
                event::EnableBracketedPaste
            )?;
            // Subscribe to SIGWINCH before the first visible frame. Poll leaves
            // any already queued keyboard input available to the normal reader.
            input_ready()?;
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
                s.saved_model = Some(h.model);
                h.summary
            }
            Err(e) => {
                s.saved_model = None;
                format!(
                    "Saved session is unavailable: {} · see show --human",
                    safe(&e.to_string(), 190, false)
                )
            }
        };
        s.saved_summary = Some(summary.clone());
        s.dirty = true;
        summary
    }

    pub(crate) fn show_sessions(
        &self,
        recent: soulsteads_harness::journal::RecentSessions,
        current: Option<&str>,
    ) {
        let mut s = self.0.lock().unwrap();
        s.sessions = Some(sessions::Picker::new(recent, current));
        s.dirty = true;
    }

    pub(crate) fn show_search(
        &self,
        found: soulsteads_harness::journal::catalog::ConversationMatches,
        current: Option<&str>,
    ) {
        let mut state = self.0.lock().unwrap();
        state.sessions = Some(sessions::Picker::search(found, current));
        state.dirty = true;
    }

    pub(crate) fn show_excerpt(&self, review: soulsteads_harness::excerpt::Review) {
        let mut s = self.0.lock().unwrap();
        if s.model_mismatch() {
            s.push_notice("Choose this chat's saved model first with F7 or /model.");
        } else if s.editor.lines().iter().any(|line| !line.is_empty())
            || s.editor.lines().len() != 1
        {
            s.push_notice("Finish the current draft before attaching an excerpt.");
        } else {
            s.transcript_panel = Some(transcript::Panel::excerpt(review));
        }
        s.dirty = true;
    }

    pub(crate) fn show_timeline(&self, turns: Vec<soulsteads_harness::journal::fork::TurnPoint>) {
        let mut s = self.0.lock().unwrap();
        s.reviewed_turn = None;
        s.sessions = Some(sessions::Picker::timeline(turns));
        s.dirty = true;
    }

    pub(crate) fn take_reviewed_turn(
        &self,
    ) -> Option<soulsteads_harness::journal::fork::TurnPoint> {
        self.0.lock().unwrap().reviewed_turn.take()
    }

    pub(crate) fn set_model(&self, provider: Option<&dyn Provider>, profile: &str) {
        let mut s = self.0.lock().unwrap();
        s.model = provider.map(ModelIdentity::from_provider);
        s.profile = safe(profile, 120, false);
        s.dirty = true;
    }

    pub(crate) fn set_display(&self, display: crate::settings_storage::Display) {
        let mut s = self.0.lock().unwrap();
        s.display = display;
        s.dirty = true;
    }

    pub(crate) fn set_draft_scope(
        &self,
        home: &std::path::Path,
        agent: &str,
        project: Result<Option<std::path::PathBuf>, soulsteads_harness::error::HarnessError>,
    ) {
        self.0.lock().unwrap().draft_store = project
            .map(|path| drafts::Store::new(home, agent, path.as_deref()))
            .map_err(|error| format!("Draft scope is unavailable: {error}"));
    }

    pub(crate) async fn edit_draft(&self, stop: &CancellationToken) -> io::Result<()> {
        let prepare = (|| {
            let program = std::env::var_os(drafts::EDITOR_ENV)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    io::Error::other(
                        "Set SOULSTEADS_HARNESS_EDITOR to a terminal editor executable.",
                    )
                })?;
            let s = self.0.lock().unwrap();
            s.draft_store
                .as_ref()
                .map_err(|error| io::Error::other(error.clone()))?
                .editor(&s.editor.lines().join("\n"), program)
        })();
        let editor = match prepare {
            Ok(editor) => editor,
            Err(error) => {
                self.notice(format!("Could not open draft editor. {error}"));
                return Ok(());
            }
        };
        self.close();
        let outcome = match crate::settings_storage::TerminalMode::save() {
            Ok(_mode) => editor.run(stop).await,
            Err(error) => Err(error),
        };
        if stop.is_cancelled() {
            return Ok(());
        }
        self.reopen()?;
        let mut s = self.0.lock().unwrap();
        s.draft_review_pending = true;
        match outcome {
            Ok(text) => {
                s.replace_composer(&text, true);
                s.push_notice("Edited draft ready to review. Press Enter when ready to send.");
            }
            Err(error) => s.push_notice(&format!("Draft editor closed. Composer kept. {error}")),
        }
        Ok(())
    }

    pub(crate) fn show_storage_menu(&self, message: String) {
        let mut s = self.0.lock().unwrap();
        s.storage_menu = Some(safe(&message, 1000, true));
        s.dirty = true;
    }

    pub(crate) fn show_profiles(&self, choices: &mut [crate::terminal_config::ProfileChoice]) {
        let mut s = self.0.lock().unwrap();
        let mismatched = s.model_mismatch();
        for choice in choices.iter_mut() {
            if let Ok(provider) = OfflineIdentity::from_config(&choice.configured_provider) {
                let identity = ModelIdentity::from_provider(&provider);
                choice.active &= s.model.as_ref() == Some(&identity);
                choice.resume = mismatched && s.saved_model.as_ref() == Some(&identity);
            }
        }
        s.sessions = Some(sessions::Picker::profiles(choices));
        s.dirty = true;
    }

    pub(crate) fn switch_history(
        &self,
        store: &soulsteads_harness::journal::SessionStore,
        session: Option<&str>,
    ) -> Result<(), soulsteads_harness::error::HarnessError> {
        let history = session
            .map(|id| history::History::load(store, id))
            .transpose()?;
        let mut s = self.0.lock().unwrap();
        s.current = None;
        s.past.clear();
        s.reviewed_turn = None;
        s.notices.clear();
        s.saved_summary = None;
        s.saved_model = None;
        s.session = session.unwrap_or_default().to_owned();
        if let Some(history) = history {
            s.past = history.turns;
            s.saved_summary = Some(history.summary);
            s.saved_model = Some(history.model);
        }
        s.replace_composer("", false);
        s.draft_menu = None;
        s.draft_review_pending = false;
        s.activity = None;
        s.focused_tool = None;
        s.activity_expanded = false;
        s.reveal_activity = false;
        s.transcript_panel = None;
        s.command_choice = 0;
        s.scroll = 0;
        s.viewport = None;
        s.dirty = true;
        Ok(())
    }

    pub(crate) fn close(&self) {
        let mut s = self.0.lock().unwrap();
        if s.screen.take().is_some() {
            restore();
        }
    }
    pub(crate) fn notice(&self, text: String) {
        let mut s = self.0.lock().unwrap();
        s.push_notice(&text);
        s.dirty = true;
    }
    pub(crate) fn begin_turn(&self, text: &str, selected_session: Option<&str>) {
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
        s.focused_tool = None;
        s.activity_expanded = false;
        s.current = Some(Turn {
            user: safe(text, 4096, true),
            recall_user: recall_text(text),
            usage_selected_session: selected_session.map(str::to_owned),
            status: "Working".into(),
            started: Some(std::time::Instant::now()),
            ..Turn::default()
        });
        s.dirty = true;
    }
    pub(crate) fn end_turn(
        &self,
        store: &soulsteads_harness::journal::SessionStore,
        outcome: &Result<soulsteads_harness::RunOutcome, soulsteads_harness::error::HarnessError>,
    ) {
        // Only trust the locally selected, admitted turn identity. An outcome
        // cannot select another session or run for display readback.
        let identity = {
            let s = self.0.lock().unwrap();
            s.current
                .as_ref()
                .and_then(|t| t.usage_identity.as_ref())
                .filter(|(session, run)| {
                    s.session.as_str() == session.as_str()
                        && outcome.as_ref().is_ok_and(|o| {
                            o.session_id.as_str() == session.as_str()
                                && o.run_id.as_str() == run.as_str()
                        })
                })
                .cloned()
        };
        let verified = identity
            .as_ref()
            .and_then(|(session, run)| history::History::finished_usage(store, session, run));
        let mut s = self.0.lock().unwrap();
        let same_session = identity
            .as_ref()
            .is_some_and(|(session, _)| s.session.as_str() == session.as_str());
        if let Some(t) = s.current.as_mut() {
            if let Some(usage) = verified.filter(|_| same_session && t.usage_identity == identity) {
                t.usage = usage;
                t.usage_verified = true;
            }
            if let Some(start) = t.started.take() {
                t.elapsed = Some(start.elapsed());
                t.status = outcome
                    .as_ref()
                    .map_or("Failed", |o| o.status.as_str())
                    .to_owned();
            }
        }
        s.dirty = true;
    }
    pub(crate) async fn next(&self, during_work: bool) -> io::Result<Option<Submission>> {
        loop {
            for _ in 0..64 {
                if let Some(line) = self.tick(during_work)? {
                    return Ok(Some(line));
                }
                if !input_ready()? {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    /// Process bounded, already-buffered input before admitting the first turn.
    pub(crate) fn drain_ready_input(
        &self,
        mut submit: impl FnMut(Submission) -> bool,
    ) -> io::Result<()> {
        for _ in 0..256 {
            if !input_ready()? {
                return Ok(());
            }
            if let Some(line) = self.tick(true)? {
                if !submit(line) {
                    return Ok(());
                }
            }
        }
        if input_ready()? {
            return Err(io::Error::other(
                "terminal input limit reached before first dispatch",
            ));
        }
        Ok(())
    }

    fn tick(&self, during_work: bool) -> io::Result<Option<Submission>> {
        let mut s = self.0.lock().unwrap();
        if s.dirty
            || (s.current.as_ref().is_some_and(|t| t.started.is_some())
                && s.redraw_at.elapsed().as_secs() >= 1)
        {
            s.redraw_at = std::time::Instant::now();
            s.draw()?;
        }
        if s.draft_review_pending {
            return Ok(None);
        }
        if !input_ready()? {
            return Ok(None);
        }
        let input = event::read()?;
        s.dirty = true;
        if matches!(input, KeyEvent::Resize(..)) {
            s.draw()?;
            return Ok(None);
        }
        // Only fresh keystrokes can answer a review. Each response goes to the
        // original one-use channel. Bracketed paste is ignored for both kinds.
        if let Some(a) = s.review.as_mut() {
            if let KeyEvent::Key(k) = input {
                if k.kind == KeyEventKind::Release {
                    return Ok(None);
                }
                if interrupt(k) {
                    interrupt_process();
                    return Ok(None);
                }
                if k.code == KeyCode::Esc {
                    let a = s.review.take().unwrap();
                    a.submit(false);
                    return Ok(None);
                }
                if !a.ready {
                    return Ok(None);
                }
                match k.code {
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
                    KeyCode::Char(c) if a.at_end && k.modifiers.is_empty() => a.push(c),
                    KeyCode::Enter => {
                        let a = s.review.take().unwrap();
                        // A leftover paste must never answer the next request.
                        discard_review_typeahead()?;
                        a.submit(true);
                    }
                    _ => {}
                }
            }
            return Ok(None);
        }
        if during_work
            && s.sessions.is_none()
            && s.storage_menu.is_none()
            && s.transcript_panel.is_none()
            && s.draft_menu.is_none()
            && matches!(&input, KeyEvent::Key(k) if k.code == KeyCode::Esc && k.kind == KeyEventKind::Press)
        {
            return Ok(Some("/stop".into()));
        }
        if !s.keyboard_visible {
            if let KeyEvent::Key(k) = input {
                if k.kind != KeyEventKind::Release {
                    if interrupt(k) {
                        interrupt_process();
                    } else if k.code == KeyCode::Esc {
                        s.sessions = None;
                        s.storage_menu = None;
                        s.transcript_panel = None;
                        s.draft_menu = None;
                    }
                }
            }
            return Ok(None);
        }
        if s.draft_menu.is_some() {
            if let KeyEvent::Key(k) = input {
                if k.kind != KeyEventKind::Press {
                    return Ok(None);
                }
                if interrupt(k) {
                    interrupt_process();
                } else if matches!(k.code, KeyCode::Esc | KeyCode::F(9)) {
                    s.draft_menu = None;
                    s.draft_review_pending = true;
                } else if k.modifiers.is_empty() {
                    return Ok(s.draft_action(k.code));
                }
            }
            return Ok(None);
        }
        if s.storage_menu.is_some() {
            if let KeyEvent::Key(k) = input {
                if k.kind != KeyEventKind::Press {
                    return Ok(None);
                }
                if interrupt(k) {
                    interrupt_process();
                    return Ok(None);
                }
                let action = match k.code {
                    KeyCode::Esc | KeyCode::F(8) => {
                        s.storage_menu = None;
                        return Ok(None);
                    }
                    KeyCode::Char('s') => "/storage sqlite",
                    KeyCode::Char('p') => "/storage postgres",
                    KeyCode::Char('r') => "/storage sync",
                    _ => return Ok(None),
                };
                s.storage_menu = None;
                return Ok(Some(action.into()));
            }
            return Ok(None);
        }
        if let Some(picker) = s.sessions.as_mut() {
            if let KeyEvent::Key(k) = input {
                if k.kind == KeyEventKind::Release {
                    return Ok(None);
                }
                if interrupt(k) {
                    interrupt_process();
                    return Ok(None);
                }
                match picker.key(k) {
                    sessions::KeyAction::Keep => (),
                    sessions::KeyAction::Close => s.sessions = None,
                    sessions::KeyAction::Open(command) => {
                        s.sessions = None;
                        return Ok(Some(command.into()));
                    }
                    sessions::KeyAction::Fork(turn) => {
                        discard_review_typeahead()?;
                        s.sessions = None;
                        s.reviewed_turn = Some(turn);
                        return Ok(Some("\0fork".into()));
                    }
                    sessions::KeyAction::Profile(index) => {
                        discard_review_typeahead()?;
                        s.sessions = None;
                        return Ok(Some(format!("\0profile:{index}").into()));
                    }
                }
            }
            return Ok(None);
        }
        if let Some(panel) = s.transcript_panel.as_mut() {
            if matches!(&input, KeyEvent::Key(k) if k.kind != KeyEventKind::Release && interrupt(*k))
            {
                interrupt_process();
                return Ok(None);
            }
            match panel.input(&input) {
                transcript::Action::Keep => return Ok(None),
                transcript::Action::Jump(turn, tool) => {
                    s.transcript_panel = None;
                    s.activity = Some(turn);
                    s.activity_expanded = true;
                    s.focused_tool = Some(tool);
                    s.reveal_activity = true;
                    return Ok(None);
                }
                transcript::Action::Draft(text) => {
                    discard_review_typeahead()?;
                    s.transcript_panel = None;
                    s.editor.insert_str(text);
                    s.editor.insert_newline();
                    s.push_notice("Excerpt in draft. Add a question and press Enter to send.");
                    return Ok(None);
                }
                transcript::Action::Close => {
                    s.transcript_panel = None;
                    return Ok(None);
                }
                transcript::Action::ResumeInput => s.transcript_panel = None,
            }
        }
        match input {
            KeyEvent::Key(mut k) if k.kind != KeyEventKind::Release => {
                // Crossterm can decode Escape followed immediately by '/' as
                // Alt+/. Dropping the slash would send a local /find as chat.
                if k.code == KeyCode::Char('/')
                    && k.modifiers == KeyModifiers::ALT
                    && s.editor.lines().iter().all(|line| line.trim().is_empty())
                {
                    k.modifiers = KeyModifiers::NONE;
                }
                match k.code {
                    _ if interrupt(k) => interrupt_process(),
                    KeyCode::F(1) => s.transcript_panel = Some(transcript::Panel::help()),
                    KeyCode::F(2) => s.toggle_activity(),
                    KeyCode::F(3) => s.move_activity(false),
                    KeyCode::F(4) => s.move_activity(true),
                    KeyCode::F(5) => s.transcript_panel = Some(transcript::Panel::tools("")),
                    KeyCode::F(6) => return Ok(Some("/sessions".into())),
                    KeyCode::F(7) => return Ok(Some("/model".into())),
                    KeyCode::F(8) => return Ok(Some("/storage".into())),
                    KeyCode::F(9) if during_work => {
                        s.push_notice("Draft actions are available when the chat is idle.")
                    }
                    KeyCode::F(9) if k.kind == KeyEventKind::Press => {
                        s.draft_menu = Some(DraftMenu::Actions);
                        s.draft_review_pending = true;
                    }
                    KeyCode::F(10) if !during_work => return Ok(Some("/agents".into())),
                    KeyCode::Char('f') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                        s.transcript_panel = Some(transcript::Panel::find(""));
                    }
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
                    KeyCode::End if k.modifiers == KeyModifiers::CONTROL && s.scroll > 0 => {
                        s.scroll = 0;
                    }
                    KeyCode::PageUp => s.scroll = s.scroll.saturating_add(s.scroll_step()),
                    KeyCode::PageDown => s.scroll = s.scroll.saturating_sub(s.scroll_step()),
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
                        let literal = s.literal_draft;
                        let command = if literal {
                            ""
                        } else {
                            text.split_whitespace().next().unwrap_or_default()
                        };
                        if s.model_mismatch()
                            && !text.trim().is_empty()
                            && (!command.starts_with('/')
                                || matches!(command, "/compact" | "/retry" | "/skill"))
                        {
                            s.push_notice("Choose this chat's saved model with F7 or /model. Your draft is still in the composer.");
                            return Ok(None);
                        }
                        s.replace_composer("", false);
                        match command {
                            "/copy" => {
                                let note = s.copy_latest(&text);
                                s.push_notice(&note);
                                return Ok(None);
                            }
                            "/tools" => {
                                let query = text
                                    .trim_start()
                                    .strip_prefix("/tools")
                                    .unwrap_or("")
                                    .trim();
                                s.transcript_panel = Some(transcript::Panel::tools(query));
                                return Ok(None);
                            }
                            "/find" => {
                                let query =
                                    text.trim_start().strip_prefix("/find").unwrap_or("").trim();
                                s.transcript_panel = Some(transcript::Panel::find(query));
                                return Ok(None);
                            }
                            "/help" => {
                                s.transcript_panel = Some(transcript::Panel::help());
                                return Ok(None);
                            }
                            _ => {}
                        }
                        if text.contains('\0') {
                            return Ok(None);
                        }
                        return Ok(Some(if literal {
                            Submission::literal(text)
                        } else {
                            text.into()
                        }));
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
                let safe_text = safe(&text, MAX_TEXT, true);
                if safe_text.len() + len <= MAX_TEXT {
                    s.editor.insert_str(safe_text);
                    s.command_choice = 0;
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
    fn replace_composer(&mut self, text: &str, literal: bool) {
        self.editor = editor();
        self.editor.insert_str(text);
        self.literal_draft = literal && !text.is_empty();
        self.recall = None;
        self.draft.clear();
        self.recall_draft_literal = false;
        self.command_choice = 0;
    }

    fn draft_action(&mut self, key: KeyCode) -> Option<Submission> {
        if matches!(self.draft_menu, Some(DraftMenu::Delete)) {
            if key != KeyCode::Char('y') {
                return None;
            }
        } else if key == KeyCode::Char('d') {
            self.draft_menu = Some(DraftMenu::Delete);
            self.draft_review_pending = true;
            return None;
        } else if !matches!(key, KeyCode::Char('s' | 'r' | 'e')) {
            return None;
        }
        self.draft_menu = None;
        self.draft_review_pending = true;
        let store = match &self.draft_store {
            Ok(store) => store,
            Err(error) => {
                self.push_notice(&error.clone());
                return None;
            }
        };
        if self.recall.is_some()
            && !self.draft.is_empty()
            && matches!(key, KeyCode::Char('s' | 'e'))
        {
            self.push_notice("Use Ctrl-N to return to the current draft first.");
            return None;
        }
        let text = self.editor.lines().join("\n");
        let result = match key {
            KeyCode::Char('s') if text.trim().is_empty() => {
                self.push_notice("The composer is empty.");
                return None;
            }
            KeyCode::Char('s') => store.stash(&text).map(|()| {
                self.replace_composer("", false);
                "Draft stashed for this project."
            }),
            KeyCode::Char('r') if !text.is_empty() => {
                self.push_notice("Empty the composer before restoring the stashed draft.");
                return None;
            }
            KeyCode::Char('r') => store.restore().map(|text| {
                self.replace_composer(&text, true);
                self.draft_review_pending = true;
                "Draft restored. Review it and press Enter when ready to send."
            }),
            KeyCode::Char('y') => store.delete().map(|()| "Stashed draft deleted."),
            KeyCode::Char('e') => return Some(EDIT_DRAFT.into()),
            _ => return None,
        };
        match result {
            Ok(notice) => self.push_notice(notice),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                self.push_notice("A draft is already stashed. Delete it before stashing another.")
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.push_notice("There is no stashed draft for this project.")
            }
            Err(error) => self.push_notice(&format!("Draft action failed. {error}")),
        }
        None
    }

    fn model_mismatch(&self) -> bool {
        self.saved_model.is_some() && self.saved_model != self.model
    }

    fn push_notice(&mut self, text: &str) {
        self.notices.push_back(safe(text, 8192, true));
        if self.notices.len() > 8 {
            self.notices.pop_front();
        }
    }

    fn scroll_step(&self) -> u16 {
        self.viewport
            .map_or(8, |(_, height, _)| height.saturating_sub(1).max(1))
    }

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
        if self.literal_draft {
            return Vec::new();
        }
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
            self.focused_tool = None;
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
        self.focused_tool = None;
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
                self.recall_draft_literal = self.literal_draft;
                prompts.len() - 1
            }
            (Some(i), false) => i.saturating_sub(1),
            (Some(i), true) => i.saturating_add(1),
        };
        self.recall = (i < prompts.len()).then_some(i);
        self.literal_draft = self.recall.is_some() || self.recall_draft_literal;
        self.editor = editor();
        self.editor
            .insert_str(prompts.get(i).copied().unwrap_or(&self.draft));
        self.command_choice = 0;
    }

    fn draw(&mut self) -> io::Result<()> {
        if self.draft_review_pending {
            if !drain_review_input()? {
                return Ok(());
            }
            self.draft_review_pending = false;
        }
        // Drain before showing a new confirmation, including when paging to
        // the end or returning from a terminal too small to show the review.
        let excerpt = matches!(&self.transcript_panel, Some(transcript::Panel::Excerpt { at_end, .. }) if !at_end || !self.keyboard_visible);
        let selection = self
            .sessions
            .as_ref()
            .is_some_and(|picker| picker.opening_review(self.keyboard_visible));
        if self.review.is_none() && (excerpt || selection) {
            discard_review_typeahead()?;
        }
        let model_mismatch = self.model_mismatch();
        let working = self
            .current
            .as_ref()
            .is_some_and(|turn| turn.started.is_some());
        let selected = self.selected_activity();
        let expanded = self.expanded_activity();
        let commands = self.commands();
        self.command_choice = self.command_choice.min(commands.len().saturating_sub(1));
        let Some(screen) = self.screen.as_mut() else {
            return Ok(());
        };
        self.dirty = false;
        let mut review_visible = false;
        screen.draw(|frame| {
            let area = frame.area();
            self.keyboard_visible = area.width >= MIN_COLUMNS && area.height >= MIN_ROWS;
            if !self.keyboard_visible {
                self.viewport = None;
                let hint = if self.review.is_some() {
                    "Enlarge terminal\nEsc denies this request"
                } else if self.transcript_panel.is_some() {
                    "Enlarge terminal\nEsc returns to chat"
                } else if self.sessions.is_some() || self.storage_menu.is_some() || self.draft_menu.is_some() {
                    "Enlarge terminal\nEsc closes the picker"
                } else if working {
                    "Enlarge terminal\nEsc cancels the turn"
                } else {
                    "Enlarge terminal\nCtrl-C to exit"
                };
                frame.render_widget(Paragraph::new(hint).wrap(Wrap { trim: true }), area);
                if let Some(a) = self.review.as_mut() {
                    a.ready = false;
                    a.at_end = false;
                    a.typed.clear();
                }
                return;
            }
            let compact = area.width < 74;
            let show_profile = self.review.is_none() && (!compact || area.height >= 14);
            let footer_rows =
                u16::from(compact && area.height >= 14 && self.review.is_none()) + 1;
            let composer_rows =
                (self.editor.lines().len().min(8) as u16 + 2).clamp(3, (area.height / 3).max(3));
            let [header, body, suggestions, composer, footer] = Layout::vertical([
                Constraint::Length(
                    2 + u16::from(show_profile) + u16::from(self.saved_summary.is_some()),
                ),
                Constraint::Min(1),
                Constraint::Length(if self.review.is_none() {
                    (commands.len() as u16).min((area.height / 5).clamp(1, 5))
                } else {
                    0
                }),
                Constraint::Length(composer_rows),
                Constraint::Length(footer_rows),
            ])
            .areas(area);
            let model = self
                .model
                .as_ref()
                .map_or("Not configured".to_owned(), |value| {
                    safe(&value.model, 200, false)
                });
            let mut title = Vec::new();
            if !compact {
                title.push(Span::styled(
                    "  ◆ SOULSTEADS  /  HARNESS   ",
                    Style::default().fg(TEAL).add_modifier(Modifier::BOLD),
                ));
            }
            title.push(Span::styled("Model: ", Style::default().fg(MUTED)));
            title.push(Span::styled(model, Style::default().fg(BLUE).add_modifier(Modifier::BOLD)));
            let workspace = if compact && self.workspace.starts_with('/') {
                self.workspace
                    .rsplit('/')
                    .next()
                    .filter(|name| !name.is_empty())
                    .map_or_else(|| self.workspace.clone(), |name| format!("…/{name}"))
            } else {
                self.workspace.clone()
            };
            let mut header_lines = vec![Line::from(title)];
            if show_profile {
                let profile = if compact {
                    format!("Profile: {}", self.profile)
                } else {
                    format!("  Profile: {} · Agent: {}", self.profile, self.label)
                };
                header_lines.push(styled(profile, MUTED));
            }
            header_lines.push(styled(
                if compact {
                    workspace
                } else {
                    format!("  {workspace}")
                },
                MUTED,
            ));
            if let Some(saved) = self.saved_model.as_ref().filter(|_| model_mismatch) {
                let saved_model = safe(&saved.model, 200, false);
                header_lines.push(styled(
                    if compact {
                        format!("Saved model: {saved_model}")
                    } else {
                        format!("  Saved model: {saved_model} · Choose its profile with /model")
                    },
                    AMBER,
                ));
            } else if let Some(summary) = &self.saved_summary {
                header_lines.push(styled(format!("  {summary}"), AMBER));
            }
            frame.render_widget(Paragraph::new(header_lines), header);
            if let (None, Some(menu)) = (&self.review, &self.draft_menu) {
                self.viewport = None;
                let controls = match menu {
                    DraftMenu::Actions => "S  Stash and clear the composer\nR  Restore into an empty composer\nD  Delete the stash\nE  Open external editor\nEsc  Back",
                    DraftMenu::Delete => "Delete the stashed draft for this project?\n\nY  Delete · Esc  Back",
                };
                frame.render_widget(
                    Paragraph::new(controls)
                        .wrap(Wrap { trim: true })
                        .block(block(" Drafts ", EDGE)),
                    body.union(suggestions).union(composer).union(footer),
                );
                return;
            }
            if let (None, Some(message)) = (&self.review, &self.storage_menu) {
                self.viewport = None;
                frame.render_widget(
                    Paragraph::new(format!(
                        "S SQLite · P PostgreSQL\nR Review sync · Esc back\n\n{message}"
                    ))
                    .wrap(Wrap { trim: true })
                    .block(block(" Settings storage ", EDGE)),
                    body.union(suggestions).union(composer).union(footer),
                );
                return;
            }
            if let (None, Some(picker)) = (&self.review, self.sessions.as_mut()) {
                self.viewport = None;
                picker.render(
                    frame,
                    body.union(suggestions).union(composer).union(footer),
                    compact,
                );
                return;
            }
            if let (None, Some(panel)) = (&self.review, self.transcript_panel.as_mut()) {
                self.viewport = None;
                panel.render(
                    frame,
                    body.union(suggestions).union(composer).union(footer),
                    self.past.iter().chain(self.current.iter()),
                    self.tool_icons,
                    self.display.show_elapsed,
                );
                return;
            }
            if let Some(a) = self.review.as_mut() {
                self.viewport = None;
                let available = body.union(composer);
                let hint_rows = available.height.saturating_sub(3).min(2);
                let [details, hint] =
                    Layout::vertical([Constraint::Min(1), Constraint::Length(hint_rows)])
                        .areas(available);
                let review_text = review::Review::text(a.title, &a.detail);
                let p = Paragraph::new(review_text)
                    .wrap(Wrap { trim: false })
                    .style(Style::default().fg(INK));
                let height = details.height.saturating_sub(2);
                let limit = (p
                    .line_count(details.width.saturating_sub(2))
                    .min(u16::MAX as usize) as u16)
                    .saturating_sub(height);
                a.scroll = a.scroll.min(limit);
                a.step = height;
                review_visible = height > 0;
                // Hold back the entire review, including the title and Esc
                // hint, until fresh input can no longer be discarded.
                if !a.ready {
                    return;
                }
                a.at_end = review_visible && a.scroll == limit;
                frame.render_widget(
                    p.scroll((a.scroll, 0)).block(block(a.title, AMBER)),
                    details,
                );
                let prompt = a.prompt(compact);
                frame.render_widget(
                    Paragraph::new(prompt)
                        .wrap(Wrap { trim: false })
                        .style(Style::default().fg(AMBER)),
                    hint,
                );
                frame.render_widget(
                    Paragraph::new(if a.question() {
                        "Esc skip · Ctrl-C cancel"
                    } else if compact {
                        "Esc deny · Ctrl-C cancel"
                    } else {
                        "  Esc deny  ·  Ctrl-C cancel turn"
                    })
                    .style(Style::default().fg(MUTED)),
                    footer,
                );
                return;
            }
            let mut lines = Vec::new();
            let mut activity_line = None;
            for (i, t) in self.past.iter().chain(self.current.iter()).enumerate() {
                lines.push(Line::from(vec![
                    Span::styled(format!("T{}  ", i + 1), Style::default().fg(MUTED)),
                    Span::styled("YOU  ", Style::default().fg(VIOLET).add_modifier(Modifier::BOLD)),
                ]).right_aligned());
                lines.extend(
                    t.user
                        .lines()
                        .map(|line| styled(format!("{line}  "), INK).right_aligned()),
                );
                lines.push(Line::default());
                if t.tool_total > 0 {
                    let is_expanded = expanded == Some(i);
                    let is_selected = selected == Some(i);
                    let focus = self.focused_tool.filter(|_| is_expanded);
                    if is_selected {
                        activity_line = Some(lines.len() + focus.map_or(0, |index| index + 1));
                    }
                    lines.push(t.summary(is_selected, is_expanded, self.tool_icons));
                    if is_expanded {
                        lines.extend(t.details(focus, self.tool_icons, self.display.show_elapsed));
                    }
                    lines.push(Line::default());
                }
                if !t.messages.is_empty() || !t.delta.is_empty() {
                    lines.push(styled("  HARNESS", TEAL).style(Style::default().add_modifier(Modifier::BOLD)));
                    for text in t
                        .messages
                        .iter()
                        .map(String::as_str)
                        .chain((!t.delta.is_empty()).then_some(t.delta.as_str()))
                    {
                        if self.display.render_markdown {
                            lines.extend(markdown::render(text));
                        } else {
                            lines.extend(text.lines().map(|line| styled(format!("  {line}"), INK)));
                        }
                    }
                }
                lines.push(t.status_line(self.display.show_elapsed));
                lines.push(Line::default());
            }
            if lines.is_empty() {
                lines.extend([
                    Line::default(),
                    styled("  Your session starts here.", INK).style(Style::default().add_modifier(Modifier::BOLD)),
                    styled("  Ask a question or type / for commands.", MUTED),
                ]);
                if body.height >= 9 && self.notices.is_empty() {
                    lines.push(Line::default());
                    for (key, label) in [("F5", "Inspect tool calls"), ("F6", "Resume a session"), ("F9", "Manage drafts")] {
                        lines.push(Line::from(vec![
                            Span::styled(format!("  {key}  "), Style::default().fg(TEAL).add_modifier(Modifier::BOLD)),
                            Span::styled(label, Style::default().fg(INK)),
                        ]));
                    }
                }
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
            if self.scroll > 0 {
                if let Some((width, height, previous_max)) = self.viewport {
                    if body.width == width && body.height == height {
                        self.scroll = max.saturating_sub(previous_max.saturating_sub(self.scroll));
                    }
                }
            }
            self.scroll = self.scroll.min(max);
            self.viewport = Some((body.width, body.height, max));
            if let Some(row) = marker {
                let start = max - self.scroll;
                if row < start || row >= start.saturating_add(body.height) {
                    self.scroll = max.saturating_sub(row.saturating_sub(body.height.saturating_sub(1).min(2)));
                }
            }
            frame.render_widget(p.scroll((max - self.scroll, 0)), body);
            render_commands(frame, suggestions, &commands, self.command_choice);
            let (label, accent) = if model_mismatch {
                (" Compose · choose model ", AMBER)
            } else if working {
                (" Compose · queue ", BLUE)
            } else if self.literal_draft {
                (" Compose · literal ", VIOLET)
            } else {
                (" Compose ", TEAL)
            };
            self.editor.set_block(block(label, accent));
            frame.render_widget(&self.editor, composer);
            let hints = if footer.width >= 104 {
                "  Enter send · Ctrl-F find · F2 activity · F5 tools · F6 sessions · F7 models · F8 storage · F9 drafts"
            } else if footer.width >= 86 {
                "  Enter send · Ctrl-F find · F2 activity · F5 tools · F6 sessions · F9 drafts · F1 help"
            } else {
                "  Enter send · Ctrl-F find · F5 tools · F6 sessions · F1 help"
            };
            let footer_text = if !commands.is_empty() {
                if compact {
                    "↑/↓ choose · Tab complete".into()
                } else {
                    format!("  ↑/↓ choose · Tab complete · {}/{} commands", self.command_choice + 1, commands.len())
                }
            } else if working && compact {
                "Esc cancel · Enter queue".into()
            } else if working {
                "  Esc cancel · Enter queue · F2 activity · F5 tools · PgUp/PgDn scroll".into()
            } else if model_mismatch && compact && footer.height > 1 {
                "Choose the saved model to send\nF6 sessions · F7 models".into()
            } else if model_mismatch {
                "F7 choose saved model · F6 sessions".into()
            } else if self.scroll > 0 {
                "Earlier · Ctrl-End latest".into()
            } else if compact && footer.height > 1 {
                "Enter send · Alt+Enter ↵\nF9 drafts · Ctrl-F find · /help".into()
            } else if compact {
                "Enter send · Ctrl-F find".into()
            } else if !self.session.is_empty() && usize::from(footer.width) >= hints.len() + 11 {
                format!(
                    "{hints} · {}",
                    self.session.chars().take(8).collect::<String>()
                )
            } else {
                hints.into()
            };
            frame.render_widget(
                Paragraph::new(footer_text).style(Style::default().fg(if !commands.is_empty() { TEAL } else if model_mismatch { AMBER } else { MUTED })),
                footer,
            );
        })?;
        if let Some(a) = self.review.as_mut() {
            if !review_visible {
                a.ready = false;
                return Ok(());
            }
            if !a.ready {
                // Drop any pending type-ahead on the transition to a review.
                // Don't arm until the prior input queue is empty.
                for _ in 0..64 {
                    if !review_input_ready()? {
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
                if a.ready {
                    // Present the review before tick reads the next event.
                    return self.draw();
                }
                self.dirty = true;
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
        if let Event::McpServer { report } = &env.event {
            for note in report.schema_limit_notes().take(3) {
                s.push_notice(&note);
            }
        }
        let selected_session_matches = s.session == env.session_id;
        let Some(t) = s.current.as_mut() else {
            return;
        };
        match &env.event {
            Event::RunStarted { .. }
                if selected_session_matches
                    && env.check_id.is_none()
                    && soulsteads_harness::journal::valid_session_id(&env.session_id)
                    && t.usage_identity.is_none()
                    && t.usage_selected_session
                        .as_ref()
                        .is_none_or(|selected| selected == &env.session_id) =>
            {
                if let Some(run) = env.run_id.as_ref().filter(|run| !run.is_empty()) {
                    t.usage_identity = Some((env.session_id.clone(), run.clone()));
                }
            }
            Event::ModelRequest { .. } => {
                t.delta.clear();
            }
            Event::ModelResponse {
                prompt_tokens,
                completion_tokens,
                ..
            } => {
                if !t.usage_verified {
                    t.usage.add(*prompt_tokens, *completion_tokens);
                }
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
                call_id,
                name,
                status,
                output,
                truncated,
                ..
            } => {
                t.tool(call_id, status);
                if name == soulsteads_harness::workspace_edit::TOOL {
                    let details = if *truncated {
                        "Edit result reached the output limit. Use workspace-edit recover for the full result.".into()
                    } else {
                        soulsteads_harness::interactive::workspace_edit_result(output)
                            .unwrap_or_else(|| safe(output, 1024, true))
                    };
                    s.push_notice(&details);
                }
            }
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

#[cfg(test)]
mod activity_tests {
    use super::*;

    #[test]
    fn final_usage_matches_reopen_without_reading_another_session() {
        use soulsteads_harness::journal::{Record, SessionIdentity, SessionStore};
        use soulsteads_harness::{RunOutcome, RunStatus};

        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::new(root.path(), "tester");
        let session = "session-0001";
        let run = "run-0001";
        let identity = SessionIdentity {
            provider: "synthetic".into(),
            endpoint_sha256: "e".into(),
            model: "fixture".into(),
            system_sha256: "s".into(),
            instructions: vec![],
            workspace: None,
            tools: vec![],
        };
        let write_fixture = |id: &str, worker: u64, checker: u64| {
            let mut journal = store.create(id, &identity).unwrap();
            journal
                .append(&Record::RunStarted {
                    run_id: run.into(),
                    system_sha256: "s".into(),
                })
                .unwrap();
            journal
                .append(&Record::UserMessage {
                    run_id: run.into(),
                    content: "fixture".into(),
                    a2a: None,
                    images: vec![],
                })
                .unwrap();
            for (ordinal, check_id, input, output) in
                [(1, None, worker, 3), (2, Some("checker"), checker, 2)]
            {
                journal
                    .append(&Record::ModelUsage {
                        run_id: run.into(),
                        ordinal,
                        check_id: check_id.map(str::to_owned),
                        prompt_tokens: Some(input),
                        completion_tokens: Some(output),
                        details: Default::default(),
                        served_model: None,
                    })
                    .unwrap();
            }
            journal
                .append(&Record::RunFinished {
                    run_id: run.into(),
                    status: "completed".into(),
                    reason: None,
                    provider_failure: None,
                    context_limit: None,
                })
                .unwrap();
        };
        write_fixture(session, 12, 7);
        // A real second private journal has the same run ID but distinctive
        // totals. A mismatched outcome must never supply its usage.
        write_fixture("session-0002", 99, 99);
        let path = store.path(session).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let other_path = store.path("session-0002").unwrap();
        let other_bytes = std::fs::read(&other_path).unwrap();

        let view = View::new();
        view.begin_turn("fixture", Some(session));
        let emit = |event| {
            view.emit(&Envelope {
                seq: 1,
                ts_ms: 0,
                session_id: session.into(),
                run_id: Some(run.into()),
                check_id: None,
                event,
            })
        };
        emit(Event::SessionStarted {
            agent_id: "tester".into(),
            model: "fixture".into(),
            resumed: false,
            repaired_tail: false,
        });
        emit(Event::RunStarted {
            system_sha256: "s".into(),
        });
        emit(Event::ModelResponse {
            turn: 1,
            content_bytes: 0,
            tool_calls: 0,
            finish_reason: None,
            served_model: None,
            prompt_tokens: Some(12),
            completion_tokens: Some(3),
        });
        let outcome = |session_id: &str| {
            Ok(RunOutcome {
                session_id: session_id.into(),
                run_id: run.into(),
                status: RunStatus::Completed,
                reason: None,
                final_text: None,
                turns: 1,
                tool_calls: 0,
                error: None,
            })
        };
        view.end_turn(&store, &outcome("session-0002"));
        {
            let state = view.0.lock().unwrap();
            let t = state.current.as_ref().unwrap();
            assert!(!t.usage_verified);
            assert_eq!((t.usage.prompt_tokens, t.usage.completion_tokens), (12, 3));
        }
        view.end_turn(&store, &outcome(session));
        let reopened = history::History::load(&store, session).unwrap();
        let saved = reopened.turns.back().unwrap();
        let state = view.0.lock().unwrap();
        let live = state.current.as_ref().unwrap();
        assert!(live.usage_verified && saved.usage_verified);
        assert_eq!(
            (live.usage.prompt_tokens, live.usage.completion_tokens),
            (19, 5)
        );
        assert_eq!(
            (live.usage.prompt_tokens, live.usage.completion_tokens),
            (saved.usage.prompt_tokens, saved.usage.completion_tokens)
        );
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        assert_eq!(std::fs::read(other_path).unwrap(), other_bytes);
    }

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
