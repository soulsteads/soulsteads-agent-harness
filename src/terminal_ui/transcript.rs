use super::{block, safe, styled, Turn, AMBER, COMMANDS, EDGE, INK, MUTED, TEAL};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
    Frame,
};
use regex::RegexBuilder;

const MAX_QUERY: usize = 256;

pub(super) enum Action {
    Keep,
    Close,
    ResumeInput,
    Draft(String),
}

pub(super) enum Panel {
    Help {
        scroll: u16,
        page: u16,
    },
    Find(Finder),
    Excerpt {
        review: soulsteads_harness::excerpt::Review,
        scroll: u16,
        page: u16,
        at_end: bool,
    },
}

impl Panel {
    pub(super) fn excerpt(review: soulsteads_harness::excerpt::Review) -> Self {
        Self::Excerpt {
            review,
            scroll: 0,
            page: 1,
            at_end: false,
        }
    }

    pub(super) fn help() -> Self {
        Self::Help { scroll: 0, page: 1 }
    }

    pub(super) fn find(query: &str) -> Self {
        Self::Find(Finder {
            query: safe(query, MAX_QUERY, false),
            selected: 0,
            count: 0,
        })
    }

    pub(super) fn input(&mut self, input: &Event) -> Action {
        let key = match input {
            Event::Key(key) if key.kind != KeyEventKind::Release => key,
            Event::Paste(_) if matches!(self, Self::Excerpt { .. }) => return Action::Keep,
            Event::Paste(text) => {
                if let Self::Find(finder) = self {
                    finder.append(text.lines().next().unwrap_or_default());
                    return Action::Keep;
                }
                return Action::ResumeInput;
            }
            _ => return Action::Keep,
        };
        if key.code == KeyCode::Esc {
            return Action::Close;
        }
        match self {
            Self::Excerpt {
                review,
                scroll,
                page,
                at_end,
            } => match key.code {
                KeyCode::Up => *scroll = scroll.saturating_sub(1),
                KeyCode::Down => *scroll = scroll.saturating_add(1),
                KeyCode::PageUp => *scroll = scroll.saturating_sub(*page),
                KeyCode::PageDown => *scroll = scroll.saturating_add(*page),
                KeyCode::Char('y')
                    if *at_end && key.kind == KeyEventKind::Press && key.modifiers.is_empty() =>
                {
                    return Action::Draft(std::mem::take(&mut review.attachment))
                }
                _ => {}
            },
            Self::Help { scroll, page } => match key.code {
                KeyCode::Up => *scroll = scroll.saturating_sub(1),
                KeyCode::Down => *scroll = scroll.saturating_add(1),
                KeyCode::PageUp => *scroll = scroll.saturating_sub(*page),
                KeyCode::PageDown => *scroll = scroll.saturating_add(*page),
                _ => return Action::ResumeInput,
            },
            Self::Find(finder) => match key.code {
                KeyCode::Up if finder.count != 0 => {
                    finder.selected = finder.selected.checked_sub(1).unwrap_or(finder.count - 1);
                }
                KeyCode::Down | KeyCode::Enter if finder.count != 0 => {
                    finder.selected = (finder.selected + 1) % finder.count;
                }
                KeyCode::Backspace => {
                    finder.query.pop();
                    finder.selected = 0;
                }
                KeyCode::Char(c)
                    if !c.is_control()
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    let mut bytes = [0; 4];
                    finder.append(c.encode_utf8(&mut bytes));
                }
                _ => {}
            },
        }
        Action::Keep
    }

    pub(super) fn render<'a>(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        turns: impl Iterator<Item = &'a Turn>,
    ) {
        let (title, hint) = match self {
            Self::Help { .. } => (" Chat help ", "↑/↓ or PgUp/PgDn · Esc"),
            Self::Excerpt { .. } => (" Review excerpt ", ""),
            Self::Find(_) => (" Find in transcript ", "↑/↓ results · Esc close"),
        };
        let outline = block(title, EDGE);
        let inner = outline.inner(area);
        frame.render_widget(outline, area);
        let [body, footer] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
        frame.render_widget(Paragraph::new(styled(hint, MUTED)), footer);
        match self {
            Self::Help { scroll, page } => {
                let lines = [
                    styled("/find [text]  Search loaded chat", TEAL),
                    styled("Ctrl-F        Find with draft intact", MUTED),
                    styled("/copy [code]  Copy latest reply", TEAL),
                ]
                .into_iter()
                .chain(
                    COMMANDS
                        .iter()
                        .filter(|(name, _)| !matches!(*name, "/find" | "/copy"))
                        .map(|(name, description)| styled(format!("{name}  {description}"), INK)),
                )
                .chain([
                    styled("Alt+Enter  New line", MUTED),
                    styled("Ctrl-P/Ctrl-N  Recall prompts", MUTED),
                    styled(
                        "F9  Stash, restore, delete or externally edit drafts",
                        MUTED,
                    ),
                    styled("F2 activity · F3/F4 choose turn", MUTED),
                    styled("F6 sessions · F7 models · F8 storage", MUTED),
                    styled("Esc  Cancel active work", MUTED),
                ])
                .collect::<Vec<_>>();
                let help = Paragraph::new(lines).wrap(Wrap { trim: false });
                let max = help
                    .line_count(body.width)
                    .saturating_sub(body.height as usize);
                *scroll = (*scroll).min(max as u16);
                *page = body.height.saturating_sub(1).max(1);
                frame.render_widget(help.scroll((*scroll, 0)), body);
            }
            Self::Excerpt {
                review,
                scroll,
                page,
                at_end,
            } => {
                let text = format!(
                    "{}\n{} of {} bytes · stored in chat when sent\n{}",
                    review.destination, review.bytes, review.limit, review.attachment
                );
                let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
                let max = paragraph
                    .line_count(body.width)
                    .saturating_sub(body.height as usize);
                *scroll = (*scroll).min(max as u16);
                *page = body.height.saturating_sub(1).max(1);
                *at_end = body.height > 0 && footer.height > 0 && usize::from(*scroll) == max;
                frame.render_widget(paragraph.scroll((*scroll, 0)), body);
                let hint = if *at_end {
                    "y to draft · Esc cancel"
                } else {
                    "PgDn to review · Esc"
                };
                frame.render_widget(Paragraph::new(styled(hint, TEAL)), footer);
            }
            Self::Find(finder) => finder.render(frame, body, turns),
        }
    }
}

pub(super) struct Finder {
    query: String,
    selected: usize,
    count: usize,
}

impl Finder {
    fn append(&mut self, text: &str) {
        let text = safe(text, MAX_QUERY, false);
        if self.query.len() + text.len() <= MAX_QUERY {
            self.query.push_str(&text);
            self.selected = 0;
        }
    }

    fn render<'a>(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        turns: impl Iterator<Item = &'a Turn>,
    ) {
        let query = self.query.trim();
        let results = find_matches(query, turns);
        self.count = results.len();
        self.selected = self.selected.min(self.count.saturating_sub(1));

        let query_chars = usize::from(area.width.saturating_sub(8)) / 2;
        let display_from = self
            .query
            .char_indices()
            .rev()
            .nth(query_chars.saturating_sub(1))
            .map_or(0, |(at, _)| at);
        let mut lines = vec![styled(
            format!(
                "Find: {}{}",
                if display_from > 0 { "…" } else { "" },
                &self.query[display_from..]
            ),
            TEAL,
        )];
        match results.iter().rev().nth(self.selected) {
            Some(hit) => {
                lines.push(styled(
                    format!(
                        "{}/{} · Turn {} · {}",
                        self.selected + 1,
                        self.count,
                        hit.turn,
                        hit.role
                    ),
                    AMBER,
                ));
                lines.push(hit.excerpt(usize::from(area.width) / 4));
            }
            None => lines.push(styled(
                if query.is_empty() {
                    "Type to search loaded chat."
                } else {
                    "No matching prompts or replies."
                },
                MUTED,
            )),
        }
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
    }
}

struct Match<'a> {
    turn: usize,
    role: &'static str,
    text: &'a str,
    range: std::ops::Range<usize>,
}

impl Match<'_> {
    fn excerpt(&self, prefix_chars: usize) -> Line<'static> {
        let before = self.text[..self.range.start]
            .rsplit('\n')
            .next()
            .unwrap_or_default();
        let after = self.text[self.range.end..]
            .split('\n')
            .next()
            .unwrap_or_default();
        let start = before
            .char_indices()
            .rev()
            .nth(prefix_chars.saturating_sub(1))
            .map_or(0, |(at, _)| at);
        let end = after
            .char_indices()
            .nth(96)
            .map_or(after.len(), |(at, _)| at);
        Line::from(vec![
            Span::raw(format!(
                "{}{}",
                if start > 0 { "…" } else { "" },
                &before[start..]
            )),
            Span::styled(
                self.text[self.range.clone()].to_owned(),
                Style::default()
                    .fg(TEAL)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            ),
            Span::raw(format!(
                "{}{}",
                &after[..end],
                if end < after.len() { "…" } else { "" }
            )),
        ])
        .style(Style::default().fg(INK))
    }
}

fn find_matches<'a>(query: &str, turns: impl Iterator<Item = &'a Turn>) -> Vec<Match<'a>> {
    if query.is_empty() {
        return Vec::new();
    }
    let Ok(pattern) = RegexBuilder::new(&regex::escape(query))
        .case_insensitive(true)
        .build()
    else {
        return Vec::new();
    };
    turns
        .enumerate()
        .flat_map(|(turn, entry)| {
            std::iter::once(("Prompt", entry.user.as_str()))
                .chain(entry.messages.iter().map(|text| ("Reply", text.as_str())))
                .filter_map({
                    let pattern = &pattern;
                    move |(role, text)| {
                        pattern.find(text).map(|found| Match {
                            turn: turn + 1,
                            role,
                            text,
                            range: found.range(),
                        })
                    }
                })
        })
        .collect()
}
