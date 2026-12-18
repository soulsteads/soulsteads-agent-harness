//! Real coordinator CLI restart, controlled model, and a separate loopback peer.
mod common;
use axum::{body::Bytes, http::HeaderMap, routing::post, Router};
use common::*;
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::Notify,
};

const TOKEN: &str = "synthetic-recovery-key-local-only";
const ACK_TIMEOUT: Duration = Duration::from_secs(10);

struct Peer {
    address: std::net::SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
    notify_on_send: Arc<Notify>,
    change_context: Arc<std::sync::atomic::AtomicBool>,
    keep_working: Arc<std::sync::atomic::AtomicBool>,
}

async fn peer(hold_ack: bool) -> Peer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let wait = Arc::new(Notify::new());
    let change_context = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let keep_working = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (requests, notify, context, working) = (
        seen.clone(),
        wait.clone(),
        change_context.clone(),
        keep_working.clone(),
    );
    let app = Router::new().route("/a2a", post(move |headers: HeaderMap, body: Bytes| {
        let (requests, notify, context, working) = (requests.clone(), notify.clone(), context.clone(), working.clone());
        async move {
            assert_eq!(headers["authorization"], format!("Bearer {TOKEN}"));
            let rpc: Value = serde_json::from_slice(&body).unwrap();
            let method = rpc["method"].as_str().unwrap();
            requests.lock().unwrap().push(method.into());
            let mut task = json!({"id":"test-task","contextId":"stable-context","status":{"state":"TASK_STATE_WORKING"}});
            let result = match method {
                "SendMessage" => {
                    notify.notify_one();
                    assert_eq!(rpc["params"]["configuration"]["returnImmediately"], true);
                    if hold_ack {
                        std::future::pending::<()>().await;
                    }
                    json!({"task":task})
                }
                "GetTask" => {
                    assert_eq!(rpc["params"]["id"], "test-task");
                    if context.load(std::sync::atomic::Ordering::Relaxed) {
                        task["contextId"] = "wrong-context".into();
                    }
                    if !working.load(std::sync::atomic::Ordering::Relaxed) {
                        task["status"]["state"] = "TASK_STATE_COMPLETED".into();
                    }
                    task["artifacts"] = json!([{"artifactId":"report", "parts":[{"text":"Independent peer report."}]}]);
                    task
                }
                _ => panic!("unexpected method {method}"),
            };
            ([("content-type","application/json")], json!({"jsonrpc":"2.0","id":rpc["id"],"result":result}).to_string())
        }
    }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Peer {
        address,
        seen,
        notify_on_send: wait,
        change_context,
        keep_working,
    }
}

fn config(
    dir: &Path,
    model: &FakeServer,
    address: std::net::SocketAddr,
    tools: &[&str],
    approval: &str,
) -> PathBuf {
    let mut setup = Setup::new(dir, &model.url);
    let extra =
        format!("[a2a_peers.reviewer]\naddress = '{address}'\ntoken_env = 'RECOVERY_PEER_TOKEN'\n");
    setup.extra_toml = &extra;
    setup.tools = tools;
    setup.grants_extra = approval;
    let file = dir.join("agent.toml");
    std::fs::write(&file, setup.toml()).unwrap();
    file
}

fn cli(dir: &Path, cfg: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
    command.args([
        "--config",
        cfg.to_str().unwrap(),
        "--home",
        dir.join("home").to_str().unwrap(),
    ]);
    command.env("RECOVERY_PEER_TOKEN", TOKEN);
    command
}

fn model_schedule() -> Vec<Step> {
    vec![
        ok(calls_body(&[(
            "send-review",
            "a2a_send",
            r#"{"peer":"reviewer","brief":"Review the local fixture only.","return_immediately":true}"#,
        )])),
        ok(text_body("The peer is independent.")),
    ]
}

async fn coordinator(dir: &Path, cfg: &Path) -> (Child, String) {
    let mut child = cli(dir, cfg)
        .args([
            "run",
            "--approve-ask",
            "Ask the independent peer to review this fixture.",
        ])
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let first = tokio::time::timeout(ACK_TIMEOUT, lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let value: Value = serde_json::from_str(&first).unwrap();
    let session = value["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no session: {first}"))
        .to_owned();
    tokio::spawn(async move { while matches!(lines.next_line().await, Ok(Some(_))) {} });
    (child, session)
}

async fn receipt(dir: &Path, cfg: &Path, session: &str) -> Value {
    let output = cli(dir, cfg)
        .args(["a2a", "receipts", session])
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    value["attempts"][0].clone()
}

async fn reconcile(dir: &Path, cfg: &Path, session: &str, attempt: &str) -> (bool, Value) {
    let output = cli(dir, cfg)
        .args(["a2a", "reconcile", session, attempt])
        .output()
        .await
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains(TOKEN) && !text.contains("stable-context"));
    (
        output.status.success(),
        serde_json::from_str(&text)
            .unwrap_or_else(|_| panic!("{text}; stderr={:?}", output.stderr)),
    )
}

fn assert_reason(result: (bool, Value), reason: &str) {
    assert!(!result.0, "{:?}", result.1);
    assert!(
        result.1["message"].as_str().unwrap().contains(reason),
        "{:?}",
        result.1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn killed_after_ack_reconciles_same_task_once_and_never_sends_again() {
    let dir = tempfile::tempdir().unwrap();
    let peer = peer(false).await;
    let (model, followup, _hold) = start_with_response_gate(model_schedule(), 1).await;
    let grants = ["a2a_send", "a2a_get_task"];
    let cfg = config(dir.path(), &model, peer.address, &grants, "");
    let (mut child, session) = coordinator(dir.path(), &cfg).await;
    tokio::time::timeout(ACK_TIMEOUT, followup)
        .await
        .unwrap()
        .unwrap();
    let sent = receipt(dir.path(), &cfg, &session).await;
    let attempt = sent["attempt_id"].as_str().unwrap();
    assert_eq!(sent["task_id"], "test-task");
    assert_reason(
        reconcile(dir.path(), &cfg, &session, attempt).await,
        "locked",
    );
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    let journal = dir
        .path()
        .join("home/agents/tester/sessions")
        .join(format!("{session}.jsonl"));
    let lock = journal.with_extension("lock");
    let before_journal = std::fs::read(&journal).unwrap();
    let before_lock = std::fs::read(&lock).unwrap();
    let (success, result) = reconcile(dir.path(), &cfg, &session, attempt).await;
    assert!(success, "{result}");
    assert_eq!(result["task_id"], "test-task");
    assert_eq!(result["run_id"], sent["run_id"]);
    assert_eq!(result["receipt_sha256"], sent["result"]["record_sha256"]);
    assert_eq!(
        result["observation"]["untrusted_peer_text"],
        "Independent peer report."
    );
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
    assert_eq!(std::fs::read(&journal).unwrap(), before_journal);
    assert_eq!(std::fs::read(&lock).unwrap(), before_lock);

    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let changed = config(dir.path(), &model, other.local_addr().unwrap(), &grants, "");
    assert_reason(
        reconcile(dir.path(), &changed, &session, attempt).await,
        "peer_changed",
    );
    let revoked = config(dir.path(), &model, peer.address, &["a2a_send"], "");
    assert_reason(
        reconcile(dir.path(), &revoked, &session, attempt).await,
        "grant_revoked",
    );
    let needs_approval = config(
        dir.path(),
        &model,
        peer.address,
        &grants,
        "approval = { a2a_get_task = 'ask' }",
    );
    assert_reason(
        reconcile(dir.path(), &needs_approval, &session, attempt).await,
        "read_permission_required",
    );
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);

    let cfg = config(dir.path(), &model, peer.address, &grants, "");
    peer.change_context
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert_reason(
        reconcile(dir.path(), &cfg, &session, attempt).await,
        "peer_context_changed",
    );
    assert_eq!(
        *peer.seen.lock().unwrap(),
        ["SendMessage", "GetTask", "GetTask"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn killed_after_dispatch_without_ack_never_guesses_task_or_resends() {
    let dir = tempfile::tempdir().unwrap();
    let peer = peer(true).await;
    let model = start(model_schedule()).await;
    let cfg = config(
        dir.path(),
        &model,
        peer.address,
        &["a2a_send", "a2a_get_task"],
        "",
    );
    let (mut child, session) = coordinator(dir.path(), &cfg).await;
    tokio::time::timeout(ACK_TIMEOUT, peer.notify_on_send.notified())
        .await
        .unwrap();
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    let sent = receipt(dir.path(), &cfg, &session).await;
    assert_eq!(sent["outcome"], "unknown");
    let attempt = sent["attempt_id"].as_str().unwrap();
    assert_reason(
        reconcile(dir.path(), &cfg, &session, attempt).await,
        "dispatch_unknown",
    );
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelled_parent_refuses_recovery_even_with_a_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let peer = peer(false).await;
    let (model, followup, _hold) = start_with_response_gate(model_schedule(), 1).await;
    let cfg = config(
        dir.path(),
        &model,
        peer.address,
        &["a2a_send", "a2a_get_task"],
        "",
    );
    let (mut child, session) = coordinator(dir.path(), &cfg).await;
    tokio::time::timeout(ACK_TIMEOUT, followup)
        .await
        .unwrap()
        .unwrap();
    let attempt = receipt(dir.path(), &cfg, &session).await["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let pid = child.id().unwrap().to_string();
    assert!(std::process::Command::new("kill")
        .args(["-INT", &pid])
        .status()
        .unwrap()
        .success());
    assert_eq!(
        tokio::time::timeout(ACK_TIMEOUT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .code(),
        Some(4)
    );
    assert_reason(
        reconcile(dir.path(), &cfg, &session, &attempt).await,
        "parent_cancelled",
    );
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage"]);
}

struct GoalBoard {
    address: std::net::SocketAddr,
    done: Arc<std::sync::atomic::AtomicBool>,
    reads: Arc<std::sync::atomic::AtomicUsize>,
}

async fn goal_board() -> GoalBoard {
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let state = done.clone();
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = reads.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route("/api/issues/DEMO-1", axum::routing::get(move |headers: HeaderMap| {
        let state = state.clone();
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(headers["authorization"], "Bearer wbv_reviewer_fixture");
            let (state, revision) = if state.load(std::sync::atomic::Ordering::Relaxed) {
                ("done", 2)
            } else {
                ("in_review", 1)
            };
            ([("content-type","application/json")], json!({
                "issue":{"project":"DEMO","key":"DEMO-1","kind":"epic","created_at":123,"revision":revision,
                    "state":state,"parent":null,"assignee":"worker",
                    "submission":{"id":"evidence","actor":"worker"},
                    "review":{"approved":true,"actor":"independent","submission_id":"evidence"}
                },
                "children":[], "blockers":[]
            }).to_string())
        }
    }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    GoalBoard {
        address,
        done,
        reads,
    }
}

fn goal_config(
    dir: &Path,
    model: &FakeServer,
    peer: std::net::SocketAddr,
    board: &GoalBoard,
) -> PathBuf {
    goal_config_with_policy(dir, model, peer, board, &["a2a_send", "a2a_get_task"], "")
}

fn goal_config_with_policy(
    dir: &Path,
    model: &FakeServer,
    peer: std::net::SocketAddr,
    board: &GoalBoard,
    tools: &[&str],
    approval: &str,
) -> PathBuf {
    let cfg = config(dir, model, peer, tools, approval);
    let original = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(&cfg, format!("{original}\n[goal]\nurl='http://{}'\nviewer_key_env='WORKBOARD_REVIEWER_FIXTURE'\nproject='DEMO'\nepic='DEMO-1'\ncreated_at=123\nworker='worker'\nindependent_reviewer='reviewer'\n", board.address)).unwrap();
    cfg
}

fn goal_cli(dir: &Path, cfg: &Path) -> Command {
    let mut command = cli(dir, cfg);
    command.env("WORKBOARD_REVIEWER_FIXTURE", "wbv_reviewer_fixture");
    command
}

async fn resume_goal(dir: &Path, cfg: &Path, session: &str, flags: &[&str]) -> (i32, String) {
    let output = goal_cli(dir, cfg)
        .args(["run", "--session", session])
        .args(flags)
        .arg("Continue the goal using its existing reviewer.")
        .output()
        .await
        .unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_goal_restart_repairs_receipt_and_only_workboard_can_complete() {
    let dir = tempfile::tempdir().unwrap();
    let peer = peer(false).await;
    let board = goal_board().await;
    let (model, followup, _hold) = start_with_response_gate(model_schedule(), 1).await;
    let cfg = goal_config(dir.path(), &model, peer.address, &board);
    let (mut child, session) = coordinator(dir.path(), &cfg).await;
    tokio::time::timeout(ACK_TIMEOUT, followup)
        .await
        .unwrap()
        .unwrap();
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    let (code, output) = resume_goal(dir.path(), &cfg, &session, &[]).await;
    assert_ne!(code, 0, "{output}");
    assert!(output.contains("goal_awaiting_review"), "{output}");
    assert!(!output.contains("Independent peer report."));
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
    let output = goal_cli(dir.path(), &cfg)
        .args(["goal-status", &session])
        .output()
        .await
        .unwrap();
    let state: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(state["tools_reserved"], 2);
    assert_eq!(state["reviewer"]["state"], "TASK_STATE_COMPLETED");
    assert_eq!(state["reviewer"]["receipt_recorded"], true);
    assert_eq!(model.requests.lock().unwrap().len(), 2);

    board.done.store(true, std::sync::atomic::Ordering::Relaxed);
    let (code, output) = resume_goal(dir.path(), &cfg, &session, &[]).await;
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("goal_verified"), "{output}");
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    let path = dir
        .path()
        .join("home/agents/tester/sessions")
        .join(format!("{session}.jsonl"));
    let journal = std::fs::read_to_string(path).unwrap();
    assert_eq!(
        journal
            .matches("\"kind\":\"goal_reviewer_dispatch_reserved\"")
            .count(),
        1
    );
    assert_eq!(
        journal
            .matches("\"kind\":\"goal_reviewer_receipt\"")
            .count(),
        1
    );
    assert!(!journal.contains("Independent peer report."));
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_goal_unknown_ack_and_cancelled_parent_never_read_or_resend() {
    for lose_ack in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let peer = peer(lose_ack).await;
        let board = goal_board().await;
        let (model, followup, _hold) = start_with_response_gate(model_schedule(), 1).await;
        let cfg = goal_config(dir.path(), &model, peer.address, &board);
        let (mut child, session) = coordinator(dir.path(), &cfg).await;
        if lose_ack {
            tokio::time::timeout(ACK_TIMEOUT, peer.notify_on_send.notified())
                .await
                .unwrap();
            child.kill().await.unwrap();
        } else {
            tokio::time::timeout(ACK_TIMEOUT, followup)
                .await
                .unwrap()
                .unwrap();
            let pid = child.id().unwrap().to_string();
            assert!(std::process::Command::new("kill")
                .args(["-INT", &pid])
                .status()
                .unwrap()
                .success());
        }
        tokio::time::timeout(ACK_TIMEOUT, child.wait())
            .await
            .unwrap()
            .unwrap();
        let (code, output) = resume_goal(dir.path(), &cfg, &session, &[]).await;
        assert_ne!(0, code, "{output}");
        assert!(
            output.contains(if lose_ack {
                "interrupted_effect"
            } else {
                "goal_cancelled"
            }),
            "{output}"
        );
        assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage"]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_goal_refuses_a_changed_reviewer_even_when_grant_changes_are_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let original = peer(false).await;
    let replacement = peer(false).await;
    let board = goal_board().await;
    let (model, followup, _hold) = start_with_response_gate(model_schedule(), 1).await;
    let cfg = goal_config(dir.path(), &model, original.address, &board);
    let (mut child, session) = coordinator(dir.path(), &cfg).await;
    tokio::time::timeout(ACK_TIMEOUT, followup)
        .await
        .unwrap()
        .unwrap();
    child.kill().await.unwrap();
    child.wait().await.unwrap();

    let cfg = goal_config(dir.path(), &model, replacement.address, &board);
    let (code, output) = resume_goal(dir.path(), &cfg, &session, &["--allow-grants-change"]).await;
    assert_ne!(code, 0, "{output}");
    assert!(output.contains("peer_changed"), "{output}");
    assert_eq!(*original.seen.lock().unwrap(), ["SendMessage"]);
    assert!(replacement.seen.lock().unwrap().is_empty());
    assert_eq!(model.requests.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_goal_refuses_revoked_reviewer_read_on_resume() {
    let dir = tempfile::tempdir().unwrap();
    let reviewer = peer(false).await;
    let board = goal_board().await;
    let (model, followup, _hold) = start_with_response_gate(model_schedule(), 1).await;
    let cfg = goal_config(dir.path(), &model, reviewer.address, &board);
    let (mut child, session) = coordinator(dir.path(), &cfg).await;
    tokio::time::timeout(ACK_TIMEOUT, followup)
        .await
        .unwrap()
        .unwrap();
    let sent = receipt(dir.path(), &cfg, &session).await;
    assert_eq!(sent["task_id"], "test-task");
    child.kill().await.unwrap();
    child.wait().await.unwrap();

    let both_tools = ["a2a_send", "a2a_get_task"];
    for (tools, approval, reason) in [
        (&["a2a_send"][..], "", "config_invalid"),
        (
            &both_tools[..],
            "approval = { a2a_get_task = 'deny' }",
            "read_permission_required",
        ),
    ] {
        let restricted = goal_config_with_policy(
            dir.path(),
            &model,
            reviewer.address,
            &board,
            tools,
            approval,
        );
        let (code, output) = resume_goal(
            dir.path(),
            &restricted,
            &session,
            &["--allow-grants-change"],
        )
        .await;
        assert_ne!(code, 0, "{output}");
        assert!(output.contains(reason), "{output}");
        assert!(!output.contains("goal_verified"), "{output}");
        assert_eq!(*reviewer.seen.lock().unwrap(), ["SendMessage"]);
        assert_eq!(model.requests.lock().unwrap().len(), 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn operator_can_watch_and_cancel_an_inactive_goal_waiting_on_its_reviewer() {
    use std::sync::atomic::Ordering::Relaxed;

    let dir = tempfile::tempdir().unwrap();
    let peer = peer(false).await;
    peer.keep_working.store(true, Relaxed);
    let board = goal_board().await;
    let (model, followup, _hold) = start_with_response_gate(model_schedule(), 1).await;
    let cfg = goal_config(dir.path(), &model, peer.address, &board);
    let (mut owner, session) = coordinator(dir.path(), &cfg).await;
    tokio::time::timeout(ACK_TIMEOUT, followup)
        .await
        .unwrap()
        .unwrap();
    owner.kill().await.unwrap();
    owner.wait().await.unwrap();

    let (code, resumed) = resume_goal(dir.path(), &cfg, &session, &[]).await;
    assert_ne!(code, 0);
    assert!(resumed.contains("goal_reviewer_pending"), "{resumed}");
    let status = goal_cli(dir.path(), &cfg)
        .args(["goal-status", &session, "--watch-secs", "1"])
        .output()
        .await
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    let raw = String::from_utf8(status.stdout).unwrap();
    assert!(!raw.contains("Independent peer report."), "{raw}");
    let mut views = raw
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap());
    let pending = views.next().unwrap();
    assert!(
        views.next().is_none(),
        "watch repeats an unchanged snapshot"
    );
    assert_eq!(pending["disposition"], "waiting");
    assert_eq!(pending["reason"], "reviewer_pending");
    assert_eq!(pending["owner_live"], Value::Null);
    assert_eq!(pending["reviewer"]["state"], "TASK_STATE_WORKING");
    assert!(pending["reviewer"]["last_observed_at_ms"].is_number());
    assert_eq!(pending["tools_reserved"], 2);
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
    assert_eq!(board.reads.load(Relaxed), 0);

    let wrong = uuid::Uuid::new_v4().to_string();
    let refused = goal_cli(dir.path(), &cfg)
        .args(["cancel-goal", &session, &wrong])
        .output()
        .await
        .unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    let goal = pending["goal_id"].as_str().unwrap();
    let cancelled = goal_cli(dir.path(), &cfg)
        .args(["cancel-goal", &session, goal])
        .output()
        .await
        .unwrap();
    assert!(cancelled.status.success(), "{cancelled:?}");
    let cancelled: Value = serde_json::from_slice(&cancelled.stdout).unwrap();
    assert_eq!(cancelled["goal_id"], goal);
    assert_eq!(cancelled["disposition"], "cancelled");
    assert_eq!(cancelled["reason"], "cancelled");

    peer.keep_working.store(false, Relaxed);
    board.done.store(true, Relaxed);
    let (code, resumed) = resume_goal(dir.path(), &cfg, &session, &[]).await;
    assert_eq!(code, 4, "{resumed}");
    assert!(resumed.contains("goal_cancelled"), "{resumed}");
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
    assert_eq!(board.reads.load(Relaxed), 0);
    assert_eq!(model.requests.lock().unwrap().len(), 2);
}
