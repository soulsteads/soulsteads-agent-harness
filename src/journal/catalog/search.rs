//! Explicit local search. Consult one admitted snapshot at a time without
//! copying chat into a second index or projecting tool and checker records.
use super::*;
use regex::{Regex, RegexBuilder};
use serde::Serialize;

#[derive(Serialize)]
pub struct ConversationMatch {
    pub session_id: String,
    pub source: &'static str,
    /// One-based journal record number, absent for an explicit title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<usize>,
    /// Visible only on explicit snippet requests, including the local picker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

#[derive(Serialize)]
pub struct ConversationMatches {
    pub matches: Vec<ConversationMatch>,
    pub limited: bool,
    pub archived: bool,
    pub all_projects: bool,
}

impl SessionStore {
    /// Match the latest visible turn or operator title of each recent session.
    /// Unless explicitly widened, unbound sessions match only an unbound caller.
    pub fn search_conversations(
        &self,
        project: Option<&Path>,
        query: &str,
        all_projects: bool,
        archived: bool,
        limit: usize,
        snippets: bool,
    ) -> Result<ConversationMatches, HarnessError> {
        if query.is_empty()
            || query.len() > 256
            || query.trim().is_empty()
            || query
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
            || !(1..=64).contains(&limit)
        {
            return Err(HarnessError::Config(
                "session search needs one line of up to 256 UTF-8 bytes and a limit of 1 to 64"
                    .into(),
            ));
        }
        let pattern = RegexBuilder::new(&regex::escape(query))
            .case_insensitive(true)
            .build()
            .map_err(|_| HarnessError::Config("invalid session search text".into()))?;
        let (candidates, mut limited) = self.catalog_candidates()?;
        let mut bytes_left = MAX_CATALOG_BYTES;
        let mut matches = Vec::new();
        for (_, id, size) in candidates {
            if matches.len() == limit {
                limited = true;
                break;
            }
            match self.archived(&id) {
                Ok(value) if value != archived => continue,
                Ok(_) => {}
                Err(_) => {
                    limited = true;
                    continue;
                }
            }
            if size > bytes_left || size > DISPLAY_SNAPSHOT_MAX_BYTES {
                limited = true;
                continue;
            }
            let Ok(snapshot) = self.display_snapshot_with_budget(&id, &mut bytes_left) else {
                limited = true;
                continue;
            };
            let state = &snapshot.state;
            if !state.grants_recorded
                || state.torn_tail.is_some()
                || state.unterminated_tail
                || snapshot.writer_live
            {
                limited = true;
                continue;
            }
            if !all_projects && state.project() != project {
                continue;
            }
            let found = latest_turn(&snapshot.records, &pattern);
            let title = if found.is_none() {
                let Ok(title) = self.title(&id) else {
                    limited = true;
                    continue;
                };
                title
            } else {
                None
            };
            if let Some(hit) =
                found.or_else(|| Hit::find(&pattern, title.as_deref()?, "title", None))
            {
                matches.push(ConversationMatch {
                    session_id: id,
                    source: hit.source,
                    record: hit.record,
                    snippet: snippets.then(|| hit.excerpt()),
                });
            }
        }
        Ok(ConversationMatches {
            matches,
            limited,
            archived,
            all_projects,
        })
    }
}

struct Hit<'a> {
    source: &'static str,
    record: Option<usize>,
    text: &'a str,
    range: std::ops::Range<usize>,
}

impl<'a> Hit<'a> {
    fn find(
        pattern: &Regex,
        text: &'a str,
        source: &'static str,
        record: Option<usize>,
    ) -> Option<Self> {
        Some(Self {
            source,
            record,
            text,
            range: pattern.find(text)?.range(),
        })
    }

    fn excerpt(&self) -> String {
        let start = self
            .text
            .ceil_char_boundary(self.range.start.saturating_sub(16));
        let end = self
            .text
            .floor_char_boundary((self.range.end + 80).min(self.text.len()));
        let clean = crate::interactive::terminal_safe(&self.text[start..end], false)
            .replace(['\t', '\u{2028}', '\u{2029}'], " ");
        format!(
            "{}{}{}",
            if start == 0 { "" } else { "…" },
            clean,
            if end == self.text.len() { "" } else { "…" }
        )
    }
}

/// Walk back from each completed turn. Skip nonfinal assistant messages, calls,
/// checks and imported reference material. A peer task is never a user prompt.
fn latest_turn<'a>(records: &'a [(u128, Record)], pattern: &Regex) -> Option<Hit<'a>> {
    let mut completed = None;
    let mut answer = None;
    let mut seen_assistant = false;
    for (index, (_, record)) in records.iter().enumerate().rev() {
        match record {
            Record::RunFinished { run_id, status, .. } => {
                completed = (status == "completed").then_some(run_id);
                answer = None;
                seen_assistant = false;
            }
            Record::AssistantMessage {
                run_id,
                check_id: None,
                tool_calls,
                content,
                ..
            } if completed == Some(run_id) && !seen_assistant => {
                seen_assistant = true;
                if tool_calls.is_empty() {
                    answer = content
                        .as_deref()
                        .and_then(|s| Hit::find(pattern, s, "assistant", Some(index + 1)));
                }
            }
            Record::UserMessage {
                run_id,
                content,
                a2a,
                ..
            } if completed == Some(run_id) => {
                if a2a.is_none() {
                    if let Some(hit) = answer.take() {
                        return Some(hit);
                    }
                    if let Some(hit) = Hit::find(pattern, content, "user", Some(index + 1)) {
                        return Some(hit);
                    }
                }
                completed = None;
            }
            _ => {}
        }
    }
    None
}
