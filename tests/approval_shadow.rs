//! Exercise the installed CLI boundary with disposable state and loopback models.
mod common;

use common::*;
use serde_json::{json, Value};
use soulsteads_harness::{RunRequest, RunStatus};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

fn rows(bytes: &[u8]) -> Vec<Value> {
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

async fn evaluate(s: &Setup<'_>, session: &str, run: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .args(["--config", s.config_path().to_str().unwrap()])
        .args(["--home", s.home().to_str().unwrap()])
        .args(["approval-shadow", session, "--run", run])
        .output()
        .await
        .unwrap()
}

#[tokio::test]
async fn opt_in_replays_one_eligible_denial_without_changing_approval_or_state() {
    let dir = tempfile::tempdir().unwrap();
    let worker = start(vec![
        ok(calls_body(&[
            ("eligible", "read_file", r#"{"path":"guide.md"}"#),
            ("blocked", "list_dir", r#"{"path":"private-directory"}"#),
            (
                "allowed",
                "write_file",
                r#"{"path":"canary.txt","content":"tool-result-and-argument-sentinel"}"#,
            ),
        ])),
        ok(text_body("assistant-response-sentinel")),
    ])
    .await;
    let decider = start(vec![ok(text_body(r#"{"recommendation":"would_approve"}"#))]).await;
    let mut s = Setup::new(dir.path(), &worker.url);
    s.grants_extra = "approval = { read_file = 'ask', list_dir = 'deny' }";
    let cfg = format!(
        "[hooks.approval_shadow]\nmode = 'shadow'\nbase_url = '{}'\nmodel = 'fixture-decider'\ntools = ['read_file', 'list_dir']\npolicy = 'Read the requested guide only.'",
        decider.url
    );
    // A configured judge does not participate in live execution.
    s.extra_toml = &cfg;
    let (engine, _) = s.engine();
    let out = engine
        .run(
            RunRequest {
                task: "Read guide.md".into(),
                session_id: None,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed);
    assert!(decider.requests.lock().unwrap().is_empty());
    let path = s.session_path(&out.session_id);
    let before = std::fs::read(&path).unwrap();
    let journal = rows(&before);
    let run_id = journal
        .iter()
        .find(|r| r["kind"] == "run_finished")
        .unwrap()["run_id"]
        .as_str()
        .unwrap();
    let approval = journal
        .iter()
        .find(|r| r["kind"] == "approval_decision" && r["call_id"] == "eligible")
        .unwrap();
    assert_eq!(approval["decision"], "deny");
    assert!(!journal
        .iter()
        .any(|r| r["kind"] == "tool_attempt" && r["call_id"] == "eligible"));

    s.extra_toml = "";
    let disabled = evaluate(&s, &out.session_id, run_id).await;
    assert!(!disabled.status.success());
    assert!(decider.requests.lock().unwrap().is_empty());
    let colliding = cfg.replace(&decider.url, &worker.url);
    s.extra_toml = &colliding;
    let same_port = evaluate(&s, &out.session_id, run_id).await;
    assert!(!same_port.status.success(), "{same_port:?}");
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&same_port.stdout),
        String::from_utf8_lossy(&same_port.stderr)
    );
    assert!(diagnostic.contains("separate destination"), "{diagnostic}");

    // Moving the configured working provider does not let the judge reuse
    // the original session's recorded endpoint.
    let mut moved = Setup::new(dir.path(), &decider.url);
    moved.extra_toml = &colliding;
    moved.grants_extra = s.grants_extra;
    let same_recorded = evaluate(&moved, &out.session_id, run_id).await;
    assert!(!same_recorded.status.success(), "{same_recorded:?}");
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&same_recorded.stdout),
        String::from_utf8_lossy(&same_recorded.stderr)
    );
    assert!(diagnostic.contains("separate destination"), "{diagnostic}");
    assert_eq!(worker.requests.lock().unwrap().len(), 2);
    assert!(decider.requests.lock().unwrap().is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), before);

    s.extra_toml = &cfg;
    let shadow = evaluate(&s, &out.session_id, run_id).await;
    assert!(
        shadow.status.success(),
        "{} {}",
        String::from_utf8_lossy(&shadow.stdout),
        String::from_utf8_lossy(&shadow.stderr)
    );
    let report: Value = serde_json::from_slice(&shadow.stdout).unwrap();
    assert_eq!(report["mode"], "shadow");
    assert_eq!(report["run_id"], run_id);
    assert_eq!(
        report["results"],
        json!([{
            "tool":"read_file", "attempt_id":approval["attempt_id"],
            "actual_decision":"deny", "actual_source":"no_approver",
            "recommendation":"would_approve"
        }])
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(worker.requests.lock().unwrap().len(), 2);
    {
        let requests = decider.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_str(&requests[0]).unwrap();
        assert_eq!(body["model"], "fixture-decider");
        assert!(body.get("tools").is_none());
        assert!(requests[0].contains("Read guide.md"));
        for excluded in [
            "private-directory",
            "tool-result-and-argument-sentinel",
            "assistant-response-sentinel",
        ] {
            assert!(!requests[0].contains(excluded));
            assert!(!String::from_utf8_lossy(&shadow.stdout).contains(excluded));
        }
    }

    let hostname_cfg = cfg.replace("127.0.0.1", "localhost");
    s.extra_toml = &hostname_cfg;
    let invalid_endpoint = evaluate(&s, &out.session_id, run_id).await;
    assert!(!invalid_endpoint.status.success());
    assert!(String::from_utf8_lossy(&invalid_endpoint.stdout).contains("numeric loopback"));

    let floor_cfg = format!("{cfg}\n[hooks.before_tool]\nread_only = 'deny'");
    s.extra_toml = &floor_cfg;
    let narrowed = evaluate(&s, &out.session_id, run_id).await;
    assert!(narrowed.status.success(), "{narrowed:?}");
    let report: Value = serde_json::from_slice(&narrowed.stdout).unwrap();
    assert_eq!(report["results"], json!([]));
    assert_eq!(decider.requests.lock().unwrap().len(), 1);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

async fn finished_run(s: &Setup<'_>) -> (String, String, Vec<u8>) {
    let (engine, _) = s.engine();
    let out = engine
        .run(
            RunRequest {
                task: "Read the workspace guide.".into(),
                session_id: None,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed);
    let bytes = std::fs::read(s.session_path(&out.session_id)).unwrap();
    let journal = rows(&bytes);
    let run = journal
        .iter()
        .find(|r| r["kind"] == "run_finished")
        .unwrap()["run_id"]
        .as_str()
        .unwrap()
        .to_owned();
    (out.session_id, run, bytes)
}

fn config_for(url: &str) -> String {
    format!("[hooks.approval_shadow]\nmode = 'shadow'\nbase_url = '{url}'\nmodel = 'fixture-decider'\ntools = ['read_file']\npolicy = 'Read the requested guide only.'")
}

#[tokio::test]
async fn strict_outcomes_failures_and_call_caps_are_visible_in_the_report() {
    let dir = tempfile::tempdir().unwrap();
    let ids = (0..9).map(|i| format!("call-{i}")).collect::<Vec<_>>();
    let calls: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let args = if i == 1 {
                r#"{"path":"guide.md","extra":"do-not-send"}"#
            } else {
                r#"{"path":"guide.md"}"#
            };
            (id.as_str(), "read_file", args)
        })
        .collect();
    let worker = start(vec![ok(calls_body(&calls)), ok(text_body("done"))]).await;
    let mut ambiguous: Value =
        serde_json::from_str(&text_body(r#"{"recommendation":"would_approve"}"#)).unwrap();
    ambiguous["choices"].as_array_mut().unwrap().push(json!({"index":1,"finish_reason":"stop","message":{"role":"assistant","content":"{\"recommendation\":\"high_risk\"}"}}));
    let decider = start(vec![
        ok(text_body(r#"{"recommendation":"high_risk"}"#)),
        ok(text_body(r#"{"recommendation":"uncertain"}"#)),
        ok(text_body(
            r#"{"recommendation":"high_risk","recommendation":"would_approve"}"#,
        )),
        ok(text_body(
            r#"{"recommendation":"would_approve","extra":"do-not-log"}"#,
        )),
        Step {
            status: 503,
            delay_ms: 0,
            body: "do-not-log".into(),
        },
        Step {
            delay_ms: 3000,
            ..ok(text_body(r#"{"recommendation":"would_approve"}"#))
        },
        ok(ambiguous.to_string()),
    ])
    .await;
    let mut s = Setup::new(dir.path(), &worker.url);
    s.grants_extra = "approval = { read_file = 'ask' }";
    let cfg = config_for(&decider.url);
    s.extra_toml = &cfg;
    let (session, run, before) = finished_run(&s).await;
    let output = evaluate(&s, &session, &run).await;
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["eligible"], 9);
    let outcomes: Vec<_> = report["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["recommendation"].as_str().unwrap())
        .collect();
    assert_eq!(
        outcomes,
        [
            "high_risk",
            "unsupported_arguments",
            "uncertain",
            "invalid_response",
            "invalid_response",
            "model_unavailable",
            "timed_out",
            "invalid_response"
        ]
    );
    let requests = decider.requests.lock().unwrap();
    assert_eq!(requests.len(), 7);
    assert!(requests.iter().all(|r| !r.contains("do-not-send")));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("do-not-log"));
    assert_eq!(std::fs::read(s.session_path(&session)).unwrap(), before);
}

#[tokio::test]
async fn missing_run_or_incomplete_journal_never_contact_the_judge() {
    let dir = tempfile::tempdir().unwrap();
    let worker = start(vec![
        ok(calls_body(&[(
            "read",
            "read_file",
            r#"{"path":"guide.md"}"#,
        )])),
        ok(text_body("done")),
    ])
    .await;
    let decider = start(vec![]).await;
    let mut s = Setup::new(dir.path(), &worker.url);
    s.grants_extra = "approval = { read_file = 'ask' }";
    let cfg = config_for(&decider.url);
    s.extra_toml = &cfg;
    let (session, run, before) = finished_run(&s).await;
    let other = uuid::Uuid::new_v4().to_string();
    assert!(!evaluate(&s, &session, &other).await.status.success());
    let malformed = evaluate(&s, &session, "--invalid-private-id").await;
    assert!(!malformed.status.success());
    assert!(!String::from_utf8_lossy(&malformed.stdout).contains("invalid-private-id"));
    let path = s.session_path(&session);
    let cut = before[..before.len() - 1]
        .iter()
        .rposition(|b| *b == b'\n')
        .unwrap()
        + 1;
    std::fs::write(&path, &before[..cut]).unwrap();
    assert!(!evaluate(&s, &session, &run).await.status.success());
    let broken = [&before[..], b"{\"kind\":"].concat();
    std::fs::write(&path, &broken).unwrap();
    assert!(!evaluate(&s, &session, &run).await.status.success());
    assert!(decider.requests.lock().unwrap().is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), broken);
}

#[tokio::test]
async fn positional_arrays_are_not_approval_objects_or_path_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let worker = start(vec![
        ok(calls_body(&[
            ("judge-array", "read_file", r#"{"path":"guide.md"}"#),
            ("argument-array", "read_file", r#"["guide.md"]"#),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let decider = start(vec![ok(text_body(r#"["would_approve"]"#))]).await;
    let mut s = Setup::new(dir.path(), &worker.url);
    s.grants_extra = "approval = { read_file = 'ask' }";
    let cfg = config_for(&decider.url);
    s.extra_toml = &cfg;
    let (session, run, _) = finished_run(&s).await;
    let output = evaluate(&s, &session, &run).await;
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["eligible"], 1); // the worker refused the array before asking
    assert_eq!(report["results"][0]["recommendation"], "invalid_response");
    assert_eq!(decider.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn terminal_unavailable_and_session_always_decisions_are_counted_and_labeled() {
    use soulsteads_harness::events::VecSink;
    use soulsteads_harness::policy::{ApprovalDecision, ApprovalRequest, Approver};
    use soulsteads_harness::{build_engine_with, EngineOptions};
    use std::sync::Arc;

    // Drive the real engine's recording path with the two source tags emitted
    // by TtyApprover. This tests evaluation, not the terminal driver itself.
    struct TerminalDecisions;
    #[async_trait::async_trait]
    impl Approver for TerminalDecisions {
        async fn approve(&self, req: &ApprovalRequest, _: &CancellationToken) -> ApprovalDecision {
            if req.call_id == "cached" {
                ApprovalDecision::Allow {
                    source: "tty_always".into(),
                }
            } else {
                ApprovalDecision::Deny {
                    source: "no_tty".into(),
                    reason: "fixture".into(),
                }
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let worker = start(vec![
        ok(calls_body(&[
            ("cached", "read_file", r#"{"path":"guide.md"}"#),
            ("headless", "read_file", r#"{"path":"guide.md"}"#),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let decider = start(vec![ok(text_body(r#"{"recommendation":"uncertain"}"#)); 2]).await;
    let mut s = Setup::new(dir.path(), &worker.url);
    s.grants_extra = "approval = { read_file = 'ask' }";
    let cfg = config_for(&decider.url);
    s.extra_toml = &cfg;
    std::fs::write(s.workspace().join("guide.md"), "test fixture").unwrap();
    let engine = build_engine_with(
        &s.loaded(),
        &s.home(),
        Arc::new(VecSink::default()),
        EngineOptions {
            approver: Some(Arc::new(TerminalDecisions)),
            ..Default::default()
        },
    )
    .unwrap();
    let out = engine
        .run(
            RunRequest {
                task: "Read guide.md".into(),
                session_id: None,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed);
    let journal = rows(&std::fs::read(s.session_path(&out.session_id)).unwrap());
    let run = journal
        .iter()
        .find(|r| r["kind"] == "run_finished")
        .unwrap()["run_id"]
        .as_str()
        .unwrap();
    let output = evaluate(&s, &out.session_id, run).await;
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["eligible"], 2);
    assert_eq!(report["results"][0]["actual_source"], "tty_always");
    assert_eq!(report["results"][0]["actual_decision"], "allow");
    assert_eq!(report["results"][1]["actual_source"], "no_tty");
    assert_eq!(report["results"][1]["actual_decision"], "deny");
    assert_eq!(decider.requests.lock().unwrap().len(), 2);
}
