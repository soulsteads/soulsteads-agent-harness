use super::{block, safe, styled, EDGE, INK, MUTED, TEAL};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::Line,
    widgets::{Paragraph, Wrap},
    Frame,
};
use soulsteads_harness::journal::{fork::TurnPoint, RecentSessions};
use std::time::{Duration, SystemTime};

struct Entry {
    id: String,
    title: String,
    comparison: Vec<String>,
    model: String,
    age: String,
    searchable: String,
    resume: bool,
    turn: Option<TurnPoint>,
}

pub(super) struct Picker {
    entries: Vec<Entry>,
    query: String,
    selected: usize,
    page_size: usize,
    current: Option<String>,
    heading: &'static str,
    mode: Mode,
    review: bool,
}

#[derive(PartialEq, Eq)]
enum Mode {
    Sessions,
    Search,
    Profiles,
    Continuation,
    Timeline,
}

pub(super) enum KeyAction {
    Keep,
    Close,
    Open(String),
    Profile(usize),
    Fork(TurnPoint),
}

impl Picker {
    pub(super) fn new(recent: RecentSessions, current: Option<&str>) -> Self {
        let now = SystemTime::now();
        Self {
            entries: recent
                .sessions
                .into_iter()
                .map(|session| {
                    let title = safe(
                        session.title.as_deref().unwrap_or("Untitled session"),
                        200,
                        false,
                    );
                    let model = safe(&session.model, 120, false);
                    let project = safe(
                        session.project.as_deref().unwrap_or("No project"),
                        240,
                        false,
                    );
                    let lineage = session
                        .parent
                        .as_deref()
                        .map(|parent| format!(" · fork of {}", safe(parent, 64, false)))
                        .unwrap_or_default();
                    let archived = if session.archived { "Archived · " } else { "" };
                    let title = format!("{archived}{title}");
                    let model = format!("{model} · {project}{lineage}");
                    let searchable = format!("{} {title} {model}", session.id).to_lowercase();
                    Entry {
                        id: session.id,
                        comparison: Vec::new(),
                        title,
                        model,
                        age: age(now.duration_since(session.modified).unwrap_or_default()),
                        searchable,
                        resume: false,
                        turn: None,
                    }
                })
                .collect(),
            query: String::new(),
            selected: 0,
            page_size: 0,
            current: current.map(str::to_owned),
            heading: match (
                recent.branches,
                recent.archived,
                recent.all_projects,
                recent.limited,
            ) {
                (true, true, _, _) => " Archived forks ",
                (true, false, _, _) => " Conversation forks ",
                (_, true, true, _) => " Archived sessions · all projects ",
                (_, true, false, _) => " Archived sessions ",
                (_, _, true, _) => " Saved sessions · all projects ",
                (_, _, _, true) => " Recent sessions ",
                _ => " Saved sessions ",
            },
            mode: Mode::Sessions,
            review: false,
        }
    }

    pub(super) fn search(
        found: soulsteads_harness::journal::catalog::ConversationMatches,
        current: Option<&str>,
    ) -> Self {
        let heading = match (found.matches.is_empty(), found.limited) {
            (true, true) => " No matches · limited ",
            (true, false) => " No project matches ",
            (false, true) => " Matches · limited ",
            (false, false) => " Project matches ",
        };
        let entries = found
            .matches
            .into_iter()
            .map(|hit| {
                let title = safe(hit.snippet.as_deref().unwrap_or_default(), 440, false);
                let model = hit.record.map_or_else(
                    || "Title".to_string(),
                    |n| format!("{} · record {n}", hit.source),
                );
                Entry {
                    searchable: format!("{} {title} {model}", hit.session_id).to_lowercase(),
                    title,
                    model,
                    age: "Match".into(),
                    id: hit.session_id,
                    comparison: Vec::new(),
                    resume: false,
                    turn: None,
                }
            })
            .collect();
        Self {
            entries,
            query: String::new(),
            selected: 0,
            page_size: 0,
            current: current.map(str::to_owned),
            heading,
            mode: Mode::Search,
            review: false,
        }
    }

    pub(super) fn profiles(choices: &[crate::terminal_config::ProfileChoice]) -> Self {
        Self {
            entries: choices
                .iter()
                .enumerate()
                .map(|(index, choice)| Entry {
                    id: (index + 1).to_string(),
                    title: choice.model.clone(),
                    comparison: choice.comparison.clone(),
                    model: choice.id.clone(),
                    age: choice.origin.clone(),
                    searchable: format!("{} {} {}", choice.model, choice.id, choice.origin)
                        .to_lowercase(),
                    resume: choice.resume,
                    turn: None,
                })
                .collect(),
            query: String::new(),
            selected: 0,
            page_size: 0,
            current: choices
                .iter()
                .position(|choice| choice.active)
                .map(|index| (index + 1).to_string()),
            heading: " Saved model profiles ",
            mode: if choices
                .first()
                .is_some_and(|choice| choice.transfer.is_some())
            {
                Mode::Continuation
            } else {
                Mode::Profiles
            },
            review: choices
                .first()
                .is_some_and(|choice| choice.transfer.is_some()),
        }
    }

    pub(super) fn timeline(turns: Vec<TurnPoint>) -> Self {
        Self {
            entries: turns
                .into_iter()
                .map(|turn| {
                    let title = safe(turn.preview(), 204, false);
                    let id = turn.record().to_string();
                    Entry {
                        searchable: format!("{id} {title}").to_lowercase(),
                        title,
                        id,
                        age: String::new(),
                        model: String::new(),
                        resume: false,
                        turn: Some(turn),
                        comparison: Vec::new(),
                    }
                })
                .collect(),
            query: String::new(),
            selected: 0,
            page_size: 0,
            current: None,
            heading: " Recent completed turns ",
            mode: Mode::Timeline,
            review: false,
        }
    }

    fn matching(&self) -> impl Iterator<Item = &Entry> {
        let query = self.query.to_lowercase();
        self.entries.iter().filter(move |entry| {
            query
                .split_whitespace()
                .all(|word| entry.searchable.contains(word))
        })
    }

    pub(super) fn opening_review(&self, visible: bool) -> bool {
        self.review && (!visible || self.page_size == 0)
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> KeyAction {
        match key.code {
            KeyCode::Esc | KeyCode::F(6) | KeyCode::F(7) => return KeyAction::Close,
            KeyCode::Char('y')
                if self.review
                    && self.page_size != 0
                    && key.kind == KeyEventKind::Press
                    && key.modifiers.is_empty() =>
            {
                return self
                    .matching()
                    .nth(self.selected)
                    .map_or(KeyAction::Keep, |entry| {
                        if let Some(turn) = &entry.turn {
                            KeyAction::Fork(turn.clone())
                        } else {
                            KeyAction::Profile(entry.id.parse().expect("profile index"))
                        }
                    });
            }
            KeyCode::Enter if !self.review && self.page_size != 0 => {
                if !matches!(self.mode, Mode::Sessions | Mode::Search)
                    && self.matching().nth(self.selected).is_some()
                {
                    self.review = true;
                    self.page_size = 0;
                    return KeyAction::Keep;
                }
                return self
                    .matching()
                    .nth(self.selected)
                    .map_or(KeyAction::Keep, |entry| {
                        KeyAction::Open(format!("/resume {}", entry.id))
                    });
            }
            _ if self.review => {}
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(self.matching().count().saturating_sub(1))
            }
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(self.page_size),
            KeyCode::PageDown => {
                self.selected =
                    (self.selected + self.page_size).min(self.matching().count().saturating_sub(1));
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.selected = 0;
            }
            KeyCode::Char(c)
                if !(c.is_control()
                    || key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT))
                    && self.query.len() + c.len_utf8() <= 128 =>
            {
                self.query.push(c);
                self.selected = 0;
            }
            _ => {}
        }
        KeyAction::Keep
    }

    pub(super) fn render(&mut self, frame: &mut Frame<'_>, area: Rect, compact: bool) {
        if self.review {
            let details = self.matching().nth(self.selected).map(|entry| {
                if self.mode == Mode::Timeline {
                    return Paragraph::new(vec![
                        styled(format!("Through record {}", entry.id), INK),
                        styled(format!("Prompt: {}", safe(&entry.title, 240, false)), INK),
                        styled("Keeps current files and original session.", MUTED),
                        styled("No tools replayed.", MUTED),
                        styled("y forks · Esc cancels", TEAL),
                    ])
                    .wrap(Wrap { trim: false })
                    .block(block(" Review fork ", EDGE));
                }
                let mut lines = vec![
                    styled(format!("Model: {}", safe(&entry.title, 256, false)), INK),
                    styled(format!("Profile: {}", safe(&entry.model, 120, false)), INK),
                ];
                lines.extend(
                    entry
                        .comparison
                        .iter()
                        .map(|line| styled(line.clone(), INK)),
                );
                lines.push(styled(
                    if self.mode == Mode::Continuation {
                        "y creates child · Esc cancels"
                    } else if entry.resume {
                        "y uses saved model · Esc cancels"
                    } else {
                        "y starts fresh · Esc cancels"
                    },
                    TEAL,
                ));
                Paragraph::new(lines)
                    .wrap(Wrap { trim: false })
                    .block(block(
                        if self.mode == Mode::Continuation {
                            " Review model continuation "
                        } else if entry.resume {
                            " Review saved model "
                        } else {
                            " Review new chat "
                        },
                        EDGE,
                    ))
            });
            if let Some(details) = details {
                self.page_size = usize::from(
                    details.line_count(area.width.saturating_sub(2))
                        <= usize::from(area.height.saturating_sub(2)),
                );
                if self.page_size == 0 {
                    frame.render_widget(
                        Paragraph::new(if self.mode == Mode::Timeline {
                            "Enlarge to review the fork.\nEsc cancels."
                        } else {
                            "Enlarge to review the complete profile.\nEsc cancels."
                        })
                        .wrap(Wrap { trim: true }),
                        area,
                    );
                } else {
                    frame.render_widget(details, area);
                }
            }
            return;
        }
        let [filter, items, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(if compact { 2 } else { 1 }),
        ])
        .areas(area);
        frame.render_widget(
            Paragraph::new(format!(" Filter: {}▏", safe(&self.query, 128, false)))
                .style(Style::default().fg(INK)),
            filter,
        );
        let row_height = if compact { 1 } else { 2 };
        self.page_size = usize::from(items.height.saturating_sub(2) / row_height);
        let entries: Vec<_> = self.matching().collect();
        let mut lines = Vec::new();
        if entries.is_empty() {
            lines.push(styled(
                if self.mode == Mode::Timeline {
                    if self.query.is_empty() {
                        "  No completed turns"
                    } else {
                        "  No matching turns"
                    }
                } else if self.mode == Mode::Search {
                    "  No matching conversations"
                } else if self.query.is_empty() && self.mode == Mode::Profiles {
                    "  No compatible profiles"
                } else if self.mode == Mode::Profiles {
                    "  No matching profiles"
                } else if self.query.is_empty() {
                    "  No saved sessions"
                } else {
                    "  No matching sessions"
                },
                MUTED,
            ));
        }
        let first = self
            .selected
            .saturating_sub(self.page_size.saturating_sub(1));
        for (position, entry) in entries.iter().enumerate().skip(first).take(self.page_size) {
            let selected = position == self.selected;
            let active = self.current.as_deref() == Some(entry.id.as_str());
            let marker = if selected { "›" } else { " " };
            let current = if active && self.mode == Mode::Profiles {
                " · active profile"
            } else if active {
                " · current session"
            } else if entry.resume {
                " · for this session"
            } else {
                ""
            };
            let label = format!(" {marker} {}{current}", entry.title);
            lines.push(if selected {
                Line::styled(
                    label,
                    Style::default().fg(TEAL).add_modifier(Modifier::BOLD),
                )
            } else {
                styled(label, INK)
            });
            if !compact {
                let detail = if self.mode == Mode::Timeline {
                    format!("   Through record {}", entry.id)
                } else if self.mode == Mode::Profiles {
                    format!("   {} · {}", entry.model, entry.age)
                } else {
                    format!("   {} · {} · {}", entry.age, entry.model, entry.id)
                };
                lines.push(styled(detail, MUTED));
            }
        }
        frame.render_widget(
            Paragraph::new(lines).block(block(self.heading, EDGE)),
            items,
        );
        let shortcuts = if !matches!(self.mode, Mode::Sessions | Mode::Search) {
            " ↑↓ · Enter review · Esc back"
        } else if compact {
            " ↑↓ · Enter open · Esc back"
        } else if self.mode == Mode::Search {
            "  ↑/↓ select · Enter open · Esc back · Type to filter these results"
        } else {
            "  ↑/↓ select · Enter open · Esc back · /resume ID for older sessions"
        };
        let mut hints = Vec::new();
        if compact {
            hints.push(styled(
                entries
                    .get(self.selected)
                    .map_or_else(String::new, |entry| {
                        let short_id = entry.id.chars().take(8).collect::<String>();
                        if self.mode == Mode::Timeline {
                            format!(" Through record {}", entry.id)
                        } else if self.mode == Mode::Profiles {
                            format!(" Profile: {}", safe(&entry.model, 120, false))
                        } else {
                            format!(" {} · {}", short_id, entry.model)
                        }
                    }),
                MUTED,
            ));
        }
        hints.push(styled(shortcuts, MUTED));
        frame.render_widget(Paragraph::new(hints), footer);
    }
}

fn age(duration: Duration) -> String {
    let minutes = duration.as_secs() / 60;
    match minutes {
        0 => "Now".into(),
        1..=59 => format!("{minutes}m ago"),
        60..=1439 => format!("{}h ago", minutes / 60),
        _ => format!("{}d ago", minutes / 1440),
    }
}
