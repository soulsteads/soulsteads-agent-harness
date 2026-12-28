use super::{recall_text, safe, ModelIdentity, Tool, Turn, MAX_TOOLS, MAX_TURNS};
use soulsteads_harness::{
    error::HarnessError,
    journal::{derive_runs, Record, SessionDisplaySnapshot, SessionStore},
};
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

pub(super) struct History {
    pub turns: VecDeque<Turn>,
    pub summary: String,
    pub model: ModelIdentity,
}

impl History {
    pub fn load(store: &SessionStore, session: &str) -> Result<Self, HarnessError> {
        let SessionDisplaySnapshot {
            state,
            records,
            writer_live,
        } = store.display_snapshot(session)?;
        let runs = derive_runs(&records, &state.dangling, writer_live);
        let mut summary = match runs.last() {
            Some(run) => format!(
                "Saved session · last recorded: {}",
                status(run.status, &run.engine_status)
            ),
            None => match &state.forked_from {
                Some(source) => format!(
                    "Fork · {} inherited messages through record {}",
                    source.context_messages, source.parent_record
                ),
                None => "Saved session · no recorded turns".into(),
            },
        };
        if writer_live {
            summary.push_str(" · another writer observed at reopen");
        } else if !state.dangling.is_empty() {
            summary.push_str(" · tool effect unknown; inspect before continuing");
        } else if state.torn_tail.is_some() || state.unterminated_tail {
            summary.push_str(" · incomplete journal tail");
        }
        let selected = runs.len().saturating_sub(MAX_TURNS - 1);
        let mut turns: VecDeque<_> = runs[selected..]
            .iter()
            .map(|r| {
                let mut t = Turn {
                    status: status(r.status, &r.engine_status),
                    tool_total: r.tool_outcomes.len() + r.unknown_effect_attempts.len(),
                    ..Turn::default()
                };
                for d in state
                    .dangling
                    .iter()
                    .filter(|d| d.run_id == r.run_id)
                    .take(MAX_TOOLS)
                {
                    let status =
                        if writer_live && runs.last().is_some_and(|last| last.run_id == r.run_id) {
                            "in flight at reopen"
                        } else {
                            "effect unknown"
                        };
                    t.tools.push(Tool::recorded(&d.attempt_id, &d.name, status));
                }
                t.tools.extend(
                    r.tool_outcomes
                        .iter()
                        .take(MAX_TOOLS.saturating_sub(t.tools.len()))
                        .map(|o| {
                            let label = if o.tool.is_empty() { "tool" } else { &o.tool };
                            Tool::recorded(&o.attempt_id, label, &o.status)
                        }),
                );
                t
            })
            .collect();
        let index: HashMap<_, _> = runs[selected..]
            .iter()
            .enumerate()
            .map(|(i, r)| (r.run_id.as_str(), i))
            .collect();
        let mut run_start = HashMap::new();
        let mut tool_start = HashMap::new();
        for (ms, rec) in &records {
            let run = match rec {
                Record::UserMessage { run_id, .. }
                | Record::AssistantMessage { run_id, .. }
                | Record::RunStarted { run_id, .. }
                | Record::RunFinished { run_id, .. }
                | Record::ToolAttempt { run_id, .. }
                | Record::ToolResult { run_id, .. } => run_id,
                _ => continue,
            };
            let Some(t) = index.get(run.as_str()).and_then(|i| turns.get_mut(*i)) else {
                continue;
            };
            match rec {
                Record::UserMessage { content, .. } => {
                    if !t.user.is_empty() {
                        t.recall_user = None;
                        t.user.push('\n');
                    } else {
                        t.recall_user = recall_text(content);
                    }
                    let available = 4096usize.saturating_sub(t.user.len());
                    if available > 0 {
                        t.user.push_str(&safe(content, available, true));
                    }
                }
                Record::AssistantMessage {
                    content: Some(text),
                    check_id: None,
                    ..
                } if !text.trim().is_empty() => {
                    t.record_answer(text, false);
                }
                Record::RunStarted { .. } => {
                    run_start.insert(run.as_str(), *ms);
                }
                Record::RunFinished { .. } => {
                    t.elapsed = run_start
                        .get(run.as_str())
                        .and_then(|start| elapsed(*start, *ms));
                }
                Record::ToolAttempt { attempt_id, .. }
                    if t.tools.iter().any(|x| x.id == *attempt_id) =>
                {
                    tool_start.insert(attempt_id.as_str(), *ms);
                }
                Record::ToolResult { attempt_id, .. } => {
                    if let Some(tool) = t.tools.iter_mut().find(|x| x.id == *attempt_id) {
                        tool.elapsed = tool_start
                            .get(attempt_id.as_str())
                            .and_then(|start| elapsed(*start, *ms));
                    }
                }
                _ => {}
            }
        }
        Ok(Self {
            turns,
            summary,
            model: ModelIdentity {
                model: state.model,
                provider: state.provider,
                endpoint: state.endpoint_sha256,
            },
        })
    }
}

fn status(value: &str, engine: &str) -> String {
    match value {
        "admitted" => "admitted at reopen".into(),
        "running" => "running at reopen".into(),
        "failed" if engine == "timed_out" => "timed out".into(),
        "failed" if engine == "limit_exceeded" => "limit exceeded".into(),
        "uncertain" => "interrupted or uncertain".into(),
        s => safe(s, 80, false),
    }
}

fn elapsed(start: u128, end: u128) -> Option<Duration> {
    if start == 0 || end < start {
        return None;
    }
    u64::try_from(end - start).ok().map(Duration::from_millis)
}
