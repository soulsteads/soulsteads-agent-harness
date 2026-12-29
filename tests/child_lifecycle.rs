//! Supporting scripted-provider diagnostics; no real-model qualification.
mod common;
use async_trait::async_trait;
use common::*;
use serde_json::{json, Value};
use soulsteads_harness::{
    error::HarnessError,
    journal::{children, Record},
    provider::*,
    Engine, RunRequest, RunStatus,
};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio_util::sync::CancellationToken;

struct Script {
    mode: &'static str,
    parents: AtomicUsize,
    children: AtomicUsize,
    entered: tokio::sync::Notify,
}
fn reply(calls: Vec<(&str, Value)>) -> ModelResponse {
    ModelResponse {
        content: if calls.is_empty() {
            Some("actual terminal response".into())
        } else {
            None
        },
        tool_calls: calls
            .into_iter()
            .enumerate()
            .map(|(i, (name, args))| ToolCall {
                id: format!("c{i}"),
                name: name.into(),
                arguments: args.to_string(),
            })
            .collect(),
        finish_reason: None,
        usage: Usage::default(),
        served_model: Some("scripted".into()),
    }
}
#[async_trait]
impl Provider for Script {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            provider: "openai-compat",
            model: "fake-model".into(),
            tool_calls: true,
            parallel_tool_calls_executed: false,
            streaming: false,
            vision: false,
            source: "scripted diagnostic",
        }
    }
    fn model(&self) -> &str {
        "fake-model"
    }
    fn endpoint_id(&self) -> String {
        "scripted-diagnostic".into()
    }
    async fn complete(&self, req: &ModelRequest) -> Result<ModelResponse, HarnessError> {
        assert_eq!(req.max_output_tokens, Some(512));
        if req.tools.iter().any(|t| t.name == "child_start") {
            let n = self.parents.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let mut start = json!({"task":"derive child result from raw input"});
                if self.mode == "named" {
                    start["role"] = json!("artifact-writer");
                    let tool = req
                        .tools
                        .iter()
                        .find(|tool| tool.name == "child_start")
                        .unwrap();
                    assert_eq!(
                        tool.parameters["properties"]["role"]["enum"],
                        json!(["artifact-writer"])
                    );
                }
                return Ok(reply(vec![
                    ("child_start", start),
                    (
                        "write_file",
                        json!({"path":"independent.txt","content":"parent independent work"}),
                    ),
                ]));
            }
            let h = req
                .messages
                .iter()
                .find_map(|m| match m {
                    Message::Tool { content, .. } => serde_json::from_str::<Value>(content)
                        .ok()
                        .and_then(|v| v["handle"].as_str().map(str::to_owned)),
                    _ => None,
                })
                .unwrap();
            if n == 1 {
                if self.mode == "terminal" {
                    return Ok(reply(vec![]));
                }
                let mut calls = vec![("child_status", json!({"handle":h}))];
                if self.mode == "named" {
                    calls.push(("child_wait", json!({"handle":h,"wait_ms":1})));
                }
                if self.mode == "cancel" {
                    calls.push(("child_cancel", json!({"handle":h})));
                }
                if self.mode == "denial" {
                    calls.extend([
                        ("child_start", json!({"task":"second"})),
                        ("child_status", json!({"handle":"foreign-handle"})),
                        ("child_wait", json!({"handle":h,"wait_ms":30001})),
                        ("child_start", json!({"task":"x","route":"forbidden"})),
                    ]);
                }
                calls.push((
                    "child_wait",
                    json!({"handle":h,"wait_ms":if self.mode == "wait_bound" {1} else {30000}}),
                ));
                return Ok(reply(calls));
            }
            Ok(reply(vec![]))
        } else {
            let n = self.children.fetch_add(1, Ordering::SeqCst);
            if self.mode == "named" {
                assert_eq!(
                    req.tools
                        .iter()
                        .map(|t| t.name.as_str())
                        .collect::<Vec<_>>(),
                    ["write_file"]
                );
                assert!(req.messages.iter().any(|message| matches!(
                    message, Message::System { content } if content == "Named artifact writer"
                )));
            }
            self.entered.notify_one();
            tokio::time::sleep(std::time::Duration::from_millis(
                if self.mode == "drop" || (self.mode == "cancel" && n > 0) {
                    10000
                } else {
                    100
                },
            ))
            .await;
            if n == 0 {
                Ok(reply(vec![(
                    "write_file",
                    json!({"path":"result.txt","content":"child actual artifact"}),
                )]))
            } else {
                Ok(reply(vec![]))
            }
        }
    }
}
fn setup(d: &std::path::Path, mode: &'static str) -> (Engine, Arc<Script>) {
    std::fs::create_dir(d.join("children")).unwrap();
    let pol = format!(
        r#"
[delegation]
enabled=true
children_root="{}"
instructions="Independent child"
tools=["write_file"]
max_requests=8
max_tool_calls=12
deadline_secs=30
max_output_tokens=512
artifacts=["result.txt"]

[delegation.roles.artifact-writer]
instructions="Named artifact writer"
tools=["write_file"]
"#,
        d.join("children").display()
    );
    let mut s = Setup::new(d, "http://127.0.0.1:1/v1");
    s.tools = &[
        "child_start",
        "child_status",
        "child_wait",
        "child_cancel",
        "write_file",
    ];
    s.extra_toml = &pol;
    let (mut e, _) = s.engine();
    let script = Arc::new(Script {
        mode,
        parents: AtomicUsize::new(0),
        children: AtomicUsize::new(0),
        entered: tokio::sync::Notify::new(),
    });
    e.provider = script.clone();
    (e, script)
}
fn req() -> RunRequest {
    RunRequest {
        task: "Parent work".into(),
        session_id: None,
        ack_interrupted: vec![],
        allow_instruction_change: false,
        allow_grants_change: false,
    }
}
#[tokio::test]
async fn start_independent_work_status_actual_join_and_d03_readback() {
    let d = tempfile::tempdir().unwrap();
    let (e, p) = setup(d.path(), "join");
    let out = e.run(req(), CancellationToken::new()).await.unwrap();
    assert_eq!(out.status, RunStatus::Completed);
    let r = e.store.records(&out.session_id).unwrap();
    let records = &r;
    let start = r
        .iter()
        .position(|r| matches!(r, Record::ChildStarted { .. }))
        .unwrap();
    let work=r.iter().position(|r|matches!(r,Record::ToolResult{attempt_id,status,..} if r_is_tool(&records, attempt_id, "write_file") && status=="ok")).unwrap();
    let end = r
        .iter()
        .position(|r| matches!(r, Record::ChildFinished { .. }))
        .unwrap();
    assert!(start < work && work < end);
    assert!(r.iter().any(|r|matches!(r,Record::ToolResult{attempt_id,content,..} if r_is_tool(&records, attempt_id, "child_wait") && content.contains("child actual artifact") && content.contains("actual terminal response"))));
    assert!(r
        .iter()
        .any(|r| matches!(r,Record::ChildLifecycle{state,..} if state=="joined")));
    let before = p.parents.load(Ordering::SeqCst) + p.children.load(Ordering::SeqCst);
    let view = children::inspect(
        &e.store,
        &out.session_id,
        e.delegation.as_ref().unwrap(),
        None,
        None,
        true,
        8192,
        None,
    )
    .unwrap();
    assert_eq!(view["children"][0]["status"], "completed");
    assert_eq!(view["children"][0]["joined"], true);
    assert_eq!(
        before,
        p.parents.load(Ordering::SeqCst) + p.children.load(Ordering::SeqCst)
    );
    assert_eq!(
        r.iter()
            .filter(|r| matches!(r,Record::DelegationCharge{resource,..} if resource=="request"))
            .count(),
        before
    );
    let terminal = r
        .iter()
        .position(|r| matches!(r, Record::RunFinished { .. }))
        .unwrap();
    assert!(end < terminal);
}
#[tokio::test]
async fn cancellation_requests_join_and_parent_terminal_closes_child() {
    for mode in ["cancel", "terminal"] {
        let d = tempfile::tempdir().unwrap();
        let (e, _) = setup(d.path(), mode);
        let out = e.run(req(), CancellationToken::new()).await.unwrap();
        let r = e.store.records(&out.session_id).unwrap();
        assert!(r
            .iter()
            .any(|r| matches!(r,Record::ChildLifecycle{state,..} if state=="cancel_requested")));
        let child = r
            .iter()
            .position(|r| matches!(r, Record::ChildFinished { .. }))
            .unwrap();
        let parent = r
            .iter()
            .position(|r| matches!(r, Record::RunFinished { .. }))
            .unwrap();
        assert!(child < parent);
        let view = children::inspect(
            &e.store,
            &out.session_id,
            e.delegation.as_ref().unwrap(),
            None,
            None,
            false,
            8192,
            None,
        )
        .unwrap();
        assert_eq!(view["children"][0]["cancel_requested"], true);
        assert_eq!(view["children"][0]["remote_cancellation_confirmed"], false);
        assert_eq!(view["children"][0]["joined"], true);
    }
}
#[tokio::test]
async fn dropped_caller_keeps_owner_until_child_closed() {
    let d = tempfile::tempdir().unwrap();
    let (e, p) = setup(d.path(), "drop");
    let e = Arc::new(e);
    let cloned = e.clone();
    let task = tokio::spawn(async move {
        cloned
            .run_new_session("drop-session".into(), req(), CancellationToken::new())
            .await
    });
    p.entered.notified().await;
    task.abort();
    let _ = task.await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if e.store
                .records("drop-session")
                .unwrap()
                .iter()
                .any(|r| matches!(r,Record::ChildLifecycle{state,..} if state=="owner_closed"))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let r = e.store.records("drop-session").unwrap();
    assert!(r.iter().any(|r| matches!(r, Record::ChildFinished { .. })));
    assert_eq!(p.children.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn foreign_handles_expanded_authority_repeat_start_and_wait_bound_denied() {
    let d = tempfile::tempdir().unwrap();
    let (e, _) = setup(d.path(), "denial");
    let out = e.run(req(), CancellationToken::new()).await.unwrap();
    let r = e.store.records(&out.session_id).unwrap();
    assert_eq!(
        r.iter()
            .filter(|r| matches!(r,Record::ToolResult{status,..} if status=="denied"))
            .count(),
        4
    );
    assert_eq!(
        r.iter()
            .filter(|r| matches!(r, Record::ChildStarted { .. }))
            .count(),
        1
    );
}

fn r_is_tool(records: &[Record], attempt: &str, tool: &str) -> bool {
    records.iter().any(|r| matches!(r, Record::ToolAttempt { attempt_id, name, .. } if attempt_id == attempt && name == tool))
}

#[tokio::test]
async fn wait_timeout_is_pending_not_terminal_and_polling_uses_budget() {
    let d = tempfile::tempdir().unwrap();
    let (e, _) = setup(d.path(), "wait_bound");
    let out = e.run(req(), CancellationToken::new()).await.unwrap();
    let r = e.store.records(&out.session_id).unwrap();
    assert!(r.iter().any(|v|matches!(v,Record::ToolResult{attempt_id,content,..} if r_is_tool(&r,attempt_id,"child_wait") && serde_json::from_str::<Value>(content).unwrap()["terminal"] == false)));
    assert!(r
        .iter()
        .any(|v| matches!(v,Record::DelegationCharge{resource,..} if resource=="tool")));
}
#[tokio::test]
async fn restart_before_lifecycle_marker_refuses_dispatch_and_preserves_charges() {
    let d = tempfile::tempdir().unwrap();
    let (e, p) = setup(d.path(), "join");
    let out = e.run(req(), CancellationToken::new()).await.unwrap();
    let path = e.store.path(&out.session_id).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    // Simulate loss immediately after durable reservation, before start handshake.
    let mut prefix = String::new();
    for line in text.lines() {
        prefix.push_str(line);
        prefix.push('\n');
        if serde_json::from_str::<Value>(line).unwrap()["kind"] == "child_started" {
            break;
        }
    }
    std::fs::write(&path, &prefix).unwrap();
    let before = p.parents.load(Ordering::SeqCst) + p.children.load(Ordering::SeqCst);
    let mut request = req();
    request.session_id = Some(out.session_id.clone());
    let error = e.run(request, CancellationToken::new()).await.unwrap_err();
    assert!(error.to_string().contains("interrupted owned child"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), prefix);
    assert_eq!(
        before,
        p.parents.load(Ordering::SeqCst) + p.children.load(Ordering::SeqCst)
    );
}

#[tokio::test]
async fn named_handle_counts_live_child_activity_and_keeps_its_terminal_result() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _) = setup(dir.path(), "named");
    let run = engine.run(req(), CancellationToken::new()).await.unwrap();
    assert_eq!(run.status, RunStatus::Completed);
    let records = engine.store.records(&run.session_id).unwrap();
    let records = &records;
    let tool = |name: &'static str| {
        records.iter().filter_map(move |record| match record {
            Record::ToolResult {
                attempt_id,
                content,
                status,
                ..
            } if status == "ok" && r_is_tool(records, attempt_id, name) => {
                Some(serde_json::from_str::<Value>(content).unwrap())
            }
            _ => None,
        })
    };
    let start = tool("child_start").next().unwrap();
    let status = tool("child_status").next().unwrap();
    let waits: Vec<_> = tool("child_wait").collect();
    assert_eq!(waits.len(), 2);
    assert_eq!(start["role"], "artifact-writer");
    assert_eq!(status["terminal"], false);
    assert_eq!(waits[0]["terminal"], false);
    for key in ["model_replies", "tool_attempts", "tool_results"] {
        let counts: Vec<_> = [&start, &status, &waits[0], &waits[1]]
            .iter()
            .map(|value| value["activity"][key].as_u64().unwrap())
            .collect();
        assert!(counts.is_sorted());
    }
    assert_eq!(waits[1]["terminal"], true);
    assert_eq!(waits[1]["result"]["role"], "artifact-writer");
    assert_eq!(
        waits[1]["activity"],
        json!({"model_replies":2,"tool_attempts":1,"tool_results":1})
    );
    let evidence = children::inspect(
        &engine.store,
        &run.session_id,
        engine.delegation.as_ref().unwrap(),
        None,
        None,
        false,
        8192,
        None,
    )
    .unwrap();
    assert_eq!(evidence["children"][0]["role"], "artifact-writer");
    assert_eq!(evidence["children"][0]["joined"], true);
}
