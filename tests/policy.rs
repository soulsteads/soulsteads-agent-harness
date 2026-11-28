//! Engine-level tests for the M2 seams shared by the CLI and ACP: per-tool
//! approval (`allow`/`ask`/`deny`), async tool cancellation with honest journal
//! state, and grant pinning on resume.

mod common;

use async_trait::async_trait;
use common::*;
use serde_json::Value;
use soulsteads_harness::config::Config;
use soulsteads_harness::events::{Event, VecSink};
use soulsteads_harness::policy::{
    ApprovalDecision, ApprovalRequest, ApproveAll, Approver, DenyAsk,
};
use soulsteads_harness::tools::{Effect, Tool, ToolError, ToolOutput};
use soulsteads_harness::{
    build_engine_with, Engine, EngineOptions, HarnessError, RunOutcome, RunRequest, RunStatus,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

const WRITE: &str = r#"{"path":"a.txt","content":"hello"}"#;

fn req(task: &str, session: Option<&str>) -> RunRequest {
    RunRequest {
        task: task.into(),
        session_id: session.map(str::to_string),
        ack_interrupted: vec![],
        allow_instruction_change: false,
        allow_grants_change: false,
    }
}

fn journal(s: &Setup, sid: &str) -> Vec<Value> {
    std::fs::read_to_string(s.session_path(sid))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn kinds(j: &[Value]) -> Vec<String> {
    j.iter()
        .map(|v| v["kind"].as_str().unwrap().to_string())
        .collect()
}

fn engine_with(s: &Setup, approver: Option<Arc<dyn Approver>>) -> (Engine, Arc<VecSink>) {
    let sink = Arc::new(VecSink::default());
    let e = build_engine_with(
        &s.loaded(),
        &s.home(),
        sink.clone(),
        EngineOptions {
            workspace: None,
            approver,
            ..Default::default()
        },
    )
    .unwrap();
    (e, sink)
}

async fn go(e: &Engine, task: &str, session: Option<&str>) -> Result<RunOutcome, HarnessError> {
    e.run(req(task, session), CancellationToken::new()).await
}

#[tokio::test]
async fn ask_without_an_approver_fails_closed_and_is_journaled() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[("c1", "write_file", WRITE)])),
        ok(text_body("could not write")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.grants_extra = r#"approval = { write_file = "ask" }"#;
    let (e, sink) = engine_with(&s, None); // default approver = DenyAsk
    let o = go(&e, "write", None).await.unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    assert!(!s.workspace().join("a.txt").exists(), "tool must not run");
    let j = journal(&s, &o.session_id);
    let k = kinds(&j);
    assert!(!k.contains(&"tool_attempt".to_string()));
    let ap = j.iter().find(|v| v["kind"] == "approval_decision").unwrap();
    assert_eq!(ap["decision"], "deny");
    assert_eq!(ap["source"], "no_approver");
    let res = j.iter().find(|v| v["kind"] == "tool_result").unwrap();
    assert_eq!(res["status"], "denied");
    assert!(sink
        .events()
        .iter()
        .any(|e| matches!(e.event, Event::ToolDenied { .. })));
    // explicit DenyAsk behaves the same
    let _ = DenyAsk;
}

struct Recording(Mutex<Vec<ApprovalRequest>>);

#[async_trait]
impl Approver for Recording {
    async fn approve(&self, r: &ApprovalRequest, _: &CancellationToken) -> ApprovalDecision {
        self.0.lock().unwrap().push(r.clone());
        ApprovalDecision::Allow {
            source: "test".into(),
        }
    }
}

#[tokio::test]
async fn approved_ask_is_journaled_before_the_attempt_and_runs() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[("c1", "write_file", WRITE)])),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.grants_extra = r#"approval = { write_file = "ask" }"#;
    let rec = Arc::new(Recording(Mutex::new(vec![])));
    let (e, _) = engine_with(&s, Some(rec.clone()));
    let o = go(&e, "write", None).await.unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    assert_eq!(
        std::fs::read_to_string(s.workspace().join("a.txt")).unwrap(),
        "hello"
    );
    let k = kinds(&journal(&s, &o.session_id));
    let ap = k.iter().position(|x| x == "approval_decision").unwrap();
    let at = k.iter().position(|x| x == "tool_attempt").unwrap();
    assert!(ap < at, "approval must be durable before the effect");
    let seen = rec.0.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].tool, "write_file");
    assert_eq!(seen[0].effect, "mutating");
    // read-only default (allow) tools never ask
    drop(seen);
    let _ = ApproveAll;
}

#[tokio::test]
async fn policy_deny_never_runs_and_never_asks() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[("c1", "write_file", WRITE)])),
        ok(text_body("ok")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.grants_extra = r#"approval = { write_file = "deny" }"#;
    let rec = Arc::new(Recording(Mutex::new(vec![])));
    let (e, _) = engine_with(&s, Some(rec.clone()));
    let o = go(&e, "write", None).await.unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    assert!(!s.workspace().join("a.txt").exists());
    assert!(rec.0.lock().unwrap().is_empty());
    let j = journal(&s, &o.session_id);
    let ap = j.iter().find(|v| v["kind"] == "approval_decision").unwrap();
    assert_eq!(ap["source"], "policy");
}

struct Cancelling;

#[async_trait]
impl Approver for Cancelling {
    async fn approve(&self, _: &ApprovalRequest, _: &CancellationToken) -> ApprovalDecision {
        ApprovalDecision::Cancelled {
            source: "test".into(),
        }
    }
}

#[tokio::test]
async fn approver_cancellation_cancels_the_run_without_running_the_tool() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(calls_body(&[("c1", "write_file", WRITE)]))]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.grants_extra = r#"approval = { write_file = "ask" }"#;
    let (e, _) = engine_with(&s, Some(Arc::new(Cancelling)));
    let o = go(&e, "write", None).await.unwrap();
    assert_eq!(o.status, RunStatus::Cancelled);
    assert!(!s.workspace().join("a.txt").exists());
    let j = journal(&s, &o.session_id);
    assert!(!kinds(&j).contains(&"tool_attempt".to_string()));
    assert_eq!(
        j.iter().find(|v| v["kind"] == "approval_decision").unwrap()["decision"],
        "cancelled"
    );
    // history stays valid: the call was answered, so a resume works.
    assert!(kinds(&j).contains(&"tool_result".to_string()));
}

/// Waits for the approver forever; the run's cancel token must still end it.
struct Hanging;

#[async_trait]
impl Approver for Hanging {
    async fn approve(&self, _: &ApprovalRequest, _: &CancellationToken) -> ApprovalDecision {
        std::future::pending().await
    }
}

#[tokio::test]
async fn cancel_while_waiting_for_approval_stops_the_run() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(calls_body(&[("c1", "write_file", WRITE)]))]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.grants_extra = r#"approval = { write_file = "ask" }"#;
    let (e, _) = engine_with(&s, Some(Arc::new(Hanging)));
    let cancel = CancellationToken::new();
    let c = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        c.cancel();
    });
    let t = std::time::Instant::now();
    let o = e.run(req("write", None), cancel).await.unwrap();
    assert_eq!(o.status, RunStatus::Cancelled);
    assert!(t.elapsed().as_secs() < 3);
    assert!(!s.workspace().join("a.txt").exists());
}

/// A mutating tool that is slow and observes whether it finished.
struct Slow(Arc<AtomicBool>);

#[async_trait]
impl Tool for Slow {
    fn name(&self) -> &'static str {
        "slow_write"
    }
    fn description(&self) -> &'static str {
        "slow test tool"
    }
    fn parameters(&self) -> Value {
        serde_json::json!({"type":"object","properties":{}})
    }
    fn effect(&self) -> Effect {
        Effect::Mutating
    }
    async fn call(&self, _: &Value, _: &CancellationToken) -> Result<ToolOutput, ToolError> {
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        self.0.store(true, Ordering::SeqCst);
        Ok(ToolOutput {
            text: "slow done".into(),
        })
    }
}

#[tokio::test]
async fn cancel_mid_tool_leaves_an_unknown_effect_attempt_never_completed() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[("c1", "slow_write", "{}")])),
        ok(text_body("after ack")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let (mut e, sink) = engine_with(&s, None);
    let finished = Arc::new(AtomicBool::new(false));
    e.registry.register(Arc::new(Slow(finished.clone())));
    e.policy.granted_tools.insert("slow_write".into());
    let cancel = CancellationToken::new();
    let c = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        c.cancel();
    });
    let t = std::time::Instant::now();
    let o = e.run(req("slow", None), cancel).await.unwrap();
    assert!(
        t.elapsed().as_secs() < 5,
        "a tool in flight must not defeat cancel"
    );
    assert_eq!(o.status, RunStatus::Cancelled);
    assert!(!finished.load(Ordering::SeqCst));
    assert!(sink
        .events()
        .iter()
        .any(|e| matches!(e.event, Event::ToolInterrupted { .. })));
    let j = journal(&s, &o.session_id);
    let k = kinds(&j);
    assert!(k.contains(&"tool_attempt".to_string()));
    assert!(
        !k.contains(&"tool_result".to_string()),
        "an interrupted attempt must never get a completed result"
    );
    assert_eq!(j.last().unwrap()["status"], "cancelled");
    let aid = j.iter().find(|v| v["kind"] == "tool_attempt").unwrap()["attempt_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Resume is refused until the operator acknowledges; nothing is replayed.
    let (mut e2, _) = engine_with(&s, None);
    e2.registry.register(Arc::new(Slow(finished.clone())));
    e2.policy.granted_tools.insert("slow_write".into());
    let err = go(&e2, "again", Some(&o.session_id)).await.unwrap_err();
    assert_eq!(err.code(), "interrupted_effect");
    let mut r = req("again", Some(&o.session_id));
    r.ack_interrupted = vec![aid];
    let o2 = e2.run(r, CancellationToken::new()).await.unwrap();
    assert_eq!(o2.status, RunStatus::Completed);
    assert!(!finished.load(Ordering::SeqCst), "never replayed");
}

#[tokio::test]
async fn grants_change_on_resume_is_refused_unless_allowed_and_then_recorded() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(text_body("one")),
        ok(text_body("two")),
        ok(text_body("three")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, _) = engine_with(&s, None);
    let o = go(&e, "first", None).await.unwrap();

    // Same agent id, fewer tools: a different grant set.
    let mut narrower = Setup::new(d.path(), &srv.url);
    narrower.tools = &["read_file"];
    let (e2, sink2) = engine_with(&narrower, None);
    let err = go(&e2, "second", Some(&o.session_id)).await.unwrap_err();
    assert_eq!(err.code(), "grants_changed");
    let mut r = req("second", Some(&o.session_id));
    r.allow_grants_change = true;
    let o2 = e2.run(r, CancellationToken::new()).await.unwrap();
    assert_eq!(o2.status, RunStatus::Completed);
    assert!(sink2
        .events()
        .iter()
        .any(|e| matches!(e.event, Event::GrantsChanged { .. })));
    let k = kinds(&journal(&narrower, &o.session_id));
    assert!(k.contains(&"grants_changed".to_string()));
    // the new grant is now the recorded one
    let o3 = go(&e2, "third", Some(&o.session_id)).await.unwrap();
    assert_eq!(o3.status, RunStatus::Completed);
}

#[tokio::test]
async fn a_pre_m2_journal_without_recorded_grants_is_refused_with_a_clear_message() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("x"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let sid = "legacy-grants-0001";
    s.seed_with(
        sid,
        serde_json::json!({"workspace": null, "tools": null}),
        &[],
    );
    let (e, _) = engine_with(&s, None);
    let err = go(&e, "hi", Some(sid)).await.unwrap_err();
    assert_eq!(err.code(), "grants_changed");
    assert!(err.to_string().contains("no recorded grants"));
    let _ = Config::load; // keep the import used on all cfgs
}

#[tokio::test]
async fn legacy_journal_without_attempt_ids_gets_a_clear_error() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("x"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let sid = "legacy-journal-0001";
    s.seed(
        sid,
        &[
            rec(
                "run_started",
                serde_json::json!({"run_id":"r1","system_sha256":"x"}),
            ),
            rec(
                "user_message",
                serde_json::json!({"run_id":"r1","content":"t"}),
            ),
            rec(
                "assistant_message",
                serde_json::json!({"run_id":"r1","content":null,
                    "tool_calls":[{"id":"c1","name":"write_file","arguments":"{}"}]}),
            ),
        ],
    );
    let (e, _) = engine_with(&s, None);
    let err = go(&e, "hi", Some(sid)).await.unwrap_err();
    assert_eq!(err.code(), "journal_corrupt");
    assert!(err.to_string().contains("legacy journal format"), "{err}");
}
