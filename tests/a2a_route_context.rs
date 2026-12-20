//! Installed-CLI qualification of exact peer task readback across processes.
mod common;

use axum::{body::Bytes, routing::post, Router};
use common::*;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tokio::process::Command;

#[tokio::test(flavor = "multi_thread")]
async fn resumed_task_reads_require_the_original_peer_context() {
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let current_context_changed = Arc::new(AtomicBool::new(false));
    let peer_calls = Arc::new(Mutex::new(Vec::new()));
    let server = {
        let changed = current_context_changed.clone();
        let log = peer_calls.clone();
        let app = Router::new().route(
            "/a2a",
            post(move |body: Bytes| {
                let changed = changed.clone();
                let log = log.clone();
                async move {
                    let call: Value = serde_json::from_slice(&body).unwrap();
                    let method = call["method"].as_str().unwrap();
                    log.lock().unwrap().push(method.to_owned());
                    let value = match method {
                        "SendMessage" => json!({"task":{
                            "id":"review-task","contextId":"original-context",
                            "status":{"state":"TASK_STATE_WORKING"},
                        }}),
                        "GetTask" => {
                            assert_eq!(call["params"]["id"], "review-task");
                            let (context, text) = if changed.load(Ordering::SeqCst) {
                                ("different-context", "Unrelated fixture report.")
                            } else {
                                ("original-context", "Original fixture report.")
                            };
                            json!({"id":"review-task","contextId":context,
                                "status":{"state":"TASK_STATE_COMPLETED"},
                                "artifacts":[{"artifactId":"report","parts":[{"text":text}]}],
                            })
                        }
                        _ => panic!("unexpected peer operation {method}"),
                    };
                    (
                        [("content-type", "application/json")],
                        json!({"jsonrpc":"2.0","id":call["id"],"result":value}).to_string(),
                    )
                }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() })
    };
    let fake = start(vec![
        ok(calls_body(&[(
            "dispatch",
            "a2a_send",
            r#"{"peer":"reviewer","brief":"Read the isolated fixture.","return_immediately":true}"#,
        )])),
        ok(text_body("Dispatch recorded.")),
        ok(calls_body(&[
            (
                "wrong-get",
                "a2a_get_task",
                r#"{"peer":"reviewer","task_id":"review-task"}"#,
            ),
            (
                "wrong-wait",
                "a2a_wait",
                r#"{"peer":"reviewer","task_id":"review-task","timeout_seconds":2}"#,
            ),
        ])),
        ok(text_body("Readback inspected.")),
        ok(calls_body(&[
            (
                "valid-get",
                "a2a_get_task",
                r#"{"peer":"reviewer","task_id":"review-task"}"#,
            ),
            (
                "valid-wait",
                "a2a_wait",
                r#"{"peer":"reviewer","task_id":"review-task","timeout_seconds":2}"#,
            ),
        ])),
        ok(text_body("Original readback inspected.")),
    ])
    .await;
    let peers = format!(
        "[a2a_peers.reviewer]\naddress='{address}'\ntoken_env='LOCAL_CONTEXT_FIXTURE_KEY'\n"
    );
    let mut setup = Setup::new(dir.path(), &fake.url);
    setup.tools = &["a2a_send", "a2a_get_task", "a2a_wait"];
    setup.extra_toml = &peers;
    let config = setup.config_path();
    let token = uuid::Uuid::new_v4().simple().to_string();
    let invoke = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        cmd.kill_on_drop(true)
            .env("LOCAL_CONTEXT_FIXTURE_KEY", &token)
            .arg("--config")
            .arg(&config)
            .arg("--home")
            .arg(setup.home());
        cmd
    };
    let first = invoke()
        .args(["run", "--approve-ask", "Send one fixture request."])
        .output()
        .await
        .unwrap();
    assert!(first.status.success(), "{first:?}");
    assert_eq!(
        peer_calls.lock().unwrap().as_slice(),
        ["SendMessage"],
        "{first:?}"
    );
    let initial_events = String::from_utf8(first.stdout).unwrap();
    let session = initial_events
        .lines()
        .find_map(|line| {
            serde_json::from_str::<Value>(line).unwrap()["session_id"]
                .as_str()
                .map(str::to_owned)
        })
        .unwrap();

    current_context_changed.store(true, Ordering::SeqCst);
    let wrong = invoke()
        .args(["run", "--session", &session, "Read the original task."])
        .output()
        .await
        .unwrap();
    assert!(wrong.status.success(), "{wrong:?}");
    let rejected = std::fs::read_to_string(setup.session_path(&session)).unwrap();
    assert!(
        !rejected.contains("Unrelated fixture report."),
        "{rejected}"
    );
    for id in ["wrong-get", "wrong-wait"] {
        assert!(
            rejected.lines().any(|line| {
                let row: Value = serde_json::from_str(line).unwrap();
                row["kind"] == "tool_result"
                    && row["call_id"] == id
                    && row["status"] == "error"
                    && row["content"]
                        .as_str()
                        .unwrap()
                        .contains("peer_context_changed")
            }),
            "{id}: no typed mismatch recorded"
        );
    }

    current_context_changed.store(false, Ordering::SeqCst);
    let original = invoke()
        .args([
            "run",
            "--session",
            &session,
            "Read the original task again.",
        ])
        .output()
        .await
        .unwrap();
    assert!(original.status.success(), "{original:?}");
    let whole = std::fs::read_to_string(setup.session_path(&session)).unwrap();
    assert!(whole.starts_with(&rejected));
    assert!(!whole.contains("Unrelated fixture report."));
    for id in ["valid-get", "valid-wait"] {
        assert!(
            whole.lines().any(|line| {
                let row: Value = serde_json::from_str(line).unwrap();
                row["kind"] == "tool_result"
                    && row["call_id"] == id
                    && row["status"] == "ok"
                    && row["content"]
                        .as_str()
                        .unwrap()
                        .contains("Original fixture report.")
            }),
            "{id}: the original task was not recovered"
        );
    }
    assert_eq!(
        peer_calls.lock().unwrap().as_slice(),
        ["SendMessage", "GetTask", "GetTask", "GetTask", "GetTask"]
    );
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 6);
    assert!(requests
        .iter()
        .all(|request| !request.contains("Unrelated fixture report.")));
    assert!(requests[5].contains("Original fixture report."));
    server.abort();
}
