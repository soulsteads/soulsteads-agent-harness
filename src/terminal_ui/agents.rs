//! Inspect delegation without starting a turn or feeding peer text to the model.
use super::*;
use crate::agent_report::{self, Entry, Report};
use ratatui::widgets::{List, ListState};
use soulsteads_harness::config::Loaded;
use std::path::Path;

impl View {
    pub(crate) async fn agents(
        &self,
        loaded: &Loaded,
        home: &Path,
        workspace: Option<&Path>,
        session: Option<&str>,
        arguments: &str,
        wake: &CancellationToken,
    ) {
        if !arguments.is_empty() {
            self.notice("Open /agents without arguments. Select a handoff to check it.".into());
            return;
        }
        let mut report = match agent_report::inspect(loaded, home, workspace, session) {
            Ok(report) => report,
            Err(e) => return self.notice(safe(&e.to_string(), 256, false)),
        };
        self.0.lock().unwrap().dirty = true;
        tokio::select! {
            _ = wake.cancelled() => (),
            result = self.browse_agents(loaded, home, &mut report) => {
                if let Err(e) = result {
                    self.notice(safe(&e.to_string(), 256, false));
                }
            }
        }
    }

    async fn browse_agents(
        &self,
        loaded: &Loaded,
        home: &Path,
        report: &mut Report,
    ) -> io::Result<()> {
        let mut panel = Panel::default();
        discard_review_typeahead()?;
        loop {
            let visible = self.draw_agents(report, &mut panel)?;
            match next_input().await? {
                KeyEvent::Key(k) if interrupt(k) => {
                    interrupt_process();
                    return Ok(());
                }
                KeyEvent::Key(k) if k.kind == KeyEventKind::Press => match k.code {
                    KeyCode::Esc | KeyCode::Char('q') => return Ok(()),
                    _ if !visible => (),
                    KeyCode::Down => {
                        panel.select((panel.index + 1).min(report.entries.len().saturating_sub(1)))
                    }
                    KeyCode::Up => panel.select(panel.index.saturating_sub(1)),
                    KeyCode::Home => panel.select(0),
                    KeyCode::End => panel.select(report.entries.len().saturating_sub(1)),
                    KeyCode::PageUp => panel.scroll = panel.scroll.saturating_sub(2),
                    KeyCode::PageDown => panel.scroll = (panel.scroll + 2).min(panel.max_scroll),
                    KeyCode::Enter => {
                        if let Some(next) = report.related(panel.index) {
                            panel.select(next);
                        }
                    }
                    KeyCode::Char('d') if k.modifiers.is_empty() => {
                        if let Some(Entry::Peer {
                            alias,
                            can_send: true,
                            ..
                        }) = report.entries.get(panel.index)
                        {
                            let mut state = self.0.lock().unwrap();
                            if state.editor.lines().len() != 1
                                || !state.editor.lines()[0].is_empty()
                            {
                                panel.message = "Save or clear your draft first.".into();
                                continue;
                            }
                            discard_review_typeahead()?;
                            state.replace_composer(
                                &format!("Use a2a_send with peer {alias} for this task: "),
                                false,
                            );
                            return Ok(());
                        }
                    }
                    KeyCode::Char('r') if k.modifiers.is_empty() => {
                        if let Some(attempt) = report
                            .entries
                            .get(panel.index)
                            .and_then(Entry::attempt)
                            .map(str::to_owned)
                        {
                            panel.message = "Checking peer…  Esc cancel".into();
                            self.draw_agents(report, &mut panel)?;
                            let cancel = CancellationToken::new();
                            let result = report.refresh(loaded, home, &attempt, &cancel);
                            tokio::pin!(result);
                            panel.message = loop {
                                tokio::select! {
                                    outcome = &mut result => break match outcome {
                                        Ok(()) => "Updated peer report only".into(),
                                        Err(error) => safe(&error.to_string(), 256, false),
                                    },
                                    input = next_input() => if let KeyEvent::Key(k) = input? {
                                        if k.code == KeyCode::Esc || interrupt(k) {
                                            cancel.cancel();
                                        }
                                    }
                                }
                            };
                            panel.scroll = 0;
                            discard_review_typeahead()?;
                        }
                    }
                    _ => (),
                },
                _ => (),
            }
        }
    }

    fn draw_agents(&self, report: &Report, panel: &mut Panel) -> io::Result<bool> {
        let mut state = self.0.lock().unwrap();
        let screen = state
            .screen
            .as_mut()
            .ok_or_else(|| io::Error::other("terminal closed"))?;
        let mut visible = false;
        screen.draw(|frame| {
            let area = frame.area();
            if area.width < MIN_COLUMNS || area.height < MIN_ROWS {
                frame.render_widget(Paragraph::new("Enlarge terminal · Esc back"), area);
                return;
            }
            visible = true;
            let [title, notes, body, keys] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(6),
                Constraint::Length(1),
            ])
            .areas(area);
            frame.render_widget(
                styled(
                    format!(
                        "Agent network · {} · {}",
                        safe(&report.agent, 128, false),
                        safe(
                            report.session.as_deref().unwrap_or("no session"),
                            128,
                            false
                        )
                    ),
                    TEAL,
                ),
                title,
            );
            let warnings = report.notes().join(" · ");
            frame.render_widget(
                styled(
                    if warnings.is_empty() {
                        "Local snapshot · Peer claims unverified".into()
                    } else {
                        warnings
                    },
                    AMBER,
                ),
                notes,
            );
            let [menu, detail] = if body.width >= 84 {
                Layout::horizontal([Constraint::Percentage(42), Constraint::Percentage(58)])
                    .areas(body)
            } else {
                Layout::vertical([Constraint::Percentage(40), Constraint::Percentage(60)])
                    .areas(body)
            };
            let mut rows = Vec::new();
            for entry in &report.entries {
                let (kind, name, status) = entry.summary();
                let color = match entry {
                    Entry::Handoff { .. } => AMBER,
                    Entry::File(file) if file.current != "matches_edit" => AMBER,
                    Entry::Peer { .. } => MUTED,
                    _ => INK,
                };
                rows.push(styled(
                    format!(
                        "{kind}  {}  {}",
                        safe(status, 64, false),
                        safe(name, 128, false)
                    ),
                    color,
                ));
            }
            if rows.is_empty() {
                rows.push(styled("No recorded work", MUTED));
            }
            panel.list.select(Some(panel.index));
            let list = List::new(rows)
                .highlight_symbol("› ")
                .highlight_style(
                    Style::default()
                        .bg(Color::Rgb(33, 53, 72))
                        .add_modifier(Modifier::BOLD),
                )
                .block(block(" Agents & work ", EDGE));
            frame.render_stateful_widget(list, menu, &mut panel.list);
            let mut action = "";
            let text = if let Some(entry) = report.entries.get(panel.index) {
                if entry.attempt().is_some() {
                    action = "r check peer · ";
                } else if matches!(entry, Entry::Peer { can_send: true, .. }) {
                    action = "d draft task · ";
                }
                let (kind, name, status) = entry.summary();
                format!(
                    "{kind} {} · {}\n{}",
                    safe(name, 512, false),
                    safe(status, 128, false),
                    safe(&entry.detail(), 4096, true)
                )
            } else {
                "Configure an A2A peer or open a session with /sessions to review its work.".into()
            };
            let mut lines = Vec::new();
            if !panel.message.is_empty() {
                lines.push(styled(panel.message.clone(), AMBER));
            }
            lines.extend(text.lines().map(|l| styled(l, INK)));
            let paragraph = Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(block(" Evidence ", TEAL));
            panel.max_scroll = paragraph
                .line_count(detail.width)
                .saturating_sub(detail.height as usize - 2) as u16;
            panel.scroll = panel.scroll.min(panel.max_scroll);
            frame.render_widget(paragraph.scroll((panel.scroll, 0)), detail);
            let related = if report.related(panel.index).is_some() {
                "Enter related · "
            } else {
                ""
            };
            frame.render_widget(
                styled(
                    format!("Esc back · {action}{related}↑↓ select · PgUp/PgDn details"),
                    TEAL,
                ),
                keys,
            );
        })?;
        Ok(visible)
    }
}

#[derive(Default)]
struct Panel {
    index: usize,
    list: ListState,
    scroll: u16,
    max_scroll: u16,
    message: String,
}

impl Panel {
    fn select(&mut self, index: usize) {
        self.index = index;
        self.scroll = 0;
        self.message.clear();
    }
}

async fn next_input() -> io::Result<KeyEvent> {
    while !input_ready()? {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    event::read()
}
