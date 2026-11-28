use super::*;
use crate::tasks;
use crate::tools::ToolOutput;
use serde_json::json;

impl Engine {
    /// `task_list`: the only writer of `task_event` records. Journal first, then
    /// the result, so the checklist is exactly what the journal says. The journal
    /// is read once per call and the new state is derived in memory (a failed
    /// re-read after the append must not turn a recorded change into an error).
    pub(super) fn execute_tasks(
        &self,
        ctx: &mut Ctx<'_>,
        run_id: &str,
        input: &Value,
    ) -> Result<ToolOutput, ToolError> {
        tasks::validate_args(input).map_err(ToolError::Denied)?;
        let fail = |m: String| ToolError::Failed(m);
        let records = self
            .store
            .records(&ctx.session_id)
            .map_err(|e| fail(format!("journal unavailable: {e}")))?;
        let current = tasks::replay(&records);
        let text = |k: &str| input.get(k).and_then(Value::as_str);
        let limit = self.policy.limits.tool_output_max_bytes;
        let out = |list: &[tasks::Task]| ToolOutput {
            text: tasks::render(list, limit),
        };
        let event = match text("op").unwrap_or_default() {
            "list" => return Ok(out(&current)),
            "evidence" => {
                let (menu, filter) = tasks::evidence_menu(&records, text("title"));
                let note = if menu.is_empty() {
                    "no successful tool result is recorded in this session yet: make the tool call first, then ask again"
                } else {
                    match filter {
                        tasks::MenuFilter::NoMatchShowingNewest => "nothing matched your hint; these are the newest successful tool results. Cite the attempt_id whose tool and arguments show the work in `update` status=done",
                        _ => "cite the attempt_id whose tool and arguments show the work in `update` status=done",
                    }
                };
                return Ok(ToolOutput {
                    text: json!({"citable_tool_results": menu, "filter": filter.as_str(), "note": note}).to_string(),
                });
            }
            "add" => {
                if current.len() >= tasks::MAX_TASKS {
                    return Err(fail(format!(
                        "the checklist is full ({} tasks)",
                        tasks::MAX_TASKS
                    )));
                }
                Record::TaskEvent {
                    run_id: run_id.into(),
                    op: "add".into(),
                    task_id: format!("t{}", current.len() + 1),
                    title: Some(text("title").unwrap_or_default().trim().to_string()),
                    status: None,
                    note: None,
                    evidence: vec![],
                }
            }
            _ => {
                let id = text("id").unwrap_or_default();
                if !current.iter().any(|t| t.id == id) {
                    return Err(fail(format!("no task `{id}`; use op `list`")));
                }
                let status = text("status");
                let evidence: Vec<String> = input
                    .get("evidence")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                match status {
                    Some("done") => {
                        if evidence.is_empty() {
                            return Err(fail("`done` needs evidence=[attempt ids] of successful tool results (op `evidence` lists them); use `claimed_done` without evidence".into()));
                        }
                        let mut distinct = evidence.clone();
                        distinct.sort();
                        distinct.dedup();
                        if distinct.len() != evidence.len() {
                            return Err(fail("evidence ids must be distinct".into()));
                        }
                        tasks::validate_evidence(&records, &evidence).map_err(fail)?;
                    }
                    _ if !evidence.is_empty() => {
                        return Err(fail("`evidence` is only accepted with status=done".into()));
                    }
                    _ => {}
                }
                Record::TaskEvent {
                    run_id: run_id.into(),
                    op: "update".into(),
                    task_id: id.to_string(),
                    title: None,
                    status: status.map(str::to_string),
                    note: text("note").map(str::to_string),
                    evidence,
                }
            }
        };
        ctx.journal
            .append(&event)
            .map_err(|e| fail(format!("journal write failed: {e}")))?;
        Ok(out(&tasks::replay(
            records.iter().chain(std::iter::once(&event)),
        )))
    }
}
