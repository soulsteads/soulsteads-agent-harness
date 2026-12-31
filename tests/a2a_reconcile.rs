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
const ACK_TEXT: &str = "Synthetic acknowledgement marker.";

struct Peer {
    clipped: Arc<std::sync::atomic::AtomicBool>,
    report: Arc<Mutex<Option<String>>>,
    address: std::net::SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
    notify_on_send: Arc<Notify>,
    get_task_entered: Arc<Notify>,
    release_get_task: Arc<Notify>,
    pause_get_task: Arc<std::sync::atomic::AtomicBool>,
    change_context: Arc<std::sync::atomic::AtomicBool>,
    keep_working: Arc<std::sync::atomic::AtomicBool>,
}

async fn peer(hold_ack: bool) -> Peer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let wait = Arc::new(Notify::new());
    let change_context = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let report = Arc::new(Mutex::new(Some(String::from("Independent peer report."))));
    let current = report.clone();
    let clipped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let partial = clipped.clone();
    let get_task_entered = Arc::new(Notify::new());
    let release_get_task = Arc::new(Notify::new());
    let pause_get_task = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let keep_working = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (requests, notify, context, working) = (
        seen.clone(),
        wait.clone(),
        change_context.clone(),
        keep_working.clone(),
    );
    let (entered, release, pause) = (
        get_task_entered.clone(),
        release_get_task.clone(),
        pause_get_task.clone(),
    );
    let app = Router::new().route("/a2a", post(move |headers: HeaderMap, body: Bytes| {
        let current = current.clone();
        let partial=partial.clone();
        let (requests, notify, context, working) = (requests.clone(), notify.clone(), context.clone(), working.clone());
        let (entered, release, pause) = (entered.clone(), release.clone(), pause.clone());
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
                    task["status"]["message"] = json!({
                        "messageId":"ack-message", "contextId":"stable-context",
                        "taskId":"test-task", "role":"ROLE_AGENT", "parts":[{"text":ACK_TEXT}]
                    });
                    json!({"task":task})
                }
                "GetTask" => {
                    assert_eq!(rpc["params"]["id"], "test-task");
                    if pause.load(std::sync::atomic::Ordering::Relaxed) {
                        entered.notify_one();
                        release.notified().await;
                    }
                    if context.load(std::sync::atomic::Ordering::Relaxed) {
                        task["contextId"] = "wrong-context".into();
                    }
                    if !working.load(std::sync::atomic::Ordering::Relaxed) {
                        task["status"]["state"] = "TASK_STATE_COMPLETED".into();
                    }
                    if let Some(text)=current.lock().unwrap().as_ref() {
                        task["artifacts"] = json!([{"artifactId":"report", "parts":[{"text":text}]}]);
                    }
                    if partial.load(std::sync::atomic::Ordering::Relaxed) {
                        task["metadata"] = json!({"soulsteads":{"reason":"finish_reason=length: output may be truncated"}});
                    }
                    task
                }
                _ => panic!("unexpected method {method}"),
            };
            ([("content-type","application/json")], json!({"jsonrpc":"2.0","id":rpc["id"],"result":result}).to_string())
        }
    }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Peer {
        clipped,
        report,
        address,
        seen,
        notify_on_send: wait,
        get_task_entered,
        release_get_task,
        pause_get_task,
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

fn route_config(
    dir: &Path,
    model: &FakeServer,
    preferred: &Peer,
    alternate: &Peer,
    hint: &str,
    primary_token_env: &str,
) -> PathBuf {
    let mut setup = Setup::new(dir, &model.url);
    let extra = format!(
        "[a2a_peers.reviewer]\naddress = '{}'\ntoken_env = '{primary_token_env}'\n\n[a2a_peers.alternate]\naddress = '{}'\ntoken_env = 'RECOVERY_PEER_TOKEN'\n\n[a2a_preferences]\nreview = '{hint}'\n",
        preferred.address, alternate.address,
    );
    setup.extra_toml = &extra;
    setup.tools = &["a2a_send", "a2a_get_task"];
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
    command.env_remove("UNSET_A2A_TEST_CREDENTIAL");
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
async fn route_hints_do_not_replace_explicit_selection_or_approval() {
    for (selected, approve, denial, sends) in [
        ("missing", true, Some("unconfigured A2A peer"), 0),
        (
            "reviewer",
            true,
            Some("A2A peer bearer environment value is missing or invalid"),
            0,
        ),
        ("alternate", false, None, 0),
        ("alternate", true, None, 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let preferred = peer(false).await;
        let alternate = peer(false).await;
        let args = json!({"peer": selected, "brief": "Review the local fixture only.", "return_immediately": true});
        let model = start(vec![
            ok(calls_body(&[(
                "route-review",
                "a2a_send",
                &args.to_string(),
            )])),
            ok(text_body("Finished checking the configured route.")),
        ])
        .await;
        let cfg = route_config(
            dir.path(),
            &model,
            &preferred,
            &alternate,
            "reviewer",
            "UNSET_A2A_TEST_CREDENTIAL",
        );
        let mut cmd = cli(dir.path(), &cfg);
        cmd.arg("run").kill_on_drop(true);
        if approve {
            cmd.arg("--approve-ask");
        }
        let output = tokio::time::timeout(ACK_TIMEOUT, cmd.arg("Review this repository.").output())
            .await
            .unwrap()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let session = serde_json::from_str::<Value>(stdout.lines().next().unwrap()).unwrap();
        let path = Setup::new(dir.path(), &model.url)
            .session_path(session["session_id"].as_str().unwrap());
        let journal = std::fs::read_to_string(path).unwrap();
        let tasks = model.requests.lock().unwrap();
        assert_eq!(tasks.len(), 2);
        let wire: Value = serde_json::from_str(&tasks[0]).unwrap();
        let tools = wire["tools"].as_array().unwrap();
        let send = tools
            .iter()
            .find(|v| v["function"]["name"] == "a2a_send")
            .unwrap();
        assert!(
            send["function"]["parameters"]["properties"]["peer"]["description"]
                .as_str()
                .unwrap()
                .contains("review: reviewer")
        );
        assert!(!stdout.contains(TOKEN) && !journal.contains(TOKEN));
        assert!(preferred.seen.lock().unwrap().is_empty(), "{selected}");
        assert_eq!(alternate.seen.lock().unwrap().len(), sends, "{selected}");
        let records: Vec<Value> = journal
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        let record_count = |kind| records.iter().filter(|r| r["kind"] == kind).count();
        assert_eq!(record_count("tool_attempt"), sends, "{journal}");
        if let Some(reason) = denial {
            assert_eq!(record_count("approval_decision"), 0, "{journal}");
            assert!(
                tasks[1].contains(reason),
                "second provider request did not report denial"
            );
        }
        if !approve {
            assert!(
                records
                    .iter()
                    .any(|r| r["kind"] == "approval_decision" && r["decision"] == "deny"),
                "{journal}"
            );
        }
        if sends == 1 {
            assert_eq!(*alternate.seen.lock().unwrap(), ["SendMessage"]);
            assert!(
                records
                    .iter()
                    .any(|r| r["kind"] == "approval_decision" && r["decision"] == "allow"),
                "{journal}"
            );
        }
    }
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
    assert!(model.requests.lock().unwrap()[1].contains(ACK_TEXT));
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
    let preferred = peer(true).await;
    let alternate = peer(false).await;
    let model = start(model_schedule()).await;
    let cfg = route_config(
        dir.path(),
        &model,
        &preferred,
        &alternate,
        "reviewer",
        "RECOVERY_PEER_TOKEN",
    );
    let (mut child, session) = coordinator(dir.path(), &cfg).await;
    tokio::time::timeout(ACK_TIMEOUT, preferred.notify_on_send.notified())
        .await
        .unwrap();
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    let sent = receipt(dir.path(), &cfg, &session).await;
    assert_eq!(sent["outcome"], "unknown");
    let attempt = sent["attempt_id"].as_str().unwrap();
    let offline = cli(dir.path(), &cfg)
        .args(["agents", &session, "--json"])
        .output()
        .await
        .unwrap();
    assert!(offline.status.success(), "{offline:?}");
    let report: Value = serde_json::from_slice(&offline.stdout).unwrap();
    assert_eq!(report["entries"][0]["outcome"], "unknown");
    assert!(!cli(dir.path(), &cfg)
        .args(["agents", &session, "--refresh", attempt])
        .output()
        .await
        .unwrap()
        .status
        .success());
    let updated_hint = route_config(
        dir.path(),
        &model,
        &preferred,
        &alternate,
        "alternate",
        "RECOVERY_PEER_TOKEN",
    );
    assert_reason(
        reconcile(dir.path(), &updated_hint, &session, attempt).await,
        "dispatch_unknown",
    );
    assert_eq!(*preferred.seen.lock().unwrap(), ["SendMessage"]);
    assert!(alternate.seen.lock().unwrap().is_empty());
    assert_eq!(model.requests.lock().unwrap().len(), 1);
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
    stale_approval: Arc<std::sync::atomic::AtomicBool>,
    reads: Arc<std::sync::atomic::AtomicUsize>,
    hold_read: Arc<std::sync::atomic::AtomicBool>,
    read_entered: Arc<Notify>,
    release_read: Arc<Notify>,
}

async fn goal_board() -> GoalBoard {
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let state = done.clone();
    let stale_approval = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stale = stale_approval.clone();
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hold_read = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let read_entered = Arc::new(Notify::new());
    let release_read = Arc::new(Notify::new());
    let (count, hold, entered, release) = (
        reads.clone(),
        hold_read.clone(),
        read_entered.clone(),
        release_read.clone(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route("/api/issues/DEMO-1", axum::routing::get(move |headers: HeaderMap| {
        let state = state.clone();
        let stale = stale.clone();
        let (count, hold, entered, release) =
            (count.clone(), hold.clone(), entered.clone(), release.clone());
        async move {
            assert_eq!(headers["authorization"], "Bearer wbv_reviewer_fixture");
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if hold.load(std::sync::atomic::Ordering::Relaxed) {
                entered.notify_one();
                release.notified().await;
            }
            let (state, revision, reviewed_submission) =
                if !state.load(std::sync::atomic::Ordering::Relaxed) {
                    ("in_review", 1, "evidence")
                } else if stale.load(std::sync::atomic::Ordering::Relaxed) {
                    ("done", 2, "superseded-evidence")
                } else {
                    ("done", 3, "evidence")
                };
            ([("content-type","application/json")], json!({
                "issue":{"project":"DEMO","key":"DEMO-1","kind":"epic","created_at":123,"revision":revision,
                    "state":state,"parent":null,"assignee":"worker",
                    "submission":{"id":"evidence","actor":"worker"},
                    "review":{"approved":true,"actor":"independent","submission_id":reviewed_submission}
                },
                "children":[], "blockers":[]
            }).to_string())
        }
    }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    GoalBoard {
        address,
        done,
        stale_approval,
        reads,
        hold_read,
        read_entered,
        release_read,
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
    peer.pause_get_task
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let first = goal_cli(dir.path(), &cfg)
        .args([
            "run",
            "--session",
            &session,
            "Recover the existing reviewer.",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(ACK_TIMEOUT, peer.get_task_entered.notified())
        .await
        .expect("first resume must hold the writer while reading the reviewer");
    let competing = tokio::time::timeout(
        ACK_TIMEOUT,
        goal_cli(dir.path(), &cfg)
            .args(["run", "--session", &session, "Competing resume."])
            .output(),
    )
    .await
    .expect("a concurrent resume cannot wait for a new grant")
    .unwrap();
    peer.release_get_task.notify_one();
    assert!(!competing.status.success());
    let refusal = String::from_utf8_lossy(&competing.stdout).to_string()
        + &String::from_utf8_lossy(&competing.stderr);
    assert!(refusal.contains("session_locked"), "{refusal}");
    let first = tokio::time::timeout(ACK_TIMEOUT, first.wait_with_output())
        .await
        .expect("first resume must finish after its read")
        .unwrap();
    assert!(!first.status.success());
    let output = String::from_utf8(first.stdout).unwrap();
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

    board
        .stale_approval
        .store(true, std::sync::atomic::Ordering::Relaxed);
    board.done.store(true, std::sync::atomic::Ordering::Relaxed);
    let (code, output) = resume_goal(dir.path(), &cfg, &session, &[]).await;
    assert_ne!(code, 0, "{output}");
    assert!(output.contains("goal_evidence_unavailable"), "{output}");
    assert!(!output.contains("goal_verified"), "{output}");
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
    assert_eq!(model.requests.lock().unwrap().len(), 2);

    board
        .stale_approval
        .store(false, std::sync::atomic::Ordering::Relaxed);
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
    let requests = model.requests.lock().unwrap();
    let in_journal = journal.contains(ACK_TEXT);
    let in_model = requests.iter().any(|request| request.contains(ACK_TEXT));
    assert!(
        !in_journal && !in_model,
        "reviewer acknowledgement leaked text: journal={in_journal}, model={in_model}"
    );
    let followup: Value = serde_json::from_str(&requests[1]).unwrap();
    let tool_result = followup["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == "send-review")
        .expect("model receives the original send result");
    let ack: Value = serde_json::from_str(tool_result["content"].as_str().unwrap()).unwrap();
    assert_eq!(
        ack,
        json!({"task_id":"test-task", "state":"TASK_STATE_WORKING",
            "peer_context_sha256":soulsteads_harness::instructions::sha256_hex(b"a2a-context:v1:stable-context")})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_goal_killed_after_reviewer_observation_does_not_repeat_the_read() {
    use std::sync::atomic::Ordering::Relaxed;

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

    board.hold_read.store(true, Relaxed);
    let mut resuming = goal_cli(dir.path(), &cfg)
        .args([
            "run",
            "--session",
            &session,
            "Recover the recorded reviewer.",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(ACK_TIMEOUT, board.read_entered.notified())
        .await
        .expect("the board check only starts after the terminal reviewer result is recorded");
    let journal = dir
        .path()
        .join(format!("home/agents/tester/sessions/{session}.jsonl"));
    let prefix = std::fs::read_to_string(&journal).unwrap();
    let count_kind = |text: &str, key: &str| {
        text.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|row| row["kind"] == key)
            .count()
    };
    assert_eq!(count_kind(&prefix, "goal_reviewer_observed"), 1);
    assert!(!prefix.contains("Independent peer report."));
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
    assert_eq!(board.reads.load(Relaxed), 1);
    resuming.kill().await.unwrap();
    resuming.wait().await.unwrap();
    board.hold_read.store(false, Relaxed);
    board.release_read.notify_one();

    // A terminal peer result must not substitute for the current review. A
    // stale submission is still unsafe after both process interruptions.
    board.done.store(true, Relaxed);
    board.stale_approval.store(true, Relaxed);
    let (code, output) = resume_goal(dir.path(), &cfg, &session, &[]).await;
    assert_ne!(code, 0, "{output}");
    assert!(output.contains("goal_evidence_unavailable"), "{output}");
    assert_eq!(board.reads.load(Relaxed), 2);

    board.stale_approval.store(false, Relaxed);
    let (code, output) = resume_goal(dir.path(), &cfg, &session, &[]).await;
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("goal_verified"), "{output}");
    assert_eq!(board.reads.load(Relaxed), 3);
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
    assert_eq!(model.requests.lock().unwrap().len(), 2);

    let journal = std::fs::read_to_string(journal).unwrap();
    assert!(journal.starts_with(&prefix));
    assert_eq!(count_kind(&journal, "goal_reviewer_observed"), 1);
    assert_eq!(count_kind(&journal, "goal_reviewer_receipt"), 1);
    assert_eq!(count_kind(&journal, "goal_reviewer_read_reserved"), 1);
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

    let journal = dir
        .path()
        .join("home/agents/tester/sessions")
        .join(format!("{session}.jsonl"));
    let (code, resumed) = resume_goal(dir.path(), &cfg, &session, &[]).await;
    assert_ne!(code, 0);
    assert!(resumed.contains("goal_reviewer_pending"), "{resumed}");
    let before = std::fs::read_to_string(&journal).unwrap();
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
    assert!(pending["reason"]
        .as_str()
        .unwrap()
        .starts_with("goal_reviewer_pending"));
    assert_eq!(pending["disposition_reason"], "reviewer_pending");
    assert_eq!(pending["owner_live"], Value::Null);
    assert_eq!(pending["reviewer"]["state"], "TASK_STATE_WORKING");
    let observed = before
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| {
            row["kind"] == "goal_reviewer_observed"
                && row["attempt_id"] == pending["reviewer"]["attempt_id"]
        })
        .last()
        .unwrap();
    assert_eq!(
        pending["reviewer"]["last_observed_at_ms"],
        observed["ts_ms"]
    );
    let human = cli(dir.path(), &cfg)
        .env_remove("WORKBOARD_REVIEWER_FIXTURE")
        .args(["goal-status", &session, "--human"])
        .output()
        .await
        .unwrap();
    assert!(human.status.success(), "{human:?}");
    let human = String::from_utf8(human.stdout).unwrap();
    assert!(human.contains("Waiting. Stored goal reason: waiting on the A2A reviewer."));
    assert!(human.contains(&format!(
        "TASK_STATE_WORKING at Unix ms {}",
        observed["ts_ms"]
    )));
    assert!(!human.contains("Independent peer report."));
    assert_eq!(std::fs::read_to_string(&journal).unwrap(), before);
    assert_eq!(pending["tools_reserved"], 2);
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
    assert_eq!(board.reads.load(Relaxed), 0);

    use tokio::io::{AsyncBufReadExt, BufReader};
    async fn snapshot(
        rows: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    ) -> String {
        tokio::time::timeout(ACK_TIMEOUT, async {
            let mut lines = Vec::new();
            for _ in 0..6 {
                lines.push(rows.next_line().await.unwrap().expect("watch ended early"));
            }
            lines.join("\n")
        })
        .await
        .expect("watch did not publish the next snapshot")
    }

    let mut watch = cli(dir.path(), &cfg)
        .args(["goal-status", &session, "--human", "--watch-secs", "10"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut watch_rows = BufReader::new(watch.stdout.take().unwrap()).lines();
    let working = format!("TASK_STATE_WORKING at Unix ms {}", observed["ts_ms"]);
    let max_tools = pending["max_tools"].as_u64().unwrap();
    let initial = snapshot(&mut watch_rows).await;
    assert!(initial.contains(&working), "{initial}");
    assert!(
        initial.contains(&format!(", {} tool calls.", max_tools - 2)),
        "{initial}"
    );

    // The reservation consumes one tool call before the observation is
    // recorded. Wait for this distinct snapshot so polling cannot race
    // across the two appends or mistake it for the completed review.
    use soulsteads_harness::journal::Record;
    let store = soulsteads_harness::journal::SessionStore::new(&dir.path().join("home"), "tester");
    {
        let lock = store.lock(&session).unwrap();
        let (mut writer, _) = store.open_for_run(&session, &lock).unwrap();
        writer
            .append(&Record::GoalReviewerReadReserved { ordinal: 3 })
            .unwrap();
    }
    let reserved = snapshot(&mut watch_rows).await;
    assert!(reserved.contains(&working), "{reserved}");
    assert!(
        reserved.contains(&format!(", {} tool calls.", max_tools - 3)),
        "{reserved}"
    );

    // Now record completion without changing the stored goal reason.
    {
        let lock = store.lock(&session).unwrap();
        let (mut writer, _) = store.open_for_run(&session, &lock).unwrap();
        writer
            .append(&Record::GoalReviewerObserved {
                attempt_id: pending["reviewer"]["attempt_id"].as_str().unwrap().into(),
                state: "TASK_STATE_COMPLETED".into(),
            })
            .unwrap();
    }
    let before = std::fs::read_to_string(&journal).unwrap();
    let completed_ms =
        serde_json::from_str::<Value>(before.lines().last().unwrap()).unwrap()["ts_ms"].clone();
    let changed = snapshot(&mut watch_rows).await;
    assert!(
        changed.contains(&format!("TASK_STATE_COMPLETED at Unix ms {completed_ms}")),
        "{changed}"
    );
    assert!(
        changed.contains("Waiting. Stored goal reason: waiting on the A2A reviewer."),
        "{changed}"
    );
    let projected = goal_cli(dir.path(), &cfg)
        .args(["goal-status", &session])
        .output()
        .await
        .unwrap();
    assert!(projected.status.success(), "{projected:?}");
    let projected: Value = serde_json::from_slice(&projected.stdout).unwrap();
    assert_eq!(projected["disposition"], pending["disposition"]);
    assert_eq!(
        projected["disposition_reason"],
        pending["disposition_reason"]
    );
    assert_eq!(
        projected["last_readback_at_ms"],
        pending["last_readback_at_ms"]
    );
    assert_eq!(
        projected["reviewer"]["attempt_id"],
        pending["reviewer"]["attempt_id"]
    );
    assert_eq!(projected["reviewer"]["state"], "TASK_STATE_COMPLETED");
    assert_eq!(projected["reviewer"]["last_observed_at_ms"], completed_ms);
    let after = cli(dir.path(), &cfg)
        .args(["goal-status", &session, "--human"])
        .output()
        .await
        .unwrap();
    assert!(after.status.success(), "{after:?}");
    let after = String::from_utf8(after.stdout).unwrap();
    assert!(
        after.contains("Waiting. Stored goal reason: waiting on the A2A reviewer."),
        "{after}"
    );
    assert!(after.contains(&format!("Last exact A2A reviewer observation (not Workboard approval): TASK_STATE_COMPLETED at Unix ms {completed_ms}.")), "{after}");
    assert!(!after.contains("Independent peer report."));
    assert_eq!(std::fs::read_to_string(&journal).unwrap(), before);
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
    assert_eq!(board.reads.load(Relaxed), 0);

    let wrong = uuid::Uuid::new_v4().to_string();
    let refused = goal_cli(dir.path(), &cfg)
        .args(["cancel-goal", &session, &wrong])
        .output()
        .await
        .unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    assert_eq!(std::fs::read_to_string(&journal).unwrap(), before);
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
    let cancelled_journal = std::fs::read_to_string(&journal).unwrap();
    let repeated = goal_cli(dir.path(), &cfg)
        .args(["cancel-goal", &session, goal])
        .output()
        .await
        .unwrap();
    assert!(repeated.status.success(), "{repeated:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&repeated.stdout).unwrap(),
        cancelled
    );
    assert_eq!(
        std::fs::read_to_string(&journal).unwrap(),
        cancelled_journal
    );
    assert!(watch.wait().await.unwrap().success());
    let cancelled_status = cli(dir.path(), &cfg)
        .args(["goal-status", &session, "--human"])
        .output()
        .await
        .unwrap();
    assert!(cancelled_status.status.success(), "{cancelled_status:?}");
    assert!(String::from_utf8_lossy(&cancelled_status.stdout).contains("already cancelled"));

    peer.keep_working.store(false, Relaxed);
    board.done.store(true, Relaxed);
    let (code, resumed) = resume_goal(dir.path(), &cfg, &session, &[]).await;
    assert_eq!(code, 4, "{resumed}");
    assert!(resumed.contains("goal_cancelled"), "{resumed}");
    assert_eq!(
        std::fs::read_to_string(&journal).unwrap(),
        cancelled_journal
    );
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
    assert_eq!(board.reads.load(Relaxed), 0);
    assert_eq!(model.requests.lock().unwrap().len(), 2);
}

async fn review_cli(dir: &Path, cfg: &Path, args: &[&str], code: i32) -> Value {
    let out = cli(dir, cfg)
        .env("TOKIO_WORKER_THREADS", "2")
        .arg("a2a")
        .args(args)
        .output()
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{args:?}: {out:?}");
    let response = String::from_utf8(out.stdout).unwrap();
    assert!(!response.contains(TOKEN) && !response.contains("stable-context"));
    serde_json::from_str(&response).unwrap()
}

async fn continue_cli(dir: &Path, cfg: &Path, session: &str, task: &str) {
    let out = cli(dir, cfg)
        .env("TOKIO_WORKER_THREADS", "2")
        .args(["run", "--session", session, task])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

async fn check_fresh_review_fork(dir: &Path, cfg: &Path, parent: &str, child: &str) {
    let sessions = dir.join("home/agents/tester/sessions");
    let original = sessions.join(format!("{parent}.jsonl"));
    let fork = sessions.join(format!("{child}.jsonl"));
    let marker = original.with_extension("lock");
    let snapshot = || [&original, &marker, &fork].map(|path| std::fs::read(path).unwrap());
    let before = snapshot();
    assert!(!fork.with_extension("lock").exists());
    let pin = "1".repeat(64);
    for args in [
        &["join-review", child][..],
        &["join-review", child, "--apply", &pin][..],
    ] {
        let refused = review_cli(dir, cfg, args, 2).await;
        assert_eq!(refused["code"], "session_invalid");
        let message = refused["message"].as_str().unwrap();
        assert!(
            message.contains("working fork") && message.contains("turn"),
            "{message}"
        );
        assert_eq!(snapshot(), before);
        assert!(!fork.with_extension("lock").exists());
    }
    let missing = uuid::Uuid::new_v4().to_string();
    let unknown = review_cli(dir, cfg, &["join-review", &missing], 2).await;
    assert_eq!(unknown["code"], "session_not_found");
    assert!(!sessions.join(format!("{missing}.lock")).exists());
    assert!(!sessions.join(format!("{missing}.jsonl")).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_review_keeps_working_then_resumes_and_joins_once() {
    use std::sync::atomic::Ordering::Relaxed;
    let dir = tempfile::tempdir().unwrap();
    let peer = peer(false).await;
    peer.keep_working.store(true, Relaxed);
    let mut schedule = model_schedule();
    for text in [
        "Parallel work finished",
        "Review considered",
        "Updated branch result",
        "Combined decision",
    ] {
        schedule.push(ok(text_body(text)));
    }
    let model = start(schedule).await;
    let d = dir.path();
    let cfg = config(d, &model, peer.address, &["a2a_send", "a2a_get_task"], "");
    let (mut process, parent) = coordinator(d, &cfg).await;
    assert!(process.wait().await.unwrap().success());
    let sent = receipt(d, &cfg, &parent).await;
    let attempt = sent["attempt_id"].as_str().unwrap();
    let fork = review_cli(d, &cfg, &["fork-review", &parent, attempt], 0).await;
    let child = fork["session_id"].as_str().unwrap();
    assert_ne!(child, parent);
    assert_eq!(fork["parent_session_id"], parent);
    assert_eq!(fork["task_id"], "test-task");
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage"]);
    check_fresh_review_fork(d, &cfg, &parent, child).await;
    let pending = review_cli(d, &cfg, &["receive-review", &parent, attempt], 6).await;
    assert_eq!(pending["state"], "TASK_STATE_WORKING");
    assert!(pending.get("untrusted_peer_text").is_none());
    // Work runs while the peer is still working. A fork inherits no receipt.
    continue_cli(d, &cfg, child, "Prepare the docs independently").await;
    assert!(receipt(d, &cfg, child).await.is_null());
    review_cli(d, &cfg, &["join-review", child], 2).await;
    peer.change_context.store(true, Relaxed);
    peer.keep_working.store(false, Relaxed);
    review_cli(d, &cfg, &["receive-review", &parent, attempt], 2).await;
    peer.change_context.store(false, Relaxed);
    let received = review_cli(
        d,
        &cfg,
        &["receive-review", &parent, attempt, "--wait", "3"],
        0,
    )
    .await;
    assert_eq!(received["untrusted_peer_text"], "Independent peer report.");
    assert_eq!(received["recorded"], true);
    assert_eq!(
        review_cli(d, &cfg, &["receive-review", &parent, attempt], 0).await["already_recorded"],
        true
    );
    continue_cli(d, &cfg, &parent, "Use this review to reconsider the patch").await;
    let preview = review_cli(d, &cfg, &["join-review", child], 0).await;
    assert_eq!(preview["parent_result"], "Review considered");
    assert_eq!(preview["fork_result"], "Parallel work finished");
    assert_eq!(preview["untrusted_peer_text"], "Independent peer report.");
    assert_eq!(preview["applied"], false);
    let pin = preview["join_sha256"].as_str().unwrap();
    continue_cli(d, &cfg, child, "Check the latest documentation too").await;
    review_cli(d, &cfg, &["join-review", child, "--apply", pin], 2).await;
    let latest = review_cli(d, &cfg, &["join-review", child], 0).await;
    assert_ne!(preview["join_sha256"], latest["join_sha256"]);
    let pin = latest["join_sha256"].as_str().unwrap();
    let join = review_cli(d, &cfg, &["join-review", child, "--apply", pin], 0).await;
    assert_eq!(join["applied"], true);
    assert_eq!(join["tools_replayed"], false);
    assert_eq!(
        review_cli(d, &cfg, &["join-review", child, "--apply", pin], 0).await["already_applied"],
        true
    );
    continue_cli(d, &cfg, &parent, "Combine both results").await;
    assert_eq!(
        *peer.seen.lock().unwrap(),
        ["SendMessage", "GetTask", "GetTask", "GetTask"]
    );
    let reqs = model.requests.lock().unwrap();
    assert_eq!(reqs.len(), 6);
    assert!(!reqs[2].contains("Independent peer report."));
    assert!(reqs[3].contains("Independent peer report."));
    assert!(!reqs[3].contains("Parallel work finished"));
    assert!(!reqs[4].contains("Review considered"));
    assert!(reqs[5].contains("Review considered"));
    assert_eq!(reqs[5].matches("Updated branch result").count(), 1);
    assert_eq!(reqs[5].matches("Independent peer report.").count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_review_refuses_unbound_or_changed_peers_before_network() {
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    let peer1 = peer(false).await;
    let peer2 = peer(false).await;
    let model = start(model_schedule()).await;
    let tools = ["a2a_send", "a2a_get_task"];
    let cfg = config(d, &model, peer1.address, &tools, "");
    let (mut process, parent) = coordinator(d, &cfg).await;
    assert!(process.wait().await.unwrap().success());
    let sent = receipt(d, &cfg, &parent).await;
    let attempt = sent["attempt_id"].as_str().unwrap();
    review_cli(d, &cfg, &["fork-review", &parent, "bad-attempt"], 2).await;
    let changed = config(d, &model, peer2.address, &tools, "");
    review_cli(d, &changed, &["fork-review", &parent, attempt], 2).await;
    review_cli(d, &changed, &["receive-review", &parent, attempt], 2).await;
    let revoked = config(d, &model, peer1.address, &["a2a_send"], "");
    review_cli(d, &revoked, &["fork-review", &parent, attempt], 2).await;
    assert_eq!(*peer1.seen.lock().unwrap(), ["SendMessage"]);
    assert!(peer2.seen.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_review_normalizes_overlaps_without_replaying_writes() {
    let tmp = tempfile::tempdir().unwrap();
    // Absolute tool paths must use the granted root, including on macOS
    // where the temporary directory may start with the /var alias.
    let root = tmp.path().canonicalize().unwrap();
    let d = root.as_path();
    let peer = peer(false).await;
    let mut schedule = model_schedule();
    let path = d.join("ws/docs/plan.txt");
    let edit = json!({"path":path,"old_string":"draft","new_string":"reviewed"}).to_string();
    schedule.extend([
        ok(calls_body(&[(
            "draft",
            "write_file",
            r#"{"path":"./docs//./plan.txt","content":"draft"}"#,
        )])),
        ok(text_body("Fork drafted the plan.")),
        ok(calls_body(&[("change", "edit_file", &edit)])),
        ok(text_body("Original refined the plan.")),
        ok(text_body("More work since joining.")),
    ]);
    let model = start(schedule).await;
    let cfg = config(
        d,
        &model,
        peer.address,
        &["a2a_send", "a2a_get_task", "write_file", "edit_file"],
        "",
    );
    std::fs::create_dir(path.parent().unwrap()).unwrap();
    let (mut process, parent) = coordinator(d, &cfg).await;
    assert!(process.wait().await.unwrap().success());
    let sent = receipt(d, &cfg, &parent).await;
    let attempt = sent["attempt_id"].as_str().unwrap();
    let fork = review_cli(d, &cfg, &["fork-review", &parent, attempt], 0).await;
    let child = fork["session_id"].as_str().unwrap();
    continue_cli(d, &cfg, child, "Draft the plan").await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "draft");
    review_cli(d, &cfg, &["receive-review", &parent, attempt], 0).await;
    continue_cli(d, &cfg, &parent, "Update the plan after review").await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "reviewed");
    let view = review_cli(d, &cfg, &["join-review", child], 0).await;
    assert_eq!(view["overlapping_paths"], json!(["docs/plan.txt"]));
    assert_eq!(view["untracked_effects"], false);
    let pin = view["join_sha256"].as_str().unwrap();
    let journal = d.join(format!("home/agents/tester/sessions/{parent}.jsonl"));
    let initial = std::fs::read(&journal).unwrap();
    review_cli(d, &cfg, &["join-review", child, "--apply", pin], 2).await;
    assert_eq!(std::fs::read(&journal).unwrap(), initial);
    review_cli(
        d,
        &cfg,
        &["join-review", child, "--apply", pin, "--accept-overlap"],
        0,
    )
    .await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "reviewed");
    let joined = std::fs::read(&journal).unwrap();
    continue_cli(d, &cfg, child, "Continue after the join").await;
    review_cli(d, &cfg, &["join-review", child, "--apply", pin], 2).await;
    let advanced = review_cli(d, &cfg, &["join-review", child], 0).await;
    assert_eq!(advanced["unjoined_work"], true);
    assert_eq!(advanced["applied"], false);
    assert_eq!(std::fs::read(&journal).unwrap(), joined);
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_review_refuses_corrupt_history_or_a_fork_after_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let peer = peer(false).await;
    let mut schedule = model_schedule();
    schedule.extend([
        ok(text_body("Independent work")),
        ok(text_body("Review processed")),
    ]);
    let model = start(schedule).await;
    let cfg = config(d, &model, peer.address, &["a2a_send", "a2a_get_task"], "");
    let (mut process, parent) = coordinator(d, &cfg).await;
    assert!(process.wait().await.unwrap().success());
    let sent = receipt(d, &cfg, &parent).await;
    let attempt = sent["attempt_id"].as_str().unwrap();
    let fork = review_cli(d, &cfg, &["fork-review", &parent, attempt], 0).await;
    let child = fork["session_id"].as_str().unwrap();
    continue_cli(d, &cfg, child, "Work independently").await;
    let home = d.join("home");
    let journal = home.join(format!("agents/tester/sessions/{parent}.jsonl"));
    let before = std::fs::read_to_string(&journal).unwrap();
    review_cli(d, &cfg, &["receive-review", &parent, attempt], 0).await;
    let after = std::fs::read_to_string(&journal).unwrap();
    let received = after.strip_prefix(&before).unwrap();
    continue_cli(d, &cfg, &parent, "Evaluate the review").await;
    // Even a complete result cannot be joined without holding the fork lock.
    let marker = home.join(format!("agents/tester/sessions/{child}.lock"));
    let saved = marker.with_extension("saved");
    let writer = std::fs::File::open(&marker).unwrap();
    writer.try_lock().unwrap();
    let busy = review_cli(d, &cfg, &["join-review", child], 2).await;
    assert_eq!(busy["code"], "session_locked");
    drop(writer);
    std::fs::rename(&marker, &saved).unwrap();
    let missing = review_cli(d, &cfg, &["join-review", child], 3).await;
    assert_eq!(missing["code"], "io_error");
    assert!(!marker.exists());
    std::fs::rename(&saved, &marker).unwrap();
    let preview = review_cli(d, &cfg, &["join-review", child], 0).await;
    review_cli(
        d,
        &cfg,
        &[
            "join-review",
            child,
            "--apply",
            preview["join_sha256"].as_str().unwrap(),
        ],
        0,
    )
    .await;
    let joined = std::fs::read_to_string(&journal).unwrap();
    let joined_event = joined.lines().last().unwrap();
    let changed_join = |field: &str, changed: Value| {
        let mut event: Value = serde_json::from_str(joined_event).unwrap();
        event["event"][field] = changed;
        joined.replace(joined_event, &event.to_string())
    };
    let mut wrong: Value = serde_json::from_str(received).unwrap();
    wrong["event"]["review"]["receipt_sha256"] = json!("0".repeat(64));
    let invalid = [
        after.replace("\"Independent peer report.\"", "null"),
        after.replace("\"Independent peer report.\"", "\"  \""),
        format!("{received}{before}"),
        format!("{after}{received}"),
        format!("{before}{joined_event}\n"),
        format!("{joined}{joined_event}\n"),
        format!("{after}{joined_event}\n"),
        changed_join("fork_result", json!("Unrelated answer")),
        changed_join("overlapping_paths", json!(["changed.txt"])),
        changed_join("untracked_effects", json!(true)),
        changed_join("join_sha256", json!("1".repeat(64))),
        changed_join("fork_sha256", json!("2".repeat(64))),
        joined.replace("Review processed", "A different review"),
        format!("{before}{wrong}\n"),
        after.replace("\"decision\":\"allow\"", "\"decision\":\"deny\""),
        format!("{}\n{received}", before.lines().next().unwrap()),
    ];
    let inspect = || soulsteads_harness::journal::read_state(&home, &journal);
    assert!(inspect().is_ok());
    for (i, bytes) in invalid.into_iter().enumerate() {
        std::fs::write(&journal, bytes).unwrap();
        assert!(inspect().is_err(), "accepted corrupt review history {i}");
    }
    std::fs::write(&journal, after).unwrap();
    review_cli(d, &cfg, &["fork-review", &parent, attempt], 2).await;
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_review_runs_fork_while_read_waits_then_continues_original() {
    use std::sync::atomic::Ordering::Relaxed;
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    let peer = peer(false).await;
    peer.pause_get_task.store(true, Relaxed);
    let mut schedule = model_schedule();
    schedule.extend([
        ok(text_body("Parallel response")),
        ok(text_body("Original response")),
    ]);
    let model = start(schedule).await;
    let cfg = config(d, &model, peer.address, &["a2a_send", "a2a_get_task"], "");
    let (mut sender, parent) = coordinator(d, &cfg).await;
    assert!(sender.wait().await.unwrap().success());
    let sent = receipt(d, &cfg, &parent).await;
    let attempt = sent["attempt_id"].as_str().unwrap();
    let args = [
        "parallel-review",
        &parent,
        attempt,
        "--work",
        "Do background work",
        "--on-review",
        "Evaluate independently",
        "--wait",
        "10",
    ];
    let mut cmd = cli(d, &cfg);
    let mut running = cmd
        .arg("a2a")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(running.stdout.take().unwrap()).lines();
    let first = tokio::time::timeout(ACK_TIMEOUT, lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let info: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(info["kind"], "parallel_review_fork");
    let child = info["session_id"].as_str().unwrap();
    assert_ne!(parent, child);
    tokio::time::timeout(ACK_TIMEOUT, peer.get_task_entered.notified())
        .await
        .unwrap();
    let done = tokio::time::timeout(ACK_TIMEOUT, lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let progress: Value = serde_json::from_str(&done).unwrap();
    assert_eq!(progress["session_id"], child);
    assert_eq!(progress["status"], "completed");
    assert_eq!(model.requests.lock().unwrap().len(), 3);
    peer.release_get_task.notify_one();
    let mut reports = Vec::new();
    while let Some(line) = lines.next_line().await.unwrap() {
        assert!(!line.contains(TOKEN) && !line.contains("stable-context"));
        reports.push(serde_json::from_str::<Value>(&line).unwrap());
    }
    assert!(running.wait().await.unwrap().success(), "{reports:?}");
    let preview = reports.last().unwrap();
    assert_eq!(preview["parent_result"], "Original response");
    assert_eq!(preview["fork_result"], "Parallel response");
    assert_eq!(preview["applied"], false);
    assert_eq!(
        &review_cli(d, &cfg, &["join-review", child], 0).await,
        preview
    );
    // A second invocation cannot repeat either model turn for a delivered review.
    review_cli(d, &cfg, &args, 2).await;
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[2].contains("Do background work"));
    assert!(!requests[2].contains("Independent peer report."));
    assert!(requests[3].contains("Independent peer report."));
    assert!(requests[3].contains("Evaluate independently"));
    assert!(!requests[3].contains("Do background work"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_review_timeout_keeps_work_and_does_not_consume_review() {
    use std::sync::atomic::Ordering::Relaxed;
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    let peer = peer(false).await;
    peer.keep_working.store(true, Relaxed);
    let mut schedule = model_schedule();
    schedule.extend([
        ok(text_body("Saved result")),
        ok(text_body("Recovery considered")),
    ]);
    let model = start(schedule).await;
    let cfg = config(d, &model, peer.address, &["a2a_send", "a2a_get_task"], "");
    let (mut sender, parent) = coordinator(d, &cfg).await;
    assert!(sender.wait().await.unwrap().success());
    let sent = receipt(d, &cfg, &parent).await;
    let attempt = sent["attempt_id"].as_str().unwrap();
    let parent_path = d.join(format!("home/agents/tester/sessions/{parent}.jsonl"));
    let before = std::fs::read(&parent_path).unwrap();
    let result = cli(d, &cfg)
        .args([
            "a2a",
            "parallel-review",
            &parent,
            attempt,
            "--work",
            "Work ahead",
            "--on-review",
            "Use input",
            "--wait",
            "1",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(result.status.code(), Some(6), "{result:?}");
    let events: Vec<Value> = String::from_utf8(result.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let child = events[0]["session_id"].as_str().unwrap();
    assert!(events
        .iter()
        .any(|v| v["state"] == "TASK_STATE_WORKING" && v["recorded"] == false));
    assert_eq!(std::fs::read(&parent_path).unwrap(), before);
    assert_eq!(model.requests.lock().unwrap().len(), 3);
    peer.keep_working.store(false, Relaxed);
    review_cli(d, &cfg, &["receive-review", &parent, attempt], 0).await;
    continue_cli(d, &cfg, &parent, "Act on it").await;
    assert_eq!(
        review_cli(d, &cfg, &["join-review", child], 0).await["fork_result"],
        "Saved result"
    );
    assert_eq!(
        peer.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.as_str() == "SendMessage")
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_review_requires_a_report_before_recording_or_continuing() {
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    let peer = peer(false).await;
    let mut schedule = model_schedule();
    schedule.extend([
        ok(text_body("Saved work")),
        ok(text_body("Unexpected continuation")),
    ]);
    let model = start(schedule).await;
    let cfg = config(d, &model, peer.address, &["a2a_send", "a2a_get_task"], "");
    let original = std::fs::read_to_string(&cfg).unwrap();
    let set_budget = |n| {
        std::fs::write(
            &cfg,
            original.replace("[limits]", &format!("[limits]\ntool_output_max_bytes={n}")),
        )
        .unwrap()
    };
    set_budget(256);
    let (mut sender, parent) = coordinator(d, &cfg).await;
    assert!(sender.wait().await.unwrap().success());
    let sent = receipt(d, &cfg, &parent).await;
    let attempt = sent["attempt_id"].as_str().unwrap();
    let journal = d.join(format!("home/agents/tester/sessions/{parent}.jsonl"));
    let original = std::fs::read(&journal).unwrap();
    let review = "Release on hold. ".repeat(48);
    *peer.report.lock().unwrap() = Some(review.clone());
    let result = cli(d, &cfg)
        .args([
            "a2a",
            "parallel-review",
            &parent,
            attempt,
            "--work",
            "Keep working",
            "--on-review",
            "Assess the report",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(result.status.code(), Some(2), "{result:?}");
    assert!(String::from_utf8_lossy(&result.stdout).contains("tool_output_max_bytes"));
    assert_eq!(std::fs::read(&journal).unwrap(), original);
    set_budget(4096);
    for text in [None, Some("   \n ".into())] {
        *peer.report.lock().unwrap() = text;
        review_cli(d, &cfg, &["receive-review", &parent, attempt], 2).await;
        assert_eq!(std::fs::read(&journal).unwrap(), original);
    }
    *peer.report.lock().unwrap() = Some(review.clone());
    let recovered = review_cli(d, &cfg, &["receive-review", &parent, attempt], 0).await;
    assert_eq!(recovered["untrusted_peer_text"], review);
    assert_eq!(recovered["already_recorded"], false);
    assert_eq!(model.requests.lock().unwrap().len(), 3);
    assert_eq!(
        *peer.seen.lock().unwrap(),
        ["SendMessage", "GetTask", "GetTask", "GetTask", "GetTask"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_review_refuses_partial_answers_from_either_session() {
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    let peer = peer(false).await;
    let mut schedule = model_schedule();
    let mut cut: Value = serde_json::from_str(&text_body("The reason is that")).unwrap();
    cut["choices"][0]["finish_reason"] = json!("length");
    schedule.extend([
        ok(cut.to_string()),
        ok(text_body("Completed review")),
        ok(text_body("Complete fork")),
        ok(cut.to_string()),
        ok(text_body("Final parent")),
    ]);
    let model = start(schedule).await;
    let cfg = config(d, &model, peer.address, &["a2a_send", "a2a_get_task"], "");
    let (mut sender, parent) = coordinator(d, &cfg).await;
    assert!(sender.wait().await.unwrap().success());
    let sent = receipt(d, &cfg, &parent).await;
    let attempt = sent["attempt_id"].as_str().unwrap();
    let fork = review_cli(d, &cfg, &["fork-review", &parent, attempt], 0).await;
    let child = fork["session_id"].as_str().unwrap();
    continue_cli(d, &cfg, child, "Describe the entire change").await;
    review_cli(d, &cfg, &["receive-review", &parent, attempt], 0).await;
    continue_cli(d, &cfg, &parent, "Inspect the review").await;
    let refused = review_cli(d, &cfg, &["join-review", child], 2).await;
    assert!(refused.to_string().contains("shorter"));
    continue_cli(d, &cfg, child, "Summarize briefly").await;
    let preview = review_cli(d, &cfg, &["join-review", child], 0).await;
    let digest = preview["join_sha256"].as_str().unwrap();
    continue_cli(d, &cfg, &parent, "Give a long explanation").await;
    review_cli(d, &cfg, &["join-review", child, "--apply", digest], 2).await;
    review_cli(d, &cfg, &["join-review", child], 2).await;
    continue_cli(d, &cfg, &parent, "Give a brief answer").await;
    let final_view = review_cli(d, &cfg, &["join-review", child], 0).await;
    assert_eq!(final_view["fork_result"], "Complete fork");
    assert_eq!(final_view["parent_result"], "Final parent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_review_declines_an_explicitly_clipped_peer_report() {
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    let peer = peer(false).await;
    let model = start(model_schedule()).await;
    let cfg = config(d, &model, peer.address, &["a2a_send", "a2a_get_task"], "");
    let (mut sender, parent) = coordinator(d, &cfg).await;
    assert!(sender.wait().await.unwrap().success());
    let sent = receipt(d, &cfg, &parent).await;
    let attempt = sent["attempt_id"].as_str().unwrap();
    peer.clipped
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let journal = d.join(format!("home/agents/tester/sessions/{parent}.jsonl"));
    let original = std::fs::read(&journal).unwrap();
    let refusal = review_cli(d, &cfg, &["receive-review", &parent, attempt], 2).await;
    assert!(refusal.to_string().contains("truncated"));
    assert_eq!(std::fs::read(&journal).unwrap(), original);
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
}

#[tokio::test]
async fn parallel_review_example_loads_with_the_documented_workspace() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("coordinator-work");
    std::fs::create_dir(&work).unwrap();
    let config = root.path().join("parallel.toml");
    std::fs::write(
        &config,
        include_str!("../examples/a2a-review/parallel.toml"),
    )
    .unwrap();
    let model = start(vec![ok(text_body("Ready."))]).await;
    let result = cli(root.path(), &config)
        .current_dir(root.path())
        .env("COORDINATOR_MODEL_URL", &model.url)
        .env("REVIEWER_A2A_TOKEN", TOKEN)
        .args(["run", "Prepare for an independent review."])
        .output()
        .await
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(model.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_review_fork_needs_a_fresh_preview_after_another_join() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let peer = peer(false).await;
    let mut schedule = model_schedule();
    for text in ["Docs ready", "Tests ready", "Review assessed", "Combined"] {
        schedule.push(ok(text_body(text)));
    }
    let model = start(schedule).await;
    let cfg = config(d, &model, peer.address, &["a2a_send", "a2a_get_task"], "");
    let (mut process, parent) = coordinator(d, &cfg).await;
    assert!(process.wait().await.unwrap().success());
    let sent = receipt(d, &cfg, &parent).await;
    let attempt = sent["attempt_id"].as_str().unwrap();
    let mut children = Vec::new();
    for task in ["Write docs", "Prepare tests"] {
        let fork = review_cli(d, &cfg, &["fork-review", &parent, attempt], 0).await;
        let id = fork["session_id"].as_str().unwrap();
        continue_cli(d, &cfg, id, task).await;
        children.push(id.to_owned());
    }
    review_cli(d, &cfg, &["receive-review", &parent, attempt], 0).await;
    continue_cli(d, &cfg, &parent, "Assess the review").await;
    let old = review_cli(d, &cfg, &["join-review", &children[1]], 0).await;
    for (index, child) in children.iter().enumerate() {
        if index == 1 {
            let stale = old["join_sha256"].as_str().unwrap();
            review_cli(d, &cfg, &["join-review", child, "--apply", stale], 2).await;
        }
        let view = review_cli(d, &cfg, &["join-review", child], 0).await;
        let pin = view["join_sha256"].as_str().unwrap();
        review_cli(d, &cfg, &["join-review", child, "--apply", pin], 0).await;
    }
    continue_cli(d, &cfg, &parent, "Combine all results").await;
    let requests = model.requests.lock().unwrap();
    for answer in ["Docs ready", "Tests ready", "Independent peer report."] {
        assert_eq!(requests.last().unwrap().matches(answer).count(), 1);
    }
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_distinguishes_recorded_and_refreshed_claims_without_replaying_or_disclosing() {
    let dir = tempfile::tempdir().unwrap();
    let peer = peer(false).await;
    let model = start(model_schedule()).await;
    let cfg = config(
        dir.path(),
        &model,
        peer.address,
        &["a2a_send", "a2a_get_task"],
        "",
    );
    let (mut child, session) = coordinator(dir.path(), &cfg).await;
    assert!(child.wait().await.unwrap().success());
    let journal = dir
        .path()
        .join(format!("home/agents/tester/sessions/{session}.jsonl"));
    let before = std::fs::read(&journal).unwrap();
    let report = || {
        let mut command = cli(dir.path(), &cfg);
        command.args(["agents", &session, "--json"]);
        command
    };
    let parse = |output: std::process::Output| {
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        for private in [
            TOKEN,
            "RECOVERY_PEER_TOKEN",
            "127.0.0.1",
            "Review the local fixture",
            ACK_TEXT,
            "Independent peer report.",
        ] {
            assert!(!text.contains(private));
        }
        serde_json::from_str::<Value>(&text).unwrap()
    };
    let offline = parse(
        report()
            .env_remove("RECOVERY_PEER_TOKEN")
            .output()
            .await
            .unwrap(),
    );
    assert_eq!(offline["version"], 1);
    let handoff = &offline["entries"][0];
    assert_eq!(handoff["kind"], "handoff");
    assert_eq!(handoff["state"], "TASK_STATE_WORKING");
    assert!(handoff["refreshed_state"].is_null());
    let attempt = handoff["attempt_id"].as_str().unwrap();
    assert!(!report()
        .args(["--refresh", "test-task"])
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage"]);
    let loaded = soulsteads_harness::config::Config::load(&cfg).unwrap();
    // Match the canonical project identity of the real report and journal.
    // Temporary directory spellings can differ on macOS.
    let project = soulsteads_harness::permitted_workspace(
        &loaded,
        loaded.config.grants.workspace.as_deref().unwrap(),
    )
    .unwrap();
    let stale = soulsteads_harness::a2a::ReceiptPin {
        project: Some(project.as_path()),
        peer: "reviewer",
        task_id: "different-task",
        run_id: handoff["run_id"].as_str().unwrap(),
        receipt_offset: handoff["result"]["record_offset"].as_u64().unwrap() as usize,
        receipt_sha256: handoff["result"]["record_sha256"].as_str().unwrap(),
    };
    let err = soulsteads_harness::a2a::reconcile_selected_task(
        &loaded.config,
        &dir.path().join("home"),
        &session,
        attempt,
        Some(stale),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("receipt changed"), "{err}");
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage"]);
    peer.clipped
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let checked = parse(
        report()
            .args(["--refresh", attempt])
            .output()
            .await
            .unwrap(),
    );
    assert_eq!(checked["entries"][0]["peer_reported_truncated"], true);
    assert_eq!(checked["entries"][0]["state"], "TASK_STATE_WORKING");
    assert_eq!(
        checked["entries"][0]["refreshed_state"],
        "TASK_STATE_COMPLETED"
    );
    assert_eq!(checked["entries"][1]["run_id"], handoff["run_id"]);
    assert_eq!(parse(report().output().await.unwrap()), offline);
    config(dir.path(), &model, peer.address, &["a2a_send"], "");
    assert!(!report()
        .args(["--refresh", attempt])
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert_eq!(*peer.seen.lock().unwrap(), ["SendMessage", "GetTask"]);
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    assert_eq!(std::fs::read(journal).unwrap(), before);
}
