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
    sync::{Arc, Mutex},
};
use tokio::process::Command;

struct Board {
    url: String,
    seen: Arc<Mutex<Seen>>,
}
struct Seen {
    expected: VecDeque<(&'static str, StatusCode, Value, Option<&'static str>)>,
    requests: Vec<String>,
}

async fn board(steps: Vec<(&'static str, StatusCode, Value, Option<&'static str>)>) -> Board {
    let seen = Arc::new(Mutex::new(Seen {
        expected: steps.into(),
        requests: vec![],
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
    let mut seen = seen.lock().unwrap();
    seen.requests.push(key.clone());
    let (expected, status, body, age) = seen
        .expected
        .pop_front()
        .expect("unexpected Workboard read");
    assert_eq!(key, expected);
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
        let (_, events, _) = run(&workboard, &model, true, false, "").await;
        assert!(terminal(&events)["reason"]
            .as_str()
            .unwrap()
            .starts_with("goal_inconclusive_reply"));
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
