//! Scripted wire tests for operator-configured before_tool admission.
mod common;

use common::*;
use serde_json::{json, Value};
use soulsteads_harness::config::Config;
use soulsteads_harness::events::{Event, VecSink};
use soulsteads_harness::policy::ApproveAll;
use soulsteads_harness::{
    build_engine_with, Engine, EngineOptions, HarnessError, RunRequest, RunStatus,
};
use std::{process::Command, sync::Arc};
use tokio_util::sync::CancellationToken;

fn request(session_id: Option<String>) -> RunRequest {
    RunRequest {
        task: "Run the tool fixture".into(),
        session_id,
        ack_interrupted: vec![],
        allow_instruction_change: false,
        allow_grants_change: false,
    }
}

#[test]
fn capabilities_reports_only_active_hook_configuration() {
    let temp = tempfile::tempdir().unwrap();
    let mut s = Setup::new(temp.path(), "http://127.0.0.1:1/v1");
    let capabilities = |s: &Setup| -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .arg("--config")
            .arg(s.config_path())
            .arg("--home")
            .arg(s.home())
            .arg("capabilities")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let absent = capabilities(&s);
    assert!(absent.get("hooks").is_none());
    s.extra_toml = "[hooks.before_tool]";
    assert_eq!(capabilities(&s), absent);
    s.extra_toml = "[hooks.before_tool]\nmutating = 'ask'";
    assert_eq!(
        capabilities(&s)["hooks"]["before_tool"],
        json!({"mutating":"ask"})
    );
}

fn approved(s: &Setup) -> (Engine, Arc<VecSink>) {
    let sink = Arc::new(VecSink::default());
    let engine = build_engine_with(
        &s.loaded(),
        &s.home(),
        sink.clone(),
        EngineOptions {
            approver: Some(Arc::new(ApproveAll)),
            ..Default::default()
        },
    )
    .unwrap();
    (engine, sink)
}

fn journal(s: &Setup, sid: &str) -> Vec<Value> {
    std::fs::read_to_string(s.session_path(sid))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn ask_requires_real_approval_then_journals_before_write() {
    let temp = tempfile::tempdir().unwrap();
    let tools = &[
        ("observe", "read_file", r#"{"path":"input.txt"}"#),
        (
            "change",
            "write_file",
            r#"{"path":"output.txt","content":"approval canary"}"#,
        ),
    ];
    let server = start(vec![
        ok(calls_body(tools)),
        ok(text_body("done")),
        ok(calls_body(tools)),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(temp.path(), &server.url);
    s.extra_toml = "[hooks.before_tool]\nmutating = 'ask'";
    std::fs::write(s.workspace().join("input.txt"), "read canary").unwrap();
    let target = s.workspace().join("output.txt");

    let (engine, _) = s.engine();
    let first = engine
        .run(request(None), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(first.status, RunStatus::Completed);
    assert!(!target.exists());
    let rows = journal(&s, &first.session_id);
    assert!(rows.iter().any(|r| r["kind"] == "approval_decision"
        && r["call_id"] == "change"
        && r["decision"] == "deny"
        && r["source"] == "no_approver"));
    assert!(rows
        .iter()
        .any(|r| r["kind"] == "tool_result" && r["call_id"] == "observe" && r["status"] == "ok"));
    assert!(!rows
        .iter()
        .any(|r| r["kind"] == "tool_attempt" && r["call_id"] == "change"));
    assert!(!engine
        .store
        .inspect(&first.session_id)
        .unwrap()
        .effects_unknown());

    let (engine, sink) = approved(&s);
    let second = engine
        .run(request(Some(first.session_id)), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(second.status, RunStatus::Completed);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "approval canary");
    assert!(sink.events().iter().any(|e| matches!(&e.event, Event::ToolProposed { approval, call_id, .. } if approval == "ask" && call_id == "change")));
    let rows = journal(&s, &second.session_id);
    let approved_at = rows
        .iter()
        .position(|r| {
            r["kind"] == "approval_decision" && r["call_id"] == "change" && r["decision"] == "allow"
        })
        .unwrap();
    let attempted_at = rows
        .iter()
        .position(|r| r["kind"] == "tool_attempt" && r["call_id"] == "change")
        .unwrap();
    assert!(approved_at < attempted_at);
}

#[tokio::test]
async fn policy_and_hook_denials_cannot_be_approved_away() {
    let temp = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(calls_body(&[
            ("base", "read_file", r#"{"path":"input.txt"}"#),
            (
                "hook",
                "write_file",
                r#"{"path":"output.txt","content":"must not run"}"#,
            ),
            (
                "missing",
                "edit_file",
                r#"{"path":"input.txt","old_text":"original","new_text":"oops"}"#,
            ),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(temp.path(), &server.url);
    s.extra_toml = "[hooks.before_tool]\nread_only = 'ask'\nmutating = 'deny'";
    s.grants_extra = "approval = { read_file = 'deny', write_file = 'ask' }";
    let input = s.workspace().join("input.txt");
    std::fs::write(&input, "original").unwrap();
    let (engine, _) = approved(&s);
    let out = engine
        .run(request(None), CancellationToken::new())
        .await
        .unwrap();
    let rows = journal(&s, &out.session_id);
    assert!(!rows.iter().any(|r| r["kind"] == "tool_attempt"));
    let actual: Vec<_> = rows
        .iter()
        .filter(|r| r["kind"] == "approval_decision")
        .map(|r| (&r["call_id"], &r["decision"], &r["source"]))
        .collect();
    assert_eq!(
        actual,
        vec![
            (&json!("base"), &json!("deny"), &json!("policy")),
            (&json!("hook"), &json!("deny"), &json!("before_tool"))
        ]
    );
    assert!(rows.iter().any(|r| r["kind"] == "tool_result"
        && r["call_id"] == "missing"
        && r["status"] == "denied"));
    assert_eq!(std::fs::read_to_string(input).unwrap(), "original");
    assert!(!s.workspace().join("output.txt").exists());
}

#[tokio::test]
async fn changing_or_removing_a_hook_requires_existing_grant_change_gate() {
    let temp = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(text_body("legacy")),
        ok(text_body("adopt")),
        ok(text_body("reordered")),
    ])
    .await;
    let mut s = Setup::new(temp.path(), &server.url);
    let original = s
        .engine()
        .0
        .run(request(None), CancellationToken::new())
        .await
        .unwrap();
    let sid = original.session_id;
    s.extra_toml = "[hooks.before_tool]"; // An empty table has no effective policy or identity.
    let empty = s.engine().0;
    assert!(empty
        .grants
        .tools
        .iter()
        .all(|t| !t.starts_with("before_tool:")));
    s.extra_toml = "[hooks.before_tool]\nmutating = 'ask'\nunknown = 'deny'";
    let (hook, _) = s.engine();
    let path = s.session_path(&sid);
    let before = std::fs::read(&path).unwrap();
    assert!(matches!(
        hook.run(request(Some(sid.clone())), CancellationToken::new())
            .await,
        Err(HarnessError::GrantsChanged { .. })
    ));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    let mut adopt = request(Some(sid.clone()));
    adopt.allow_grants_change = true;
    hook.run(adopt, CancellationToken::new()).await.unwrap();
    let rows = journal(&s, &sid);
    assert_eq!(
        rows.iter()
            .filter(|r| r["kind"] == "grants_changed")
            .count(),
        1
    );
    s.extra_toml = "[hooks.before_tool]\nunknown = 'deny'\nmutating = 'ask'";
    s.engine()
        .0
        .run(request(Some(sid.clone())), CancellationToken::new())
        .await
        .unwrap();
    s.extra_toml = "";
    let before = std::fs::read(&path).unwrap();
    assert!(matches!(
        s.engine()
            .0
            .run(request(Some(sid)), CancellationToken::new())
            .await,
        Err(HarnessError::GrantsChanged { .. })
    ));
    assert_eq!(std::fs::read(path).unwrap(), before);
    assert_eq!(server.requests.lock().unwrap().len(), 3);
}

#[test]
fn only_closed_world_narrowing_modes_are_admitted() {
    let temp = tempfile::tempdir().unwrap();
    for invalid in [
        "mutating = 'allow'",
        "mutating = 'approve'",
        "mutation = 'ask'",
        "mutating = true",
    ] {
        let hook = format!("[hooks.before_tool]\n{invalid}");
        let mut s = Setup::new(temp.path(), "http://127.0.0.1:1/v1");
        s.extra_toml = &hook;
        assert!(Config::load(&s.config_path()).is_err(), "{invalid}");
    }
}

#[tokio::test]
async fn composed_reads_and_offline_evidence_cannot_bypass_read_approval() {
    let temp = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(calls_body(&[
            ("batch", "read_batch", r#"{"pattern":"needle","path":"."}"#),
            ("direct", "read_file", r#"{"path":"input.txt"}"#),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(temp.path(), &server.url);
    s.extra_toml = "[hooks.before_tool]\nread_only = 'ask'";
    s.tools = &["read_batch", "read_file", "search_files", "session_search"];
    std::fs::write(s.workspace().join("input.txt"), "needle canary").unwrap();

    let (e, _) = approved(&s);
    let outcome = e
        .run(request(None), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(
        outcome.tool_calls, 2,
        "no nested batch operations were charged"
    );
    let rows = journal(&s, &outcome.session_id);
    assert!(rows
        .iter()
        .any(|r| r["kind"] == "tool_result" && r["call_id"] == "batch" && r["status"] == "denied"));
    assert!(!rows
        .iter()
        .any(|r| r["kind"] == "tool_attempt" && r["call_id"] == "batch"));
    assert!(rows
        .iter()
        .any(|r| r["kind"] == "tool_result" && r["call_id"] == "direct" && r["status"] == "ok"));

    let before = std::fs::read(s.session_path(&outcome.session_id)).unwrap();
    let offline = soulsteads_harness::build_offline_engine(&s.loaded(), &s.home(), None).unwrap();
    let refused = offline
        .inspect_evidence(
            &request(Some(outcome.session_id.clone())),
            "session_search",
            &json!({"query":"fixture","max_results":1,"max_bytes":256}),
        )
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("requires approval mode allow"));
    assert_eq!(
        std::fs::read(s.session_path(&outcome.session_id)).unwrap(),
        before
    );
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn checker_is_subject_to_the_same_floor() {
    let temp = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(text_body("proposed answer")),
        ok(calls_body(&[(
            "checker-read",
            "read_file",
            r#"{"path":"input.txt"}"#,
        )])),
        ok(text_body(
            r#"{"decision":"complete","reason":"checked","evidence":[]}"#,
        )),
    ])
    .await;
    let mut s = Setup::new(temp.path(), &server.url);
    s.extra_toml = "[hooks.before_tool]\nread_only = 'deny'\n[hooks.before_stop]\nenabled = true\nprompt = 'Verify the result.'\ntools = ['read_file']";
    std::fs::write(
        s.workspace().join("input.txt"),
        "checker should not read this",
    )
    .unwrap();
    let (e, _) = approved(&s);
    let out = e
        .run(request(None), CancellationToken::new())
        .await
        .unwrap();
    let rows = journal(&s, &out.session_id);
    assert!(rows.iter().any(|r| r["kind"] == "approval_decision"
        && r["check_id"].is_string()
        && r["call_id"] == "checker-read"
        && r["source"] == "before_tool"
        && r["decision"] == "deny"));
    assert!(!rows
        .iter()
        .any(|r| r["kind"] == "tool_attempt" && r["call_id"] == "checker-read"));
}
