//! Exercise the real Harness CLI against disposable loopback provider and Workboard transports.
mod common;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
    Router,
};
use common::*;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    process::{Output, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    process::Command,
    sync::{oneshot, Notify},
};

struct Board {
    url: String,
    seen: Arc<Mutex<Seen>>,
}
struct Seen {
    expected: VecDeque<(&'static str, StatusCode, Value, Option<&'static str>)>,
    requests: Vec<String>,
    hold_next: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    hold: Option<ReadGate>,
}

#[derive(Clone)]
struct ReadGate {
    key: &'static str,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

async fn board(steps: Vec<(&'static str, StatusCode, Value, Option<&'static str>)>) -> Board {
    let seen = Arc::new(Mutex::new(Seen {
        expected: steps.into(),
        requests: vec![],
        hold_next: None,
        hold: None,
    }));
    let router = Router::new()
        .route("/api/issues/{key}", get(issue))
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Board { url, seen }
}
async fn issue(
    Path(key): Path<String>,
    State(seen): State<Arc<Mutex<Seen>>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    assert_eq!(headers["authorization"], "Bearer wbv_fixture_viewer");
    assert_eq!(headers["cache-control"], "no-cache, no-store");
    let ((expected, status, body, age), next_gate, keyed_gate) = {
        let mut seen = seen.lock().unwrap();
        seen.requests.push(key.clone());
        let read = seen
            .expected
            .pop_front()
            .expect("unexpected Workboard read");
        (
            read,
            seen.hold_next.take(),
            seen.hold.clone().filter(|gate| gate.key == key),
        )
    };
    assert_eq!(key, expected);
    if let Some(gate) = keyed_gate {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
    if let Some((received, release)) = next_gate {
        let _ = received.send(());
        let _ = release.await;
    }
    let mut response = (
        status,
        [("content-type", "application/json")],
        body.to_string(),
    )
        .into_response();
    if let Some(age) = age {
        response.headers_mut().insert("age", age.parse().unwrap());
    }
    response
}

type Read = (&'static str, StatusCode, Value, Option<&'static str>);
fn epic(state: &str, revision: i64) -> Value {
    json!({"key":"DEMO-1","project":"DEMO","kind":"epic","state":state,"created_at":42,"revision":revision,"parent":null,"assignee":"worker","submission":{"id":"report-1","actor":"worker"},"review":{"approved":true,"actor":"reviewer","submission_id":"report-1"}})
}
fn ready_child() -> Value {
    json!({"key":"DEMO-2","project":"DEMO","kind":"story","state":"ready","created_at":43,"revision":2,"parent":"DEMO-1","assignee":"worker"})
}
fn detail(issue: Value, children: Vec<Value>) -> Value {
    json!({"issue":issue,"children":children,"blockers":[]})
}
fn current(data: Value) -> Read {
    ("DEMO-1", StatusCode::OK, detail(data, vec![]), None)
}

async fn run(
    workboard: &Board,
    model: &FakeServer,
    goal_mode: bool,
    required_approval: bool,
    limits: &str,
) -> (i32, Vec<Value>, Vec<Value>) {
    let dir = tempfile::tempdir().unwrap();
    let extra = format!("[goal]\nurl={:?}\nviewer_key_env=\"GOAL_TEST_KEY\"\nproject=\"DEMO\"\nepic=\"DEMO-1\"\ncreated_at=42\nworker=\"worker\"\n", workboard.url);
    let mut s = Setup::new(dir.path(), &model.url);
    s.limits = limits;
    if goal_mode {
        s.extra_toml = &extra;
    }
    if required_approval {
        s.grants_extra = "approval = { read_file = \"ask\" }";
    }
    let file = dir.path().join("agent.toml");
    std::fs::write(&file, s.toml()).unwrap();
    std::fs::write(s.workspace().join("fixture.txt"), "fixture data").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .env("GOAL_TEST_KEY", "wbv_fixture_viewer")
        .args([
            "--config",
            file.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "run",
            "Do the selected work",
        ])
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("wbv_fixture_viewer"));
    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let id = events
        .iter()
        .find_map(|e| e["session_id"].as_str())
        .unwrap_or_else(|| panic!("missing session: {stdout}"));
    let journal = std::fs::read_to_string(s.session_path(id)).unwrap();
    assert!(!journal.contains("wbv_fixture_viewer"));
    let records = journal
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (output.status.code().unwrap(), events, records)
}

fn terminal(events: &[Value]) -> &Value {
    events
        .iter()
        .find(|e| e["type"] == "run_finished")
        .unwrap_or_else(|| panic!("{events:#?}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn normal_and_tool_bearing_replies_keep_their_original_path() {
    let board = board(vec![]).await;
    let model = start(vec![
        ok(calls_body(&[(
            "read",
            "read_file",
            r#"{"path":"fixture.txt"}"#,
        )])),
        ok(text_body("normal answer")),
    ])
    .await;
    let (code, events, records) = run(&board, &model, false, false, "").await;
    assert_eq!(0, code);
    assert_eq!(terminal(&events)["status"], "completed");
    assert!(records.iter().any(|r| r["kind"] == "tool_result"));
    assert!(board.seen.lock().unwrap().requests.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn continues_with_verified_work_and_finishes_only_on_fresh_reviewed_done() {
    let board = board(vec![
        (
            "DEMO-1",
            StatusCode::OK,
            detail(epic("in_progress", 2), vec![ready_child()]),
            None,
        ),
        (
            "DEMO-2",
            StatusCode::OK,
            detail(ready_child(), vec![]),
            None,
        ),
        current(epic("done", 4)),
    ])
    .await;
    let model = start(vec![
        ok(text_body("I claim to be done")),
        ok(text_body("second response")),
    ])
    .await;
    let (code, events, records) = run(&board, &model, true, false, "").await;
    assert_eq!(0, code, "{events:#?}");
    assert_eq!(terminal(&events)["status"], "completed");
    assert!(terminal(&events)["reason"]
        .as_str()
        .unwrap()
        .starts_with("goal_verified_done"));
    let decisions: Vec<_> = records
        .iter()
        .filter(|r| r["kind"] == "goal_decision")
        .collect();
    assert_eq!(decisions[0]["decision"], "continue");
    assert_eq!(decisions[1]["decision"], "finish");
    assert!(model.requests.lock().unwrap()[1].contains("DEMO-2 under epic DEMO-1"));
    assert_eq!(
        board.seen.lock().unwrap().requests,
        ["DEMO-1", "DEMO-2", "DEMO-1"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn newly_actionable_work_still_needs_a_prompt_on_the_manual_baseline() {
    let workboard = board(vec![current(epic("in_review", 2))]).await;
    let model = start(vec![
        ok(text_body("Waiting for review")),
        ok(text_body("Explicitly resumed the ready task")),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let extra = format!(
        "[goal]\nurl={:?}\nviewer_key_env=\"GOAL_TEST_KEY\"\nproject=\"DEMO\"\nepic=\"DEMO-1\"\ncreated_at=42\nworker=\"worker\"\n",
        workboard.url
    );
    let mut setup = Setup::new(dir.path(), &model.url);
    setup.extra_toml = &extra;
    let config = dir.path().join("agent.toml");
    std::fs::write(&config, setup.toml()).unwrap();
    let invoke = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        cmd.kill_on_drop(true)
            .env("GOAL_TEST_KEY", "wbv_fixture_viewer")
            .arg("--config")
            .arg(&config)
            .arg("--home")
            .arg(setup.home());
        cmd
    };
    let initial = invoke()
        .args(["run", "Wait for the reviewed task"])
        .output()
        .await
        .unwrap();
    assert!(!initial.status.success(), "{initial:?}");
    let initial = String::from_utf8(initial.stdout).unwrap();
    assert!(initial.contains("goal_awaiting_review"), "{initial}");
    let session = initial
        .lines()
        .find_map(|line| {
            serde_json::from_str::<Value>(line).unwrap()["session_id"]
                .as_str()
                .map(str::to_owned)
        })
        .unwrap();
    let journal = setup.session_path(&session);
    let before = std::fs::read(&journal).unwrap();
    assert_eq!(model.requests.lock().unwrap().len(), 1);

    // With the same epic ID and a strictly newer revision, the fixture now
    // returns an authorized ready child and eventually a reviewed-done epic.
    workboard.seen.lock().unwrap().expected.extend([
        (
            "DEMO-1",
            StatusCode::OK,
            detail(epic("in_progress", 3), vec![ready_child()]),
            None,
        ),
        (
            "DEMO-2",
            StatusCode::OK,
            detail(ready_child(), vec![]),
            None,
        ),
        current(epic("done", 4)),
    ]);

    let status = invoke()
        .args(["goal-status", &session])
        .output()
        .await
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["disposition"], "waiting");
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert_eq!(workboard.seen.lock().unwrap().requests, ["DEMO-1"]);

    let resumed = invoke()
        .args(["run", "--session", &session, "Continue the reviewed task"])
        .output()
        .await
        .unwrap();
    assert!(resumed.status.success(), "{resumed:?}");
    {
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("DEMO-2 under epic DEMO-1"));
    }
    assert_eq!(
        workboard.seen.lock().unwrap().requests,
        ["DEMO-1", "DEMO-1", "DEMO-2", "DEMO-1"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn review_canceled_wrong_stale_and_unavailable_evidence_pause() {
    let mut wrong = epic("done", 5);
    wrong["created_at"] = 99.into();
    let mut unreviewed = epic("done", 5);
    unreviewed["review"]["actor"] = "worker".into();
    for (response, reason) in [
        (current(epic("in_review", 4)), "goal_awaiting_review"),
        (current(epic("canceled", 5)), "goal_canceled"),
        (current(wrong), "goal_wrong_identity"),
        (current(unreviewed), "goal_evidence_unavailable"),
        (
            (
                "DEMO-1",
                StatusCode::OK,
                detail(epic("done", 6), vec![]),
                Some("10"),
            ),
            "goal_evidence_unavailable",
        ),
        (
            ("DEMO-1", StatusCode::SERVICE_UNAVAILABLE, json!({}), None),
            "goal_evidence_unavailable",
        ),
        (
            ("DEMO-1", StatusCode::UNAUTHORIZED, json!({}), None),
            "goal_permission_required",
        ),
    ] {
        let board = board(vec![response]).await;
        let model = start(vec![ok(text_body("surely done"))]).await;
        let (code, events, _) = run(&board, &model, true, false, "").await;
        assert_ne!(0, code, "{events:#?}");
        assert_eq!(terminal(&events)["status"], "blocked");
        assert!(
            terminal(&events)["reason"]
                .as_str()
                .unwrap()
                .starts_with(reason),
            "{events:#?}"
        );
        assert_eq!(model.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_and_inconclusive_model_output_cannot_consult_done() {
    let workboard = board(vec![]).await;
    let model = start(vec![
        ok(calls_body(&[(
            "read",
            "read_file",
            r#"{"path":"fixture.txt"}"#,
        )])),
        ok(text_body("cannot proceed")),
    ])
    .await;
    let (_, events, _) = run(&workboard, &model, true, true, "").await;
    assert!(terminal(&events)["reason"]
        .as_str()
        .unwrap()
        .starts_with("goal_permission_required"));
    for reason in ["length", "content_filter", "stop"] {
        let model = start(vec![ok(json!({"choices":[{"index":0,"finish_reason":reason,"message":{"role":"assistant","content":"inconclusive","refusal":(reason == "stop").then_some("structured refusal")}}]}).to_string())]).await;
        let (code, events, records) = run(&workboard, &model, true, false, "").await;
        assert_ne!(code, 0, "{reason}: {events:#?}");
        assert_eq!(
            terminal(&events)["status"],
            "blocked",
            "{reason}: {events:#?}"
        );
        assert!(
            terminal(&events)["reason"]
                .as_str()
                .unwrap()
                .starts_with("goal_inconclusive_reply"),
            "{reason}: {events:#?}"
        );
        assert_eq!(model.requests.lock().unwrap().len(), 1);
        assert!(records
            .iter()
            .any(|r| r["kind"] == "goal_decision" && r["decision"] == "pause"));
        assert!(!records.iter().any(|r| r["kind"] == "goal_evidence"));
        if reason != "length" {
            assert!(!events.iter().any(|e| matches!(
                e["type"].as_str(),
                Some("assistant_delta" | "assistant_message")
            )));
            assert!(!records.iter().any(|r| r["kind"] == "assistant_message"));
            assert!(!json!(events).to_string().contains("structured refusal"));
            assert!(!json!(records).to_string().contains("structured refusal"));
        }
    }
    assert!(workboard.seen.lock().unwrap().requests.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn continuation_retains_existing_turn_limit() {
    let workboard = board(vec![
        (
            "DEMO-1",
            StatusCode::OK,
            detail(epic("in_progress", 2), vec![ready_child()]),
            None,
        ),
        (
            "DEMO-2",
            StatusCode::OK,
            detail(ready_child(), vec![]),
            None,
        ),
    ])
    .await;
    let model = start(vec![ok(text_body("first response"))]).await;
    let (_, events, records) = run(&workboard, &model, true, false, "max_turns=1").await;
    assert_eq!(terminal(&events)["status"], "limit_exceeded", "{events:#?}");
    assert!(records.iter().all(|r| r["kind"] != "goal_decision"));
    assert_eq!(model.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_operator_goal_resumes_from_the_same_journal_without_resending_the_write() {
    killed_goal_resume(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ambiguous_goal_write_blocks_resume_without_refunding_or_replaying() {
    killed_goal_resume(true).await;
}

async fn killed_goal_resume(ambiguous: bool) {
    let workboard = board(vec![
        current(epic("in_review", 2)),
        current(epic("done", 3)),
    ])
    .await;
    let model = start(vec![
        ok(calls_body(&[(
            "write-once",
            "write_file",
            r#"{"path":"record.txt","content":"written once"}"#,
        )])),
        Step {
            status: 200,
            delay_ms: 20_000,
            body: text_body("This superseded response must not be used"),
        },
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let extra = format!(
        "[goal]\nurl={:?}\nviewer_key_env=\"GOAL_TEST_KEY\"\nproject=\"DEMO\"\nepic=\"DEMO-1\"\ncreated_at=42\nworker=\"worker\"\n",
        workboard.url
    );
    let mut setup = Setup::new(dir.path(), &model.url);
    setup.limits = "max_turns = 5\nmax_tool_calls = 3";
    setup.extra_toml = &extra;
    let config = dir.path().join("agent.toml");
    std::fs::write(&config, setup.toml()).unwrap();
    let home = setup.home();
    let invoke = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        cmd.kill_on_drop(true)
            .env("GOAL_TEST_KEY", "wbv_fixture_viewer")
            .arg("--config")
            .arg(&config)
            .arg("--home")
            .arg(&home)
            .arg("run");
        cmd
    };
    let mut running = invoke()
        .arg("Write the fixture and wait for review")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let sid = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let store = soulsteads_harness::journal::SessionStore::new(&home, "tester");
            if model.requests.lock().unwrap().len() == 2 {
                let journal_dir = home.join("agents/tester/sessions");
                if let Ok(entries) = std::fs::read_dir(journal_dir) {
                    for path in entries.flatten().map(|entry| entry.path()) {
                        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                            continue;
                        }
                        let id = path.file_stem().unwrap().to_str().unwrap();
                        if store.records(id).is_ok_and(|records| records.iter().any(|record| {
                            matches!(record, soulsteads_harness::journal::Record::ToolResult { status, .. } if status == "ok")
                        })) {
                            return id.to_owned();
                        }
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.expect("first process durably wrote the fixture");
    let contender = invoke()
        .args(["--session", &sid, "Attempt concurrent ownership"])
        .output()
        .await
        .unwrap();
    assert!(!contender.status.success(), "{contender:?}");
    assert!(
        String::from_utf8_lossy(&contender.stdout).contains("session_locked"),
        "{contender:?}"
    );
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    assert!(workboard.seen.lock().unwrap().requests.is_empty());
    running.kill().await.unwrap();
    assert_eq!(
        std::fs::read_to_string(setup.workspace().join("record.txt")).unwrap(),
        "written once"
    );

    if ambiguous {
        // Model only the shorter durable prefix that a crash before the tool
        // result would leave. This is the disposable fixture's journal.
        let path = home
            .join("agents/tester/sessions")
            .join(format!("{sid}.jsonl"));
        let raw = std::fs::read_to_string(&path).unwrap();
        let prefix = raw
            .lines()
            .take_while(|line| {
                let row: Value = serde_json::from_str(line).unwrap();
                row["kind"] != "tool_result"
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(path, format!("{prefix}\n")).unwrap();
        let uncertain = invoke()
            .args(["--session", &sid, "Do not replay the unknown write"])
            .output()
            .await
            .unwrap();
        assert!(!uncertain.status.success(), "{uncertain:?}");
        let details = String::from_utf8_lossy(&uncertain.stdout);
        assert!(
            details.contains("goal_unknown_effect")
                || details.contains("effect_unknown")
                || details.contains("interrupted_effect"),
            "{uncertain:?}"
        );
        assert_eq!(model.requests.lock().unwrap().len(), 2);
        assert!(workboard.seen.lock().unwrap().requests.is_empty());
        assert_eq!(
            std::fs::read_to_string(setup.workspace().join("record.txt")).unwrap(),
            "written once"
        );
        let store = soulsteads_harness::journal::SessionStore::new(&home, "tester");
        let records = store.records(&sid).unwrap();
        let goal = soulsteads_harness::journal::goals::progress(&records)
            .unwrap()
            .unwrap();
        assert_eq!(goal.requests_reserved, 1);
        assert_eq!(goal.tools_reserved, 1);
        assert_eq!(records.iter().filter(|r| matches!(
            r, soulsteads_harness::journal::Record::ToolAttempt { name, .. } if name == "write_file"
        )).count(), 1);
        return;
    }

    let mut check = invoke();
    let waiting = check
        .args(["--session", &sid, "Check review"])
        .output()
        .await
        .unwrap();
    let waited = String::from_utf8(waiting.stdout).unwrap();
    assert!(waited.contains("goal_awaiting_review"), "{waited}");
    assert!(!waiting.status.success());
    assert_eq!(model.requests.lock().unwrap().len(), 2);

    let done = invoke()
        .args(["--session", &sid, "Check review again"])
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8(done.stdout).unwrap();
    assert!(
        done.status.success(),
        "stdout={stdout} stderr={}",
        String::from_utf8_lossy(&done.stderr)
    );
    assert!(stdout.contains("goal_verified"));
    let fork = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .env("GOAL_TEST_KEY", "wbv_fixture_viewer")
        .arg("--config")
        .arg(&config)
        .arg("--home")
        .arg(&home)
        .args(["fork", &sid])
        .output()
        .await
        .unwrap();
    assert!(!fork.status.success(), "{fork:?}");
    assert!(
        String::from_utf8_lossy(&fork.stdout).contains("durable goal sessions cannot be forked"),
        "{fork:?}"
    );
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    let store = soulsteads_harness::journal::SessionStore::new(&home, "tester");
    let records = store.records(&sid).unwrap();
    let goal = soulsteads_harness::journal::goals::progress(&records)
        .unwrap()
        .unwrap();
    assert_eq!(goal.requests_reserved, 2);
    assert_eq!(goal.tools_reserved, 1);
    assert_eq!(
        goal.disposition,
        soulsteads_harness::journal::goals::Disposition::Verified
    );
    assert_eq!(records.iter().filter(|r| matches!(
        r, soulsteads_harness::journal::Record::ToolAttempt { name, .. } if name == "write_file"
    )).count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn canceling_an_admitted_goal_survives_a_fresh_cli_and_keeps_its_reservation() {
    let workboard = board(vec![]).await;
    let model = start(vec![Step {
        status: 200,
        delay_ms: 20_000,
        body: text_body("the cancelled response is not applied"),
    }])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let extra = format!(
        "[goal]\nurl={:?}\nviewer_key_env=\"GOAL_TEST_KEY\"\nproject=\"DEMO\"\nepic=\"DEMO-1\"\ncreated_at=42\nworker=\"worker\"\n",
        workboard.url
    );
    let mut setup = Setup::new(dir.path(), &model.url);
    setup.extra_toml = &extra;
    setup.limits = "max_turns = 5";
    let config = dir.path().join("agent.toml");
    std::fs::write(&config, setup.toml()).unwrap();
    let home = setup.home();
    let invoke = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        cmd.kill_on_drop(true)
            .env("GOAL_TEST_KEY", "wbv_fixture_viewer")
            .arg("--config")
            .arg(&config)
            .arg("--home")
            .arg(&home)
            .arg("run");
        cmd
    };
    let active = invoke()
        .arg("Wait for the fixture")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let sid = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if model.requests.lock().unwrap().len() == 1 {
                if let Ok(entries) = std::fs::read_dir(home.join("agents/tester/sessions")) {
                    for path in entries.flatten().map(|entry| entry.path()) {
                        if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
                            return path.file_stem().unwrap().to_str().unwrap().to_owned();
                        }
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the goal admitted its first request");
    let signal = Command::new("/bin/kill")
        .args(["-INT", &active.id().unwrap().to_string()])
        .status()
        .await
        .unwrap();
    assert!(signal.success());
    let cancelled =
        tokio::time::timeout(std::time::Duration::from_secs(7), active.wait_with_output())
            .await
            .unwrap()
            .unwrap();
    assert_eq!(cancelled.status.code(), Some(4), "{cancelled:?}");
    let reopened = invoke()
        .args(["--session", &sid, "Check the canceled goal"])
        .output()
        .await
        .unwrap();
    assert!(!reopened.status.success(), "{reopened:?}");
    assert!(
        String::from_utf8_lossy(&reopened.stdout).contains("goal_cancelled"),
        "{reopened:?}"
    );
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert!(workboard.seen.lock().unwrap().requests.is_empty());
    let store = soulsteads_harness::journal::SessionStore::new(&home, "tester");
    let goal = soulsteads_harness::journal::goals::progress(&store.records(&sid).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(goal.requests_reserved, 1);
    assert_eq!(goal.tools_reserved, 0);
    assert_eq!(
        goal.disposition,
        soulsteads_harness::journal::goals::Disposition::Cancelled
    );
}

async fn await_board_reads(workboard: &Board, count: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        while workboard.seen.lock().unwrap().requests.len() < count {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("foreground goal reached the expected verification boundary");
}

#[tokio::test(flavor = "multi_thread")]
async fn foreground_workboard_goal_corrects_and_finishes_without_a_new_prompt() {
    use std::process::Stdio;
    let workboard = board(vec![
        current(epic("in_review", 2)),
        current(epic("in_review", 2)),
        current(epic("in_review", 2)),
    ])
    .await;
    let model = start(vec![
        ok(text_body("Waiting for review")),
        Step {
            status: 200,
            delay_ms: 400,
            body: calls_body(&[(
                "one-correction",
                "write_file",
                r#"{"path":"correction.txt","content":"corrected once"}"#,
            )]),
        },
        ok(text_body("Corrected; waiting for independent approval")),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let extra = format!(
        "[goal]\nurl={:?}\nviewer_key_env=\"GOAL_TEST_KEY\"\nproject=\"DEMO\"\nepic=\"DEMO-1\"\ncreated_at=42\nworker=\"worker\"\n",
        workboard.url
    );
    let mut setup = Setup::new(dir.path(), &model.url);
    setup.extra_toml = &extra;
    let config = dir.path().join("agent.toml");
    std::fs::write(&config, setup.toml()).unwrap();
    let invoke = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        cmd.kill_on_drop(true)
            .env("GOAL_TEST_KEY", "wbv_fixture_viewer")
            .arg("--config")
            .arg(&config)
            .arg("--home")
            .arg(setup.home());
        cmd
    };

    let initial = invoke()
        .args(["run", "Work on the selected task"])
        .output()
        .await
        .unwrap();
    assert!(!initial.status.success(), "{initial:?}");
    let initial = String::from_utf8(initial.stdout).unwrap();
    assert!(initial.contains("goal_awaiting_review"), "{initial}");
    let session = initial
        .lines()
        .find_map(|line| {
            serde_json::from_str::<Value>(line).unwrap()["session_id"]
                .as_str()
                .map(str::to_owned)
        })
        .unwrap();

    let follower = invoke()
        .args(["goal-follow", &session, "--wait-seconds", "8"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    await_board_reads(&workboard, 2).await;
    assert_eq!(model.requests.lock().unwrap().len(), 1);

    // Simulated reviewer releases a ready correction on a strictly newer
    // version of the exact epic, then holds final approval after the write.
    workboard.seen.lock().unwrap().expected = [
        (
            "DEMO-1",
            StatusCode::OK,
            detail(epic("in_progress", 3), vec![ready_child()]),
            None,
        ),
        (
            "DEMO-2",
            StatusCode::OK,
            detail(ready_child(), vec![]),
            None,
        ),
        current(epic("in_review", 4)),
        current(epic("in_review", 4)),
    ]
    .into();
    await_board_reads(&workboard, 4).await;
    let contender = invoke()
        .args(["goal-follow", &session, "--wait-seconds", "2"])
        .output()
        .await
        .unwrap();
    assert!(!contender.status.success(), "{contender:?}");

    await_board_reads(&workboard, 5).await;
    let artifact = setup.workspace().join("correction.txt");
    assert_eq!(std::fs::read_to_string(artifact).unwrap(), "corrected once");
    assert_eq!(model.requests.lock().unwrap().len(), 3);
    workboard.seen.lock().unwrap().expected = [current(epic("done", 5))].into();

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        follower.wait_with_output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(result.status.success(), "{result:?}");
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert!(stdout.contains("goal_verified"), "{stdout}");
    assert_eq!(model.requests.lock().unwrap().len(), 3);
    let raw = std::fs::read_to_string(setup.session_path(&session)).unwrap();
    let records: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        records
            .iter()
            .filter(|r| r["kind"] == "tool_attempt" && r["name"] == "write_file")
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r["kind"] == "goal_disposition" && r["disposition"] == "verified")
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn foreground_goal_refuses_revoked_viewer_without_a_new_model_request() {
    foreground_goal_refuses_changed_authority(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn foreground_goal_refuses_changed_grants_without_a_new_model_request() {
    foreground_goal_refuses_changed_authority(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn foreground_goal_stops_on_signal_before_another_request() {
    foreground_goal_negative(false, true).await;
}

struct WaitingGoalFixture {
    dir: tempfile::TempDir,
    session: String,
    journal: std::path::PathBuf,
}

impl WaitingGoalFixture {
    async fn start(workboard: &Board, model: &FakeServer, skill_approval: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut extra = format!(
            "[goal]\nurl={:?}\nviewer_key_env=\"GOAL_TEST_KEY\"\nproject=\"DEMO\"\nepic=\"DEMO-1\"\ncreated_at=42\nworker=\"worker\"\n",
            workboard.url
        );
        if let Some(mode) = skill_approval {
            let skill = dir.path().join("skills/report-format");
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::write(
                skill.join("SKILL.md"),
                "---\nname: report-format\ndescription: Formats reports.\n---\nUse labeled sections.\n",
            )
            .unwrap();
            extra.push_str(&format!(
                "[skills]\nroots = [\"skills\"]\napproval = {mode:?}\n"
            ));
        }
        let mut setup = Setup::new(dir.path(), &model.url);
        setup.extra_toml = &extra;
        std::fs::write(dir.path().join("agent.toml"), setup.toml()).unwrap();
        let initial = Self::command(&dir)
            .args(["run", "Wait for review"])
            .output()
            .await
            .unwrap();
        let stdout = String::from_utf8(initial.stdout).unwrap();
        assert_eq!(initial.status.code(), Some(8), "{stdout}");
        assert!(stdout.contains("goal_awaiting_review"), "{stdout}");
        let session = stdout
            .lines()
            .find_map(|line| {
                serde_json::from_str::<Value>(line).unwrap()["session_id"]
                    .as_str()
                    .map(str::to_owned)
            })
            .unwrap();
        let journal = setup.session_path(&session);
        Self {
            dir,
            session,
            journal,
        }
    }

    fn command(dir: &tempfile::TempDir) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        cmd.kill_on_drop(true)
            .env("GOAL_TEST_KEY", "wbv_fixture_viewer")
            .arg("--config")
            .arg(dir.path().join("agent.toml"))
            .arg("--home")
            .arg(dir.path().join("home"));
        cmd
    }

    fn follow(&self) -> Command {
        let mut cmd = Self::command(&self.dir);
        cmd.args(["goal-follow", &self.session, "--wait-seconds", "15"]);
        cmd
    }

    async fn status(&self) -> Value {
        let result = Self::command(&self.dir)
            .args(["goal-status", &self.session])
            .output()
            .await
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        serde_json::from_slice(&result.stdout).unwrap()
    }
}

fn ready_goal_reads() -> [Read; 3] {
    [
        (
            "DEMO-1",
            StatusCode::OK,
            detail(epic("in_progress", 3), vec![ready_child()]),
            None,
        ),
        (
            "DEMO-2",
            StatusCode::OK,
            detail(ready_child(), vec![]),
            None,
        ),
        current(epic("done", 4)),
    ]
}

#[tokio::test]
async fn foreground_goal_refuses_tools_injected_by_configured_skills() {
    for mode in ["allow", "ask"] {
        let workboard = board(
            [current(epic("in_review", 2))]
                .into_iter()
                .chain(ready_goal_reads())
                .collect(),
        )
        .await;
        let model = start(vec![
            ok(text_body("Waiting for review")),
            ok(text_body("Reviewed work is ready")),
        ])
        .await;
        let goal = WaitingGoalFixture::start(&workboard, &model, Some(mode)).await;
        let before = std::fs::read(&goal.journal).unwrap();
        {
            let requests = model.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let request: Value = serde_json::from_str(&requests[0]).unwrap();
            let tools = request["tools"].as_array().unwrap();
            for name in ["read_file", "skill_activate", "skill_read"] {
                assert!(tools.iter().any(|tool| tool["function"]["name"] == name));
            }
        }

        let result = goal.follow().output().await.unwrap();
        let details = format!(
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(!result.status.success(), "skill approval {mode}: {details}");
        assert!(
            details.contains("only scoped local file tools"),
            "{details}"
        );
        assert_eq!(std::fs::read(&goal.journal).unwrap(), before);
        assert_eq!(model.requests.lock().unwrap().len(), 1);
        assert_eq!(workboard.seen.lock().unwrap().requests, ["DEMO-1"]);
    }
}

async fn signal_follower_at(
    goal: &WaitingGoalFixture,
    reached: oneshot::Receiver<()>,
    signal: libc::c_int,
) -> Output {
    let follower = goal
        .follow()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(8), reached)
        .await
        .expect("follower never reached the held request")
        .unwrap();
    let pid = follower.id().unwrap();
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, signal) }, 0);
    tokio::time::timeout(Duration::from_secs(8), follower.wait_with_output())
        .await
        .expect("follower did not stop after the signal")
        .unwrap()
}

#[tokio::test]
async fn foreground_signal_during_workboard_read_leaves_waiting_goal_resumable() {
    let workboard = board(vec![current(epic("in_review", 2))]).await;
    let model = start(vec![
        ok(text_body("Waiting for review")),
        ok(text_body("Explicitly resumed the authorized task")),
    ])
    .await;
    let goal = WaitingGoalFixture::start(&workboard, &model, None).await;
    let before = goal.status().await;
    assert_eq!(before["disposition"], "waiting");
    assert_eq!(before["requests_reserved"], 1);
    assert_eq!(before["tools_reserved"], 0);
    let journal = std::fs::read(&goal.journal).unwrap();

    let (received_tx, received_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    {
        let mut seen = workboard.seen.lock().unwrap();
        seen.expected.push_back(ready_goal_reads()[0].clone());
        seen.hold_next = Some((received_tx, release_rx));
    }
    let cancelled = signal_follower_at(&goal, received_rx, libc::SIGINT).await;
    let _ = release_tx.send(());
    assert_eq!(cancelled.status.code(), Some(4), "{cancelled:?}");
    assert!(!String::from_utf8_lossy(&cancelled.stdout).contains("run_started"));
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert_eq!(
        workboard.seen.lock().unwrap().requests,
        ["DEMO-1", "DEMO-1"]
    );
    assert_eq!(
        goal.status().await,
        before,
        "pre-admission signal changed goal state"
    );
    assert_eq!(std::fs::read(&goal.journal).unwrap(), journal);

    workboard
        .seen
        .lock()
        .unwrap()
        .expected
        .extend(ready_goal_reads());
    let resumed = WaitingGoalFixture::command(&goal.dir)
        .args([
            "run",
            "--session",
            &goal.session,
            "Resume the reviewed task",
        ])
        .output()
        .await
        .unwrap();
    assert!(resumed.status.success(), "{resumed:?}");
    let after = goal.status().await;
    assert_eq!(after["goal_id"], before["goal_id"]);
    assert_eq!(after["disposition"], "verified");
    assert_eq!(after["requests_reserved"], 2);
    assert_eq!(after["tools_reserved"], 0);
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    assert_eq!(
        workboard.seen.lock().unwrap().requests,
        ["DEMO-1", "DEMO-1", "DEMO-1", "DEMO-2", "DEMO-1"]
    );
}

#[tokio::test]
async fn foreground_signal_during_admitted_model_request_cancels_goal() {
    let workboard = board(
        [current(epic("in_review", 2))]
            .into_iter()
            .chain(ready_goal_reads().into_iter().take(2))
            .collect(),
    )
    .await;
    let (model, received, release) = start_with_response_gate(
        vec![
            ok(text_body("Waiting for review")),
            ok(text_body("This pending response should not be used")),
        ],
        1,
    )
    .await;
    // A configured but disabled skill does not add to the effective tools.
    let goal = WaitingGoalFixture::start(&workboard, &model, Some("deny")).await;
    let before = goal.status().await;
    assert_eq!(before["disposition"], "waiting");
    assert_eq!(before["requests_reserved"], 1);
    let cancelled = signal_follower_at(&goal, received, libc::SIGTERM).await;
    let _ = release.send(());
    assert_eq!(cancelled.status.code(), Some(4), "{cancelled:?}");
    let stdout = String::from_utf8(cancelled.stdout).unwrap();
    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(events.iter().any(|event| event["type"] == "run_started"));
    assert_eq!(terminal(&events)["status"], "cancelled");
    let after = goal.status().await;
    assert_eq!(after["goal_id"], before["goal_id"]);
    assert_eq!(after["disposition"], "cancelled");
    assert_eq!(after["requests_reserved"], 2);
    assert_eq!(after["tools_reserved"], 0);
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    assert_eq!(
        workboard.seen.lock().unwrap().requests,
        ["DEMO-1", "DEMO-1", "DEMO-2"]
    );
}

async fn foreground_goal_refuses_changed_authority(change_config: bool) {
    foreground_goal_negative(change_config, false).await;
}

async fn foreground_goal_negative(change_config: bool, interrupt: bool) {
    use std::process::Stdio;
    let workboard = board(vec![
        current(epic("in_review", 2)),
        current(epic("in_review", 2)),
        current(epic("in_review", 2)),
    ])
    .await;
    let model = start(vec![ok(text_body("Waiting for review"))]).await;
    let dir = tempfile::tempdir().unwrap();
    let extra = format!(
        "[goal]\nurl={:?}\nviewer_key_env=\"GOAL_TEST_KEY\"\nproject=\"DEMO\"\nepic=\"DEMO-1\"\ncreated_at=42\nworker=\"worker\"\n",
        workboard.url
    );
    let mut setup = Setup::new(dir.path(), &model.url);
    setup.extra_toml = &extra;
    let config = dir.path().join("agent.toml");
    std::fs::write(&config, setup.toml()).unwrap();
    let invoke = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        cmd.kill_on_drop(true)
            .env("GOAL_TEST_KEY", "wbv_fixture_viewer")
            .arg("--config")
            .arg(&config)
            .arg("--home")
            .arg(setup.home());
        cmd
    };
    let initial = invoke()
        .args(["run", "Wait for review"])
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8(initial.stdout).unwrap();
    assert!(
        !initial.status.success() && stdout.contains("goal_awaiting_review"),
        "{stdout}"
    );
    let session = stdout
        .lines()
        .find_map(|line| {
            serde_json::from_str::<Value>(line).unwrap()["session_id"]
                .as_str()
                .map(str::to_owned)
        })
        .unwrap();
    let follower = invoke()
        .args(["goal-follow", &session, "--wait-seconds", "5"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    await_board_reads(&workboard, 2).await;
    let expected = if interrupt {
        let pid = follower.id().unwrap();
        assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGINT) }, 0);
        None
    } else if change_config {
        setup.grants_extra = "approval = { write_file = \"deny\" }";
        std::fs::write(&config, setup.toml()).unwrap();
        Some("foreground goal configuration changed")
    } else {
        workboard.seen.lock().unwrap().expected = [(
            "DEMO-1",
            StatusCode::FORBIDDEN,
            json!({"error":"revoked"}),
            None,
        )]
        .into();
        Some("goal_permission_required")
    };
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        follower.wait_with_output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!result.status.success(), "{result:?}");
    let details = format!(
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    if let Some(expected) = expected {
        assert!(details.contains(expected), "{details}");
    } else {
        assert_eq!(result.status.code(), Some(4), "{details}");
    }
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    if change_config || interrupt {
        assert_eq!(
            workboard.seen.lock().unwrap().requests,
            ["DEMO-1", "DEMO-1"]
        );
    }
}

struct WorkerCli {
    home: std::path::PathBuf,
    config: std::path::PathBuf,
    session: String,
}

impl WorkerCli {
    fn command(home: &std::path::Path, config: &std::path::Path) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        c.kill_on_drop(true)
            .env("GOAL_TEST_KEY", "wbv_fixture_viewer")
            .arg("--config")
            .arg(config)
            .arg("--home")
            .arg(home);
        c
    }

    async fn seed(workboard: &Board, setup: &mut Setup<'_>) -> Self {
        let goal = format!(
            "[goal]\nurl={:?}\nviewer_key_env='GOAL_TEST_KEY'\nproject='DEMO'\nepic='DEMO-1'\ncreated_at=42\nworker='worker'\n",
            workboard.url
        );
        setup.extra_toml = Box::leak(goal.into_boxed_str());
        let config = setup.config_path();
        let home = setup.home();
        let out = Self::command(&home, &config)
            .args(["run", "Finish the fixture under the existing goal"])
            .output()
            .await
            .unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(
            !out.status.success() && stdout.contains("goal_awaiting_review"),
            "{stdout}"
        );
        let session = stdout
            .lines()
            .find_map(|line| {
                serde_json::from_str::<Value>(line).unwrap()["session_id"]
                    .as_str()
                    .map(str::to_owned)
            })
            .expect("durable session");
        Self {
            home,
            config,
            session,
        }
    }

    fn worker(&self, sub: &str) -> Command {
        let mut command = Self::command(&self.home, &self.config);
        command.args(["goal-worker", sub, &self.session]);
        command
    }

    async fn start(&self) -> tokio::process::Child {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut child = self
            .worker("run")
            .args(["--wait-seconds", "8"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let event = tokio::time::timeout(std::time::Duration::from_secs(4), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .expect("worker owns the enrollment");
        assert!(event.contains("worker_started"), "{event}");
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        child
    }
}

fn worker_ready_goal_reads(revision: i64) -> [Read; 2] {
    let mut child = ready_child();
    child["revision"] = (revision - 1).into();
    [
        (
            "DEMO-1",
            StatusCode::OK,
            detail(epic("in_progress", revision), vec![child.clone()]),
            None,
        ),
        ("DEMO-2", StatusCode::OK, detail(child, vec![]), None),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_drained_during_readiness_does_not_admit_the_stale_wakeup() {
    let board = board(vec![current(epic("in_review", 2))]).await;
    let model = start(vec![
        ok(text_body("Await review.")),
        ok(text_body("The ready work is complete.")),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &model.url);
    let cli = WorkerCli::seed(&board, &mut setup).await;
    assert!(cli
        .worker("enroll")
        .output()
        .await
        .unwrap()
        .status
        .success());
    let gate = ReadGate {
        key: "DEMO-2",
        entered: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    {
        let mut seen = board.seen.lock().unwrap();
        seen.expected = worker_ready_goal_reads(3).into();
        seen.hold = Some(gate.clone());
    }
    let mut child = cli.start().await;
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("the new Workboard verification is waiting on the exact ready child");
    let drain = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        cli.worker("drain").output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(drain.status.success(), "{drain:?}");
    assert!(
        child.try_wait().unwrap().is_none(),
        "the verifier is still held"
    );
    gate.release.notify_one();
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let store = soulsteads_harness::journal::SessionStore::new(&cli.home, "tester");
    let records = store.records(&cli.session).unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r, soulsteads_harness::journal::Record::RunStarted { .. }))
            .count(),
        1
    );
    let goal = soulsteads_harness::journal::goals::progress(&records)
        .unwrap()
        .unwrap();
    assert_eq!((goal.requests_reserved, goal.tools_reserved), (1, 0));
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert_eq!(
        board.seen.lock().unwrap().requests.as_slice(),
        ["DEMO-1", "DEMO-1", "DEMO-2"]
    );
    assert!(std::fs::read_dir(setup.workspace())
        .unwrap()
        .next()
        .is_none());

    // The same still-ready issue was observed, not dispatched. A new armed
    // owner may accept exactly that revision, with the original budget.
    {
        let mut seen = board.seen.lock().unwrap();
        seen.hold = None;
        seen.expected = worker_ready_goal_reads(3)
            .into_iter()
            .chain([current(epic("done", 4))])
            .collect();
    }
    assert!(cli
        .worker("resume")
        .output()
        .await
        .unwrap()
        .status
        .success());
    let resumed = tokio::time::timeout(Duration::from_secs(5), cli.worker("run").output())
        .await
        .unwrap()
        .unwrap();
    assert!(resumed.status.success(), "{resumed:?}");
    assert!(String::from_utf8_lossy(&resumed.stdout).contains("goal_verified"));
    let records = store.records(&cli.session).unwrap();
    let admitted: Vec<_> = records
        .iter()
        .enumerate()
        .filter(|(_, r)| matches!(r, soulsteads_harness::journal::Record::RunAdmitted { .. }))
        .collect();
    assert_eq!(admitted.len(), 2);
    let first_dispatch = records
        .iter()
        .position(|r| match r {
            soulsteads_harness::journal::Record::GoalEvidence { observation } => {
                serde_json::to_value(observation).unwrap()["last_step"] == json!(["DEMO-2", 2])
            }
            _ => false,
        })
        .expect("dispatch snapshot is durable");
    assert_eq!(first_dispatch, admitted[1].0 + 1);
    let final_goal = soulsteads_harness::journal::goals::progress(&records)
        .unwrap()
        .unwrap();
    assert_eq!(
        (final_goal.requests_reserved, final_goal.tools_reserved),
        (2, 0)
    );
    assert!(final_goal.binding == goal.binding);
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    assert_eq!(
        board.seen.lock().unwrap().requests.as_slice(),
        ["DEMO-1", "DEMO-1", "DEMO-2", "DEMO-1", "DEMO-2", "DEMO-1"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_refuses_a_replaced_workspace_before_observing_or_running() {
    let board = board(vec![current(epic("in_review", 2))]).await;
    let model = start(vec![ok(text_body("Await review."))]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &model.url);
    let cli = WorkerCli::seed(&board, &mut setup).await;
    assert!(cli
        .worker("enroll")
        .output()
        .await
        .unwrap()
        .status
        .success());
    let journal = setup.session_path(&cli.session);
    let before = std::fs::read(&journal).unwrap();

    let workspace = setup.workspace();
    let original = dir.path().join("original-workspace");
    std::fs::rename(&workspace, &original).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    for command in ["resume", "run"] {
        let refused = cli.worker(command).output().await.unwrap();
        assert!(!refused.status.success(), "{refused:?}");
        let output = format!(
            "{}{}",
            String::from_utf8_lossy(&refused.stdout),
            String::from_utf8_lossy(&refused.stderr)
        );
        assert!(
            output.contains("worker workspace directory changed"),
            "{output}"
        );
    }
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert_eq!(board.seen.lock().unwrap().requests, ["DEMO-1"]);
    assert!(std::fs::read_dir(&workspace).unwrap().next().is_none());
    assert!(std::fs::read_dir(&original).unwrap().next().is_none());

    std::fs::remove_dir(&workspace).unwrap();
    std::fs::rename(&original, &workspace).unwrap();
    board.seen.lock().unwrap().expected = [current(epic("done", 4))].into();
    let restored = cli.worker("run").output().await.unwrap();
    assert!(restored.status.success(), "{restored:?}");
    assert!(String::from_utf8_lossy(&restored.stdout).contains("goal_verified"));
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert_eq!(board.seen.lock().unwrap().requests, ["DEMO-1", "DEMO-1"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_legacy_sidecar_remains_visible_but_cannot_arm() {
    let board = board(vec![current(epic("in_review", 2))]).await;
    let model = start(vec![ok(text_body("Await review."))]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &model.url);
    let cli = WorkerCli::seed(&board, &mut setup).await;
    assert!(cli
        .worker("enroll")
        .output()
        .await
        .unwrap()
        .status
        .success());
    let store = soulsteads_harness::journal::SessionStore::new(&cli.home, "tester");
    let marker = store
        .inbox_dir(&cli.session)
        .unwrap()
        .with_extension("worker.json");
    let mut enrollment: Value = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
    assert!(enrollment
        .as_object_mut()
        .unwrap()
        .remove("workspace_identity")
        .is_some());
    enrollment["version"] = 1.into();
    std::fs::write(&marker, serde_json::to_vec(&enrollment).unwrap()).unwrap();

    let journal = setup.session_path(&cli.session);
    let before = std::fs::read(&journal).unwrap();
    let status = cli.worker("status").output().await.unwrap();
    assert!(status.status.success(), "{status:?}");
    assert!(String::from_utf8_lossy(&status.stdout).contains("armed"));
    for command in ["resume", "run"] {
        let refused = cli.worker(command).output().await.unwrap();
        assert!(!refused.status.success(), "{refused:?}");
        let output = format!(
            "{}{}",
            String::from_utf8_lossy(&refused.stdout),
            String::from_utf8_lossy(&refused.stderr)
        );
        assert!(
            output.contains("legacy enrollment has no workspace identity"),
            "{output}"
        );
    }
    assert!(cli
        .worker("cancel")
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert_eq!(board.seen.lock().unwrap().requests, ["DEMO-1"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_killed_during_readiness_can_reacquire_without_admitting_the_stale_wake() {
    let board = board(vec![current(epic("in_review", 2))]).await;
    let model = start(vec![ok(text_body("Await review."))]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &model.url);
    let cli = WorkerCli::seed(&board, &mut setup).await;
    assert!(cli
        .worker("enroll")
        .output()
        .await
        .unwrap()
        .status
        .success());
    let journal = setup.session_path(&cli.session);
    let before = std::fs::read(&journal).unwrap();
    let store = soulsteads_harness::journal::SessionStore::new(&cli.home, "tester");
    let original = store.records(&cli.session).unwrap();
    let binding = soulsteads_harness::journal::goals::progress(&original)
        .unwrap()
        .unwrap()
        .binding;
    let gate = ReadGate {
        key: "DEMO-2",
        entered: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    {
        let mut seen = board.seen.lock().unwrap();
        seen.expected = worker_ready_goal_reads(3).into();
        seen.hold = Some(gate.clone());
    }
    let mut child = cli.start().await;
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("worker reached the held readiness check without admitting a turn");
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    child.kill().await.unwrap();
    assert!(!child.wait().await.unwrap().success());
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert!(std::fs::read_dir(setup.workspace())
        .unwrap()
        .next()
        .is_none());

    {
        let mut seen = board.seen.lock().unwrap();
        seen.hold = None;
        seen.expected = [current(epic("done", 4))].into();
    }
    gate.release.notify_one();
    let restarted = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        cli.worker("run").output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(restarted.status.success(), "{restarted:?}");
    assert!(String::from_utf8_lossy(&restarted.stdout).contains("goal_verified"));
    assert!(std::fs::read(&journal).unwrap().starts_with(&before));
    assert!(std::fs::read_dir(setup.workspace())
        .unwrap()
        .next()
        .is_none());
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert_eq!(
        board.seen.lock().unwrap().requests.as_slice(),
        ["DEMO-1", "DEMO-1", "DEMO-2", "DEMO-1"]
    );
    let records = store.records(&cli.session).unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r, soulsteads_harness::journal::Record::RunAdmitted { .. }))
            .count(),
        1
    );
    let goal = soulsteads_harness::journal::goals::progress(&records)
        .unwrap()
        .unwrap();
    assert!(
        goal.binding == binding,
        "the original deadline and goal binding remain unchanged"
    );
    assert_eq!((goal.requests_reserved, goal.tools_reserved), (1, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_killed_before_a_provider_reply_does_not_refund_its_final_request() {
    let board = board(vec![current(epic("in_review", 2))]).await;
    let (model, held, _release) = start_with_response_gate(
        vec![
            ok(text_body("Await review.")),
            ok(calls_body(&[(
                "must-not-run",
                "write_file",
                r#"{"path":"not-written.txt","content":"Never deliver the tool call."}"#,
            )])),
        ],
        1,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &model.url);
    setup.limits = "max_turns = 2";
    let cli = WorkerCli::seed(&board, &mut setup).await;
    assert!(cli
        .worker("enroll")
        .output()
        .await
        .unwrap()
        .status
        .success());
    let store = soulsteads_harness::journal::SessionStore::new(&cli.home, "tester");
    let current = || {
        soulsteads_harness::journal::goals::progress(&store.records(&cli.session).unwrap())
            .unwrap()
            .unwrap()
    };
    let binding = current().binding;
    board.seen.lock().unwrap().expected = worker_ready_goal_reads(3).into();
    let mut first = cli.start().await;
    tokio::time::timeout(std::time::Duration::from_secs(5), held)
        .await
        .unwrap()
        .unwrap();
    let before = current();
    assert!(before.binding == binding);
    assert_eq!((before.requests_reserved, before.tools_reserved), (2, 0));
    first.kill().await.unwrap();
    first.wait().await.unwrap();
    let journal = setup.session_path(&cli.session);
    let prefix = std::fs::read(&journal).unwrap();
    board.seen.lock().unwrap().expected = worker_ready_goal_reads(4).into();
    let restarted = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        cli.worker("run").output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!restarted.status.success(), "{restarted:?}");
    assert!(
        String::from_utf8_lossy(&restarted.stdout).contains("goal_request_budget"),
        "{restarted:?}"
    );
    let recovered = current();
    assert!(
        recovered.binding == binding,
        "including the original deadline"
    );
    assert_eq!(
        (recovered.requests_reserved, recovered.tools_reserved),
        (2, 0)
    );
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    assert!(std::fs::read(&journal).unwrap().starts_with(&prefix));
    assert!(!setup.workspace().join("not-written.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn opt_in_worker_is_private_single_owner_and_controls_admission() {
    let workboard = board(vec![current(epic("in_review", 2))]).await;
    let model = start(vec![ok(text_body("Await the review."))]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &model.url);
    let cli = WorkerCli::seed(&workboard, &mut setup).await;
    let journal = setup.session_path(&cli.session);
    let original = std::fs::read(&journal).unwrap();
    let unarmed = cli.worker("run").output().await.unwrap();
    assert!(!unarmed.status.success());
    assert!(String::from_utf8_lossy(&unarmed.stdout).contains("not explicitly enrolled"));
    for step in ["enroll", "pause"] {
        let p = cli.worker(step).output().await.unwrap();
        assert!(p.status.success(), "{p:?}");
    }
    let mut worker = cli.start().await;
    let second = cli.worker("run").output().await.unwrap();
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stdout).contains("session_locked"));
    assert_eq!(workboard.seen.lock().unwrap().requests.len(), 1);
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert_eq!(std::fs::read(&journal).unwrap(), original);
    assert!(cli.worker("drain").output().await.unwrap().status.success());
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), worker.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert_eq!(workboard.seen.lock().unwrap().requests.len(), 1);
    assert!(cli
        .worker("resume")
        .output()
        .await
        .unwrap()
        .status
        .success());
    workboard.seen.lock().unwrap().expected = [current(epic("done", 3))].into();
    let result = cli.worker("run").output().await.unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(String::from_utf8_lossy(&result.stdout).contains("goal_verified"));
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert!(std::fs::read(&journal).unwrap().starts_with(&original));
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_cancel_is_sticky_and_policy_changes_do_not_dispatch() {
    let workboard = board(vec![current(epic("in_review", 2))]).await;
    let model = start(vec![ok(text_body("Await the review."))]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &model.url);
    let cli = WorkerCli::seed(&workboard, &mut setup).await;
    assert!(cli
        .worker("enroll")
        .output()
        .await
        .unwrap()
        .status
        .success());
    let original_config = setup.toml();
    setup.grants_extra = "approval = { write_file = 'deny' }";
    std::fs::write(&cli.config, setup.toml()).unwrap();
    let changed = cli.worker("run").output().await.unwrap();
    assert!(!changed.status.success());
    assert!(String::from_utf8_lossy(&changed.stdout).contains("configured worker policy changed"));
    std::fs::write(&cli.config, original_config).unwrap();
    assert!(cli.worker("pause").output().await.unwrap().status.success());
    let mut worker = cli.start().await;
    assert!(cli
        .worker("cancel")
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), worker.wait())
            .await
            .unwrap()
            .unwrap()
            .code(),
        Some(4)
    );
    assert!(!cli
        .worker("resume")
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert!(!cli
        .worker("enroll")
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert_eq!(
        cli.worker("run").output().await.unwrap().status.code(),
        Some(4)
    );
    assert_eq!(workboard.seen.lock().unwrap().requests.len(), 1);
    assert_eq!(model.requests.lock().unwrap().len(), 1);
}

// The fixture copies a stopped, private Harness home, never a live writer.
fn copy_stopped_fixture_home(source: &std::path::Path, dest: &std::path::Path) {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(dest).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        let target = dest.join(entry.file_name());
        if kind.is_dir() {
            copy_stopped_fixture_home(&entry.path(), &target);
        } else {
            assert!(kind.is_file(), "unexpected entry in the fixture home");
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cold_backup_restore_keeps_worker_dispatch_disabled_without_replaying_work() {
    let board = board(vec![current(epic("in_review", 2))]).await;
    let (model, held, release) = start_with_response_gate(
        vec![
            ok(text_body("Await review.")),
            ok(calls_body(&[(
                "one-write",
                "write_file",
                r#"{"path":"restore-record.txt","content":"one recorded change"}"#,
            )])),
            ok(text_body("Correction complete, await independent review.")),
        ],
        2,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &model.url);
    let cli = WorkerCli::seed(&board, &mut setup).await;
    assert!(cli
        .worker("enroll")
        .output()
        .await
        .unwrap()
        .status
        .success());
    board.seen.lock().unwrap().expected = worker_ready_goal_reads(3)
        .into_iter()
        .chain([current(epic("in_review", 4))])
        .collect();
    let mut first = cli.start().await;
    let limit = std::time::Duration::from_secs(5);
    tokio::time::timeout(limit, held).await.unwrap().unwrap();
    let file = setup.workspace().join("restore-record.txt");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "one recorded change"
    );
    let old_mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
    assert!(cli.worker("drain").output().await.unwrap().status.success());
    release.send(()).unwrap();
    assert!(tokio::time::timeout(limit, first.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    assert!(
        cli.worker("resume")
            .output()
            .await
            .unwrap()
            .status
            .success(),
        "rearm without launching"
    );

    let journal = setup.session_path(&cli.session);
    let captured = dir.path().join("archive-copy");
    let recorded = std::fs::read(&journal).unwrap();
    let verify_record = |home: &std::path::Path| {
        let store = soulsteads_harness::journal::SessionStore::new(home, "tester");
        let events = store.records(&cli.session).unwrap();
        let state = soulsteads_harness::journal::goals::progress(&events)
            .unwrap()
            .unwrap();
        assert_eq!((state.requests_reserved, state.tools_reserved), (3, 1));
        assert_eq!(events.iter().filter(|e| matches!(
            e, soulsteads_harness::journal::Record::ToolAttempt { name, .. } if name == "write_file"
        )).count(), 1);
    };
    verify_record(&cli.home);
    copy_stopped_fixture_home(&cli.home, &captured);

    // An armed archive opened under a different canonical home can be read,
    // but cannot authorize dispatch.
    let recovered = WorkerCli {
        home: captured.clone(),
        config: cli.config.clone(),
        session: cli.session.clone(),
    };
    let inspect = WorkerCli::command(&recovered.home, &recovered.config)
        .args(["show", &recovered.session])
        .output()
        .await
        .unwrap();
    assert!(inspect.status.success(), "{inspect:?}");
    let refused = recovered
        .worker("run")
        .args(["--wait-seconds", "1"])
        .output()
        .await
        .unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stdout).contains("configured worker policy changed"),
        "{refused:?}"
    );
    verify_record(&recovered.home);

    // Restoring into the original path can resurrect old armed control
    // state. Stop the owner first, then cancel the restored enrollment
    // offline before opening any dispatcher.
    assert!(cli
        .worker("cancel")
        .output()
        .await
        .unwrap()
        .status
        .success());
    let parked = dir.path().join("parked-original");
    std::fs::rename(&cli.home, &parked).unwrap();
    copy_stopped_fixture_home(&captured, &cli.home);
    let before = cli.worker("status").output().await.unwrap();
    let before: Value = serde_json::from_slice(&before.stdout).unwrap();
    assert_eq!(before["enrollment"]["mode"], "armed");
    assert!(cli
        .worker("cancel")
        .output()
        .await
        .unwrap()
        .status
        .success());
    let after = cli.worker("status").output().await.unwrap();
    let after: Value = serde_json::from_slice(&after.stdout).unwrap();
    assert_eq!(after["enrollment"]["mode"], "cancelled");
    let stopped = cli
        .worker("run")
        .args(["--wait-seconds", "1"])
        .output()
        .await
        .unwrap();
    assert_eq!(stopped.status.code(), Some(4), "{stopped:?}");
    assert!(!cli
        .worker("resume")
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert_eq!(std::fs::read(&journal).unwrap(), recorded);
    verify_record(&cli.home);
    assert_eq!(model.requests.lock().unwrap().len(), 3);
    assert_eq!(board.seen.lock().unwrap().requests.len(), 4);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "one recorded change"
    );
    assert_eq!(
        std::fs::metadata(&file).unwrap().modified().unwrap(),
        old_mtime
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_restart_keeps_a_known_write_and_never_dispatches_it_again() {
    worker_restart(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn worker_restart_refuses_an_ambiguous_effect_before_verification_or_dispatch() {
    worker_restart(true).await;
}

async fn worker_restart(ambiguous: bool) {
    let workboard = board(vec![current(epic("in_review", 2))]).await;
    let (model, held, _release) = start_with_response_gate(
        vec![
            ok(text_body("Await the review.")),
            ok(calls_body(&[(
                "one-write",
                "write_file",
                r#"{"path":"record.txt","content":"written once"}"#,
            )])),
            ok(text_body("Held after the recorded effect.")),
        ],
        2,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &model.url);
    let cli = WorkerCli::seed(&workboard, &mut setup).await;
    assert!(cli
        .worker("enroll")
        .output()
        .await
        .unwrap()
        .status
        .success());
    workboard.seen.lock().unwrap().expected = [
        (
            "DEMO-1",
            StatusCode::OK,
            detail(epic("in_progress", 3), vec![ready_child()]),
            None,
        ),
        (
            "DEMO-2",
            StatusCode::OK,
            detail(ready_child(), vec![]),
            None,
        ),
    ]
    .into();
    let mut worker = cli.start().await;
    tokio::time::timeout(std::time::Duration::from_secs(5), held)
        .await
        .unwrap()
        .unwrap();
    worker.kill().await.unwrap();
    worker.wait().await.unwrap();
    let file = setup.workspace().join("record.txt");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "written once");
    let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
    let journal = setup.session_path(&cli.session);
    let original = std::fs::read_to_string(&journal).unwrap();
    if ambiguous {
        // Leave exactly the durable journal prefix of an unacknowledged tool
        // attempt; the on-disk effect itself is independently known to the test.
        let prefix = original
            .lines()
            .take_while(|l| serde_json::from_str::<Value>(l).unwrap()["kind"] != "tool_result")
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&journal, &prefix).unwrap();
        let out = cli.worker("run").output().await.unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("ambiguous effects"));
        assert_eq!(std::fs::read_to_string(&journal).unwrap(), prefix);
        assert_eq!(workboard.seen.lock().unwrap().requests.len(), 3);
    } else {
        workboard.seen.lock().unwrap().expected = [current(epic("done", 4))].into();
        let out = cli.worker("run").output().await.unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("goal_verified"));
        assert!(std::fs::read_to_string(&journal)
            .unwrap()
            .starts_with(&original));
        assert_eq!(workboard.seen.lock().unwrap().requests.len(), 4);
    }
    assert_eq!(model.requests.lock().unwrap().len(), 3);
    assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), mtime);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "written once");
    let store = soulsteads_harness::journal::SessionStore::new(&cli.home, "tester");
    let records = store.records(&cli.session).unwrap();
    let goal = soulsteads_harness::journal::goals::progress(&records)
        .unwrap()
        .unwrap();
    assert_eq!(
        (goal.requests_reserved, goal.tools_reserved),
        (if ambiguous { 2 } else { 3 }, 1)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn draining_waits_for_an_admitted_turn_and_cannot_rearm_early() {
    active_worker_control(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_interrupts_an_admitted_turn_without_another_request() {
    active_worker_control(true).await;
}

async fn active_worker_control(cancel: bool) {
    let workboard = board(vec![current(epic("in_review", 2))]).await;
    let (model, held, release) = start_with_response_gate(
        vec![
            ok(text_body("Await review.")),
            ok(text_body("Current turn is complete.")),
        ],
        1,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &model.url);
    let cli = WorkerCli::seed(&workboard, &mut setup).await;
    assert!(cli
        .worker("enroll")
        .output()
        .await
        .unwrap()
        .status
        .success());
    let mut steps = vec![
        (
            "DEMO-1",
            StatusCode::OK,
            detail(epic("in_progress", 3), vec![ready_child()]),
            None,
        ),
        (
            "DEMO-2",
            StatusCode::OK,
            detail(ready_child(), vec![]),
            None,
        ),
    ];
    if !cancel {
        steps.push(current(epic("in_review", 4)));
    }
    workboard.seen.lock().unwrap().expected = steps.into();
    let mut worker = cli.start().await;
    tokio::time::timeout(std::time::Duration::from_secs(5), held)
        .await
        .unwrap()
        .unwrap();
    let result = cli
        .worker(if cancel { "cancel" } else { "drain" })
        .output()
        .await
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    if !cancel {
        assert!(
            worker.try_wait().unwrap().is_none(),
            "drain must not interrupt the admitted turn"
        );
        let early = cli.worker("resume").output().await.unwrap();
        assert!(!early.status.success());
        assert!(String::from_utf8_lossy(&early.stdout).contains("session_locked"));
        release.send(()).unwrap();
    }
    let status = tokio::time::timeout(std::time::Duration::from_secs(6), worker.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.code(), Some(if cancel { 4 } else { 0 }));
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    let seen = workboard.seen.lock().unwrap();
    assert!(
        seen.expected.is_empty(),
        "remaining board reads: {:?}",
        seen.expected
    );
    assert_eq!(seen.requests.len(), if cancel { 3 } else { 4 });
}

#[tokio::test(flavor = "multi_thread")]
async fn incomplete_private_enrollment_does_not_change_a_readable_journal() {
    let workboard = board(vec![current(epic("in_review", 2))]).await;
    let model = start(vec![ok(text_body("Await review."))]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &model.url);
    let cli = WorkerCli::seed(&workboard, &mut setup).await;
    let journal = setup.session_path(&cli.session);
    let bytes = std::fs::read(&journal).unwrap();
    assert!(cli
        .worker("enroll")
        .output()
        .await
        .unwrap()
        .status
        .success());
    std::fs::write(journal.with_extension("worker.json"), b"{\"version\":").unwrap();
    let run = cli.worker("run").output().await.unwrap();
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stdout).contains("invalid enrollment"));
    let legacy = WorkerCli::command(&cli.home, &cli.config)
        .args(["show", &cli.session])
        .output()
        .await
        .unwrap();
    assert!(legacy.status.success(), "{legacy:?}");
    assert_eq!(std::fs::read(&journal).unwrap(), bytes);
    assert_eq!(workboard.seen.lock().unwrap().requests.len(), 1);
    assert_eq!(model.requests.lock().unwrap().len(), 1);
}
