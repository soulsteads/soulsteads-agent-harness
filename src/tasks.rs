//! Persistent per-session task checklist: execution working state for the agent
//! and a progress view for the operator. It is NOT an issue tracker or a claim
//! database (Workboard owns those) and carries no authority: a status is only the
//! agent's recorded statement, except `done`, which the harness accepts only with
//! citations of this session's recorded, successful tool results.
//!
//! The journal is the only store (`task_event` records), so the list survives
//! restarts, continuations and semantic compaction and is never taken from
//! summary prose.

use crate::journal::Record;
use async_trait::async_trait;
use serde::Serialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::tools::{Effect, Tool, ToolError, ToolOutput};

pub const TOOL: &str = "task_list";

/// Characters refused in titles, notes, ids and evidence strings: control
/// characters plus invisible/bidirectional formatting that can disguise text.
fn unsafe_char(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}'
            | '\u{061C}' | '\u{00AD}' | '\u{2028}' | '\u{2029}' | '\u{FEFF}'
            | '\u{E0000}'..='\u{E007F}')
}

/// Model-facing rendering of the list: compact (no run ids, evidence as a
/// count, long notes shortened) and bounded below the tool output limit so it is
/// never cut into invalid JSON. `show` carries the full records.
pub fn render(list: &[Task], limit: usize) -> String {
    let any_note = list.iter().any(|t| t.note.is_some());
    // Tiers, richest first: notes + full titles, titles only, titles shortened.
    let build = |notes: bool, title_max: usize| {
        let tasks: Vec<Value> = list
            .iter()
            .map(|t| {
                let mut v = json!({"id": t.id, "title": short(&t.title, title_max), "status": t.status, "evidence_count": t.evidence.len()});
                if let (true, Some(n)) = (notes, &t.note) {
                    v["note"] = json!(short(n, 120));
                }
                v
            })
            .collect();
        json!({"tasks": tasks, "count": list.len(), "notes_omitted": any_note && !notes,
            "titles_shortened": list.iter().any(|t| t.title.len() > title_max),
            "note": "working state recorded by the harness; `done` carries cited evidence, `claimed_done` does not; notes and titles may be shortened to fit; the full records are in `show`"})
        .to_string()
    };
    let budget = limit.saturating_mul(3) / 4;
    for (notes, title_max) in [(true, MAX_TITLE), (false, MAX_TITLE)] {
        let s = build(notes, title_max);
        if s.len() <= budget {
            return s;
        }
    }
    build(false, 48)
}
pub const MAX_TASKS: usize = 64;
pub const MAX_TITLE: usize = 200;
pub const MAX_NOTE: usize = 500;
pub const MAX_EVIDENCE: usize = 8;
const MENU: usize = 20;
pub const STATUSES: [&str; 6] = [
    "pending",
    "in_progress",
    "done",
    "claimed_done",
    "blocked",
    "cancelled",
];

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Task {
    pub id: String,
    pub title: String,
    /// `done` = accepted with cited evidence; `claimed_done` = the agent says it
    /// is finished but cites no harness-verifiable evidence.
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Attempt ids of the successful tool results cited for `done`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<String>,
    pub added_in_run: String,
    pub updated_in_run: String,
}

/// The current checklist, replayed from the journal.
pub fn replay<'a>(records: impl IntoIterator<Item = &'a Record>) -> Vec<Task> {
    let mut tasks: Vec<Task> = vec![];
    for r in records {
        let Record::TaskEvent {
            run_id,
            op,
            task_id,
            title,
            status,
            note,
            evidence,
        } = r
        else {
            continue;
        };
        match op.as_str() {
            "add" => tasks.push(Task {
                id: task_id.clone(),
                title: title.clone().unwrap_or_default(),
                status: "pending".into(),
                note: None,
                evidence: vec![],
                added_in_run: run_id.clone(),
                updated_in_run: run_id.clone(),
            }),
            "update" => {
                if let Some(t) = tasks.iter_mut().find(|t| &t.id == task_id) {
                    if let Some(s) = status {
                        t.status = s.clone();
                        t.evidence = if s == "done" {
                            evidence.clone()
                        } else {
                            vec![]
                        };
                    }
                    if let Some(n) = note {
                        t.note = Some(n.clone());
                    }
                    t.updated_in_run = run_id.clone();
                }
            }
            _ => {}
        }
    }
    tasks
}

fn short(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    if end < s.len() {
        format!("{}…", &s[..end])
    } else {
        s.to_string()
    }
}

/// How the optional filter of the evidence menu applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuFilter {
    /// No filter was given.
    None,
    /// Entries matching at least one filter word, those matching more first.
    Matched,
    /// A filter was given but nothing matched: the newest results are shown.
    NoMatchShowingNewest,
}

impl MenuFilter {
    pub fn as_str(self) -> &'static str {
        match self {
            MenuFilter::None => "none",
            MenuFilter::Matched => "matched",
            MenuFilter::NoMatchShowingNewest => "no_match_showing_newest",
        }
    }
}

/// Recent successful working-agent tool results the agent may cite as evidence
/// (the agent never sees harness attempt ids otherwise). Newest first. The
/// optional `query` is free text (a model naturally passes a task title): each
/// whole word of at least three characters is looked for in the tool name and
/// arguments, entries matching more words come first (ties stay newest first),
/// and when nothing matches the newest results are returned and flagged rather
/// than an unexplained empty menu. This only helps DISCOVER ids: `done` is
/// still validated by [`validate_evidence`], which ignores the menu.
pub fn evidence_menu(records: &[Record], query: Option<&str>) -> (Vec<Value>, MenuFilter) {
    let ok: std::collections::BTreeSet<&str> = records
        .iter()
        .filter_map(|r| match r {
            Record::ToolResult {
                attempt_id,
                status,
                check_id: None,
                ..
            } if status == "ok" => Some(attempt_id.as_str()),
            _ => None,
        })
        .collect();
    let all: Vec<(String, Value)> = records
        .iter()
        .rev()
        .filter_map(|r| match r {
            Record::ToolAttempt {
                attempt_id,
                name,
                arguments,
                check_id: None,
                ..
            } if name != TOOL && ok.contains(attempt_id.as_str()) => Some((
                format!("{name} {arguments}").to_lowercase(),
                json!({"attempt_id": attempt_id, "tool": name, "arguments": short(arguments, 120)}),
            )),
            _ => None,
        })
        .collect();
    // Words are runs of letters, digits and `. / _ -` (so `notes/a.txt` stays one
    // word while quotes, backticks and punctuation separate), at least three
    // characters, each counted once.
    let mut words: Vec<String> = query
        .map(|q| {
            q.to_lowercase()
                .split(|c: char| !(c.is_alphanumeric() || matches!(c, '.' | '/' | '_' | '-')))
                .map(|w| w.trim_matches(|c| matches!(c, '.' | '-')).to_string())
                .filter(|w| w.chars().count() >= 3)
                .collect()
        })
        .unwrap_or_default();
    words.sort();
    words.dedup();
    if words.is_empty() || all.is_empty() {
        return (
            all.into_iter().map(|(_, v)| v).take(MENU).collect(),
            MenuFilter::None,
        );
    }
    let mut scored: Vec<(usize, &Value)> = all
        .iter()
        .map(|(hay, v)| (words.iter().filter(|w| hay.contains(w.as_str())).count(), v))
        .filter(|(n, _)| *n > 0)
        .collect();
    if scored.is_empty() {
        return (
            all.iter().map(|(_, v)| v.clone()).take(MENU).collect(),
            MenuFilter::NoMatchShowingNewest,
        );
    }
    // Stable: equal scores stay newest first.
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    (
        scored
            .into_iter()
            .map(|(_, v)| v.clone())
            .take(MENU)
            .collect(),
        MenuFilter::Matched,
    )
}

/// Every cited id must be a successful working-agent tool attempt of this
/// session (never a `task_list` call itself).
pub fn validate_evidence(records: &[Record], ids: &[String]) -> Result<(), String> {
    for id in ids {
        let attempt = records.iter().any(|r| {
            matches!(r, Record::ToolAttempt { attempt_id, name, check_id: None, .. }
                if attempt_id == id && name != TOOL)
        });
        let ok = records.iter().any(|r| {
            matches!(r, Record::ToolResult { attempt_id, status, check_id: None, .. }
                if attempt_id == id && status == "ok")
        });
        if !(attempt && ok) {
            return Err(format!(
                "evidence `{}` is not a successful tool result of this session; use op `evidence` to list citable attempt ids",
                short(id, 64)
            ));
        }
    }
    Ok(())
}

/// Shape validation shared by `precheck` and the engine (no journal access).
pub fn validate_args(args: &Value) -> Result<(), String> {
    let obj = args.as_object().ok_or("arguments must be an object")?;
    let text = |k: &str, max: usize| -> Result<Option<&str>, String> {
        match obj.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if s.len() <= max && !s.chars().any(unsafe_char) => Ok(Some(s)),
            _ => Err(format!(
                "`{k}` must be a string of at most {max} bytes without control, invisible or bidirectional formatting characters"
            )),
        }
    };
    let op = text("op", 16)?.ok_or("`op` is required: list, add, update or evidence")?;
    let used: &[&str] = match op {
        "list" => &["op"],
        "evidence" | "add" => &["op", "title"],
        "update" => &["op", "id", "status", "note", "evidence"],
        _ => return Err("`op` must be list, add, update or evidence".into()),
    };
    if let Some(k) = obj
        .iter()
        .find(|(k, v)| !used.contains(&k.as_str()) && !v.is_null())
        .map(|(k, _)| k)
    {
        return Err(format!("argument `{k}` is not used by op `{op}`"));
    }
    match op {
        "list" | "evidence" => {
            text("title", MAX_TITLE)?;
            Ok(())
        }
        "add" => {
            let t = text("title", MAX_TITLE)?.map(str::trim).unwrap_or("");
            if t.is_empty() {
                return Err("`add` needs a non-empty `title`".into());
            }
            Ok(())
        }
        "update" => {
            let id = text("id", 16)?.ok_or("`update` needs `id`")?;
            if id.is_empty() {
                return Err("`update` needs `id`".into());
            }
            let status = text("status", 16)?;
            if let Some(s) = status {
                if !STATUSES.contains(&s) {
                    return Err(format!("`status` must be one of {STATUSES:?}"));
                }
            }
            let note = text("note", MAX_NOTE)?;
            if status.is_none() && note.is_none() {
                return Err("`update` needs `status` and/or `note`".into());
            }
            if let Some(e) = obj.get("evidence").filter(|e| !e.is_null()) {
                let ok = e.as_array().is_some_and(|a| {
                    a.len() <= MAX_EVIDENCE
                        && a.iter().all(|x| {
                            x.as_str()
                                .is_some_and(|s| s.len() <= 64 && !s.chars().any(unsafe_char))
                        })
                });
                if !ok {
                    return Err(format!(
                        "`evidence` must be an array of at most {MAX_EVIDENCE} attempt id strings (64 bytes, no control characters)"
                    ));
                }
            }
            Ok(())
        }
        _ => Err("`op` must be list, add, update or evidence".into()),
    }
}

/// Registry entry (schema, approval and precheck). The engine executes it
/// because it appends to the session journal.
pub struct TaskListTool;

#[async_trait]
impl Tool for TaskListTool {
    fn name(&self) -> &str {
        TOOL
    }
    fn description(&self) -> &str {
        "Keep this session's persistent task checklist (survives restarts and context compaction). \
op=list shows it; op=add title=... adds a task; op=update id=... status=pending|in_progress|done|claimed_done|blocked|cancelled and/or note=... \
updates one. `done` is accepted ONLY with evidence=[attempt ids] of successful tool results from this session (op=evidence lists \
citable attempt ids; optional title= is free text, e.g. the task title: results matching more of its words are listed first, and if nothing matches the newest are shown); use claimed_done when you believe a task is finished but have no tool evidence. \
The checklist is working state, not authority or proof."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "op":{"type":"string","enum":["list","add","update","evidence"]},
            "title":{"type":"string","description":"add: the task; evidence: optional free-text hint (e.g. the task title)"},
            "id":{"type":"string","description":"update: the task id, e.g. t1"},
            "status":{"type":"string","enum":STATUSES},
            "note":{"type":"string"},
            "evidence":{"type":"array","items":{"type":"string"},"maxItems":MAX_EVIDENCE}},
            "required":["op"],"additionalProperties":false})
    }
    fn effect(&self) -> Effect {
        Effect::Mutating
    }
    fn precheck(&self, args: &Value) -> Result<(), ToolError> {
        validate_args(args).map_err(ToolError::Denied)
    }
    async fn call(
        &self,
        _args: &Value,
        _cancel: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        Err(ToolError::Failed(
            "task_list is executed by the engine".into(),
        ))
    }
}
