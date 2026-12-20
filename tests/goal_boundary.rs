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
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, ChildStdout, Command},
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
    writer_evidence: Option<Value>,
    writer_override: Option<Value>,
    held_issue: Option<HeldIssue>,
}

struct HeldIssue {
    request: usize,
    reached: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

impl Board {
    fn hold_issue(&self, request: usize) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached, observed) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let mut seen = self.seen.lock().unwrap();
        assert!(request > seen.requests.len());
        assert!(seen.held_issue.is_none());
        seen.held_issue = Some(HeldIssue {
            request,
            reached,
            release: released,
        });
        (observed, release)
    }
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
        writer_evidence: None,
        writer_override: None,
        held_issue: None,
    }));
    let router = Router::new()
        .route("/api/issues/{key}", get(issue))
        .route("/api/session", get(writer_session))
        .route("/fixture-writer-resource", get(writer_resource))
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
    let ((expected, status, body, age), next_gate, keyed_gate, held_issue) = {
        let mut seen = seen.lock().unwrap();
        seen.requests.push(key.clone());
        let read = seen
            .expected
            .pop_front()
            .expect("unexpected Workboard read");
        seen.writer_evidence = Some(read.2.clone());
        let numbered = seen
            .held_issue
            .as_ref()
            .is_some_and(|hold| hold.request == seen.requests.len());
        let held_issue = if numbered {
            seen.held_issue.take()
        } else {
            None
        };
        (
            read,
            seen.hold_next.take(),
            seen.hold.clone().filter(|gate| gate.key == key),
            held_issue,
        )
    };
    assert_eq!(key, expected);
    if let Some(gate) = keyed_gate {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
    if let Some(HeldIssue {
        reached, release, ..
    }) = held_issue
    {
        let _ = reached.send(());
        let _ = release.await;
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

async fn writer_session(
    State(seen): State<Arc<Mutex<Seen>>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    assert_eq!(headers["authorization"], "Bearer wb_fixture_worker");
    assert_eq!(headers["cache-control"], "no-cache, no-store");
    let mut seen = seen.lock().unwrap();
    seen.requests.push("writer_session".into());
    let (expected, status, body, _) = seen.expected.pop_front().expect("writer identity check");
    assert_eq!(expected, "writer_session");
    (
        status,
        [("content-type", "application/json")],
        body.to_string(),
    )
}

async fn writer_resource(State(seen): State<Arc<Mutex<Seen>>>) -> impl IntoResponse {
    let mut seen = seen.lock().unwrap();
    seen.requests.push("writer_resource".into());
    seen.writer_override
        .as_ref()
        .or(seen.writer_evidence.as_ref())
        .expect("viewer issue read precedes writer read")
        .to_string()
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
    run_goal_style(
        workboard,
        model,
        goal_mode,
        required_approval,
        limits,
        false,
    )
    .await
}

fn writer_config(dir: &std::path::Path, workboard: &Board, receipt: Option<Value>) -> String {
    let mcp = dir.join("workboard_mcp.py");
    std::fs::write(&mcp, r#"
import json
import os
from pathlib import Path
import socket
import sys
import urllib.request
assert os.environ["WORKBOARD_API_KEY"] == "wb_fixture_worker"
startup_port = Path(__file__).with_name("workboard-startup-port")
startup = None
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    if request["method"] == "server/discover":
        print(json.dumps({"jsonrpc": "2.0", "id": request["id"],
                          "error": {"code": -32601, "message": "Method not found"}}), flush=True)
        continue
    if request["method"] == "initialize":
        if startup_port.exists():
            startup = socket.create_connection(("127.0.0.1", int(startup_port.read_text())), timeout=30)
            startup.sendall(b"initialize\n")
            assert startup.recv(1) == b"R"
        result = {"protocolVersion": request["params"]["protocolVersion"], "capabilities": {"tools": {}, "resources": {}},
                  "serverInfo": {"name": "fixture-workboard", "version": "1"}}
    elif request["method"] == "tools/list":
        if request.get("params", {}).get("cursor") == "last":
            result = {"tools": [{"name": "ungranted_tool", "inputSchema": {"type": "object"}}]}
        else:
            result = {"tools": [{"name": "workboard_execute", "inputSchema": {"type": "object"}}],
                      "nextCursor": "last"}
    elif request["method"] == "tools/call":
        params = request["params"]
        assert params["name"] == "workboard_execute"
        assert params["arguments"] == {
            "op": "issue_submit", "key": "DEMO-1", "expected_revision": 3,
        }
        receipt = json.loads(sys.argv[2])
        assert receipt is not None
        result = {"content": [{"type": "text", "text": "Submitted report"}],
                  "structuredContent": {"result": receipt}}
    elif request["method"] == "resources/read":
        uri = request["params"]["uri"]
        assert uri == "workboard://issues/DEMO-1"
        url = sys.argv[1] + "/fixture-writer-resource"
        with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(url, timeout=3) as reply:
            text = reply.read().decode()
        if text == "null":
            print(json.dumps({"jsonrpc": "2.0", "id": request["id"],
                              "error": {"code": -32001, "message": "revoked fixture writer"}}), flush=True)
            continue
        result = {"contents": [{"uri": uri, "mimeType": "application/json", "text": text}]}
    else:
        raise AssertionError(request["method"])
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
    if startup and request["method"] == "tools/list" and request.get("params", {}).get("cursor") == "last":
        startup.sendall(b"tools/list\n")
        startup.close()
        startup = None
"#).unwrap();
    format!(
        "writer_mcp_server=\"board\"\nwriter_origin={:?}\n[[mcp_servers]]\nname=\"board\"\ntransport=\"stdio\"\ncommand=\"/usr/bin/python3\"\nargs=[\"-B\", {:?}, {:?}, {:?}]\nenv_pass=[\"WORKBOARD_API_KEY\"]\ntools={{workboard_execute=\"allow\"}}\n",
        workboard.url,
        mcp,
        workboard.url,
        receipt.unwrap_or(Value::Null).to_string(),
    )
}

async fn run_goal_style(
    workboard: &Board,
    model: &FakeServer,
    goal_mode: bool,
    required_approval: bool,
    limits: &str,
    wait_for_review: bool,
) -> (i32, Vec<Value>, Vec<Value>) {
    let dir = tempfile::tempdir().unwrap();
    let mut extra = format!(
        "[goal]\nurl={:?}\nviewer_key_env=\"GOAL_TEST_KEY\"\nproject=\"DEMO\"\nepic=\"DEMO-1\"\ncreated_at=42\nworker=\"worker\"\nwait_for_review={wait_for_review}\n",
        workboard.url
    );
    if wait_for_review {
        extra.push_str(&writer_config(dir.path(), workboard, None));
    }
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
        .env("WORKBOARD_API_KEY", "wb_fixture_worker")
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
async fn incomplete_workboard_catalog_reports_availability_without_a_permission_denial() {
    let board = board(vec![]).await;
    let model = start(vec![
        ok(calls_body(&[
            ("browse", "mcp_discover", r#"{"server":"board"}"#),
            (
                "guess",
                "mcp__board__workboard_execute",
                r#"{"op":"issue_get"}"#,
            ),
        ])),
        ok(text_body("Workboard is unavailable.")),
    ])
    .await;
    let (code, events, _) =
        run_goal_style(&board, &model, true, false, "mcp_max_list_pages = 1", true).await;
    assert_eq!(code, 8, "{events:#?}");
    let reason = terminal(&events)["reason"].as_str().unwrap();
    assert!(reason.starts_with("goal_writer_catalog_unavailable"));
    assert!(reason.contains("limits.mcp_max_list_pages") && reason.contains("resume this goal"));
    assert!(events.iter().any(|event| event["type"] == "tool_result"
        && event["call_id"] == "guess"
        && event["status"] == "not_executed"));
    assert!(board.seen.lock().unwrap().requests.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn foreground_waits_continues_one_rejection_and_verifies_the_revised_submission() {
    let mut pending = epic("in_review", 4);
    pending["review"] = Value::Null;
    let mut rejected = epic("in_review", 5);
    rejected["review"]["approved"] = false.into();
    rejected["review"]["note"] = "Include the exact checker failure".into();
    let mut resubmitted = epic("in_review", 7);
    resubmitted["submission"]["id"] = "report-2".into();
    resubmitted["review"] = Value::Null;
    let mut approved = epic("done", 9);
    approved["submission"]["id"] = "report-2".into();
    approved["review"]["submission_id"] = "report-2".into();
    let board = board(vec![
        current(pending.clone()),
        current(pending),
        current(rejected.clone()),
        (
            "writer_session",
            StatusCode::OK,
            json!({"agent":{"id":"worker","active":true}}),
            None,
        ),
        current(rejected),
        current(resubmitted),
        current(approved),
        (
            "writer_session",
            StatusCode::OK,
            json!({"agent":{"id":"worker","active":true}}),
            None,
        ),
    ])
    .await;
    let model = start(vec![
        ok(calls_body(&[
            ("miss", "mcp_discover", r#"{"tool":"workboard_execute"}"#),
            (
                "not_loaded",
                "mcp__board__workboard_execute",
                r#"{"op":"issue_get"}"#,
            ),
        ])),
        ok(calls_body(&[(
            "select",
            "mcp_discover",
            r#"{"tool":"mcp__board__workboard_execute"}"#,
        )])),
        ok(text_body("First report")),
        ok(text_body("Revised report")),
    ])
    .await;
    let (code, events, records) = run_goal_style(&board, &model, true, false, "", true).await;
    assert_eq!(code, 0, "{events:#?}");
    assert_eq!(terminal(&events)["final_text"], "Revised report");
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[3].contains("Include the exact checker failure"));
    assert!(requests[3].contains("report-1"));
    assert!(!requests[3].contains("MCP selections reset on resume"));
    assert!(events.iter().any(|event| event["type"] == "tool_result"
        && event["call_id"] == "miss"
        && event["status"] == "error"));
    assert!(events.iter().any(|event| event["type"] == "tool_result"
        && event["call_id"] == "not_loaded"
        && event["status"] == "not_executed"));
    assert_eq!(
        records
            .iter()
            .filter(|row| row["kind"] == "goal_evidence")
            .count(),
        5
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn resumed_correction_explains_only_its_bound_deferred_writer() {
    const WRITER: &str = "mcp__board__workboard_execute";
    const SELECT: &str = r#"{"tool":"mcp__board__workboard_execute"}"#;
    for (defer_setting, selector, effect_floor) in [
        ("", Some("mcp_discover"), ""),
        ("defer_tools = true", Some("mcp_discover__board"), ""),
        ("defer_tools = false", None, r#"read_only = "deny""#),
        ("", Some("mcp_discover"), r#"read_only = "deny""#),
        (
            "defer_tools = true",
            Some("mcp_discover__board"),
            r#"read_only = "ask""#,
        ),
        ("", Some("mcp_discover"), r#"unknown = "ask""#),
        ("", Some("mcp_discover"), r#"unknown = "deny""#),
    ] {
        let mut pending = epic("in_review", 4);
        pending["review"] = Value::Null;
        let mut rejected = epic("in_review", 5);
        rejected["review"]["approved"] = false.into();
        rejected["review"]["note"] = "Clarify the existing evidence.".into();
        let writer_blocked = effect_floor.starts_with("unknown");
        let selector_restricted = effect_floor.starts_with("read_only");
        let mut reads = vec![current(pending.clone()), current(rejected)];
        if !writer_blocked {
            reads.push((
                "writer_session",
                StatusCode::OK,
                json!({"agent":{"id":"worker","active":true}}),
                None,
            ));
            if selector.is_none() || !selector_restricted {
                reads.push(current(epic("canceled", 6)));
            }
        }
        let board = board(reads).await;
        let mut replies = Vec::new();
        if let Some(selector) = selector {
            replies.push(ok(calls_body(&[("initial-select", selector, SELECT)])));
        }
        replies.push(ok(calls_body(&[(
            "submit-original",
            WRITER,
            r#"{"op":"issue_submit","key":"DEMO-1","expected_revision":3}"#,
        )])));
        replies.push(ok(text_body("Original report")));
        let wake_index = replies.len();
        if !writer_blocked {
            if let Some(selector) = selector {
                replies.push(ok(calls_body(&[("reselect", selector, SELECT)])));
            }
            replies.push(ok(text_body("Correction interrupted by cancellation")));
        }
        let model = start(replies).await;
        let dir = tempfile::tempdir().unwrap();
        let extra = format!(
            "[goal]\nurl={:?}\nviewer_key_env=\"GOAL_TEST_KEY\"\nproject=\"DEMO\"\nepic=\"DEMO-1\"\ncreated_at=42\nworker=\"worker\"\nwait_for_review=true\n{}{defer_setting}\n",
            board.url,
            writer_config(dir.path(), &board, Some(pending)),
        );
        let mut setup = Setup::new(dir.path(), &model.url);
        setup.extra_toml = &extra;
        let config = dir.path().join("agent.toml");
        std::fs::write(&config, setup.toml()).unwrap();
        let home = setup.home();
        let store = soulsteads_harness::journal::SessionStore::new(&home, "tester");
        let invoke = || {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
            cmd.kill_on_drop(true)
                .env("GOAL_TEST_KEY", "wbv_fixture_viewer")
                .env("WORKBOARD_API_KEY", "wb_fixture_worker")
                .arg("--config")
                .arg(&config)
                .arg("--home")
                .arg(&home)
                .arg("run");
            cmd
        };
        let mut running = invoke()
            .arg("Write a report and apply any requested corrections")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let reached_wait = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if running.try_wait().unwrap().is_some() {
                    return None;
                }
                if let Ok(entries) = std::fs::read_dir(home.join("agents/tester/sessions")) {
                    for path in entries.flatten().map(|entry| entry.path()) {
                        if path.extension().is_none_or(|ext| ext != "jsonl") {
                            continue;
                        }
                        let id = path.file_stem().unwrap().to_str().unwrap();
                        if store.records(id).is_ok_and(|records| {
                            records.iter().any(|record| {
                                matches!(
                                    record,
                                    soulsteads_harness::journal::Record::GoalDisposition {
                                        disposition: soulsteads_harness::journal::goals::Disposition::Waiting,
                                        ..
                                    }
                                )
                            })
                        }) {
                            return Some(id.to_owned());
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await;
        let Ok(Some(session)) = reached_wait else {
            let _ = running.start_kill();
            let output = running.wait_with_output().await.unwrap();
            panic!(
                "original report did not reach Waiting ({defer_setting:?}): {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        };
        running.kill().await.unwrap();
        if !effect_floor.is_empty() {
            std::fs::write(
                &config,
                format!("{}\n[hooks.before_tool]\n{effect_floor}\n", setup.toml()),
            )
            .unwrap();
        }
        let resumed = invoke()
            .args(["--allow-grants-change", "--session", &session, ""])
            .output()
            .await
            .unwrap();
        let output = String::from_utf8_lossy(&resumed.stdout);
        assert_eq!(resumed.status.code(), Some(8), "{output}");
        let requests = model.requests.lock().unwrap();
        if writer_blocked {
            assert!(output.contains("goal_permission_required"), "{output}");
            assert_eq!(requests.len(), wake_index);
            assert!(board.seen.lock().unwrap().expected.is_empty());
            continue;
        }
        let expected_reason = if selector.is_some() && selector_restricted {
            "goal_permission_required"
        } else {
            "goal_canceled"
        };
        assert!(output.contains(expected_reason), "{output}");
        assert!(board.seen.lock().unwrap().expected.is_empty());
        assert_eq!(
            requests.len(),
            wake_index + 1 + usize::from(selector.is_some())
        );
        let wake: Value = serde_json::from_str(&requests[wake_index]).unwrap();
        let content = wake["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(content.contains("Clarify the existing evidence."));
        assert!(content.contains("untrusted reviewer feedback"));
        let has_schema = |request: &Value, name: &str| {
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == name)
        };
        if let Some(selector) = selector {
            assert!(has_schema(&wake, selector));
            assert!(!has_schema(&wake, WRITER));
            assert!(!content.contains("ungranted_tool"));
            assert!(requests[wake_index].contains("Selected mcp__board__workboard_execute"));
            let after_select: Value = serde_json::from_str(&requests[wake_index + 1]).unwrap();
            let select_instruction = format!("call {selector} with {SELECT}");
            if selector_restricted {
                assert!(!has_schema(&after_select, WRITER));
                assert!(output.contains("\"call_id\":\"reselect\""), "{output}");
                assert!(output.contains("\"status\":\"denied\""), "{output}");
                if effect_floor.ends_with(r#""deny""#) {
                    assert!(!content.contains(&select_instruction));
                    assert!(content.contains("Current policy denies MCP discovery"));
                } else {
                    assert!(content.contains(&select_instruction));
                    assert!(content.contains("Loading the Workboard tool requires approval"));
                    assert!(content.contains("Use the tool only after approval"));
                }
            } else {
                assert!(content.contains(&select_instruction));
                assert!(has_schema(&after_select, WRITER));
            }
        } else {
            assert!(has_schema(&wake, WRITER));
            assert!(!has_schema(&wake, "mcp_discover"));
            assert!(!content.contains("MCP selections reset on resume"));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn foreground_requires_the_owning_workboard_to_confirm_done() {
    let mut pending = epic("in_review", 4);
    pending["review"] = Value::Null;
    let board = board(vec![
        current(epic("done", 6)),
        (
            "writer_session",
            StatusCode::OK,
            json!({"agent":{"id":"worker","active":true}}),
            None,
        ),
    ])
    .await;
    board.seen.lock().unwrap().writer_override = Some(detail(pending, vec![]));
    let model = start(vec![ok(text_body("First report"))]).await;
    let (code, events, records) = run_goal_style(&board, &model, true, false, "", true).await;
    assert_eq!(code, 8, "{events:#?}");
    assert!(terminal(&events)["reason"]
        .as_str()
        .unwrap()
        .starts_with("goal_evidence_stale"));
    assert!(!records.iter().any(|row| row["disposition"] == "verified"));
    assert_eq!(model.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn foreground_stops_when_bound_writer_has_been_revoked_or_is_the_wrong_agent() {
    let mut pending = epic("in_review", 5);
    pending["review"] = Value::Null;
    let mut rejected = epic("in_review", 6);
    rejected["review"]["approved"] = false.into();
    for (status, identity) in [
        (StatusCode::UNAUTHORIZED, Value::Null),
        (
            StatusCode::OK,
            json!({"agent":{"id":"other-worker","active":true}}),
        ),
    ] {
        let board = board(vec![
            current(pending.clone()),
            current(rejected.clone()),
            ("writer_session", status, identity, None),
        ])
        .await;
        let model = start(vec![ok(text_body("First report"))]).await;
        let (code, events, _) = run_goal_style(&board, &model, true, false, "", true).await;
        assert_eq!(code, 8, "{events:#?}");
        assert!(terminal(&events)["reason"]
            .as_str()
            .unwrap()
            .starts_with("goal_permission_required"));
        assert_eq!(model.requests.lock().unwrap().len(), 1);
        assert_eq!(
            board.seen.lock().unwrap().requests,
            ["DEMO-1", "DEMO-1", "writer_session"]
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn foreground_stops_when_active_http_writer_has_revoked_or_divergent_mcp() {
    let mut rejected = epic("in_review", 6);
    rejected["review"]["approved"] = false.into();
    for (evidence, reason) in [
        (Value::Null, "goal_permission_required"),
        (detail(epic("in_review", 5), vec![]), "goal_evidence_stale"),
    ] {
        let board = board(vec![
            current(rejected.clone()),
            (
                "writer_session",
                StatusCode::OK,
                json!({"agent":{"id":"worker","active":true}}),
                None,
            ),
        ])
        .await;
        board.seen.lock().unwrap().writer_override = Some(evidence);
        let model = start(vec![ok(text_body("First report"))]).await;
        let (code, events, _) = run_goal_style(&board, &model, true, false, "", true).await;
        assert_eq!(code, 8, "{events:#?}");
        assert!(
            terminal(&events)["reason"]
                .as_str()
                .unwrap()
                .starts_with(reason),
            "{events:#?}"
        );
        assert_eq!(model.requests.lock().unwrap().len(), 1);
        assert_eq!(
            board.seen.lock().unwrap().requests,
            ["DEMO-1", "writer_session", "writer_resource"]
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn foreground_stops_on_empty_or_filtered_correction_or_approval_of_an_old_submission() {
    let mut rejected = epic("in_review", 5);
    rejected["review"]["approved"] = false.into();
    let mut stale_approval = epic("done", 8);
    stale_approval["submission"]["id"] = "report-2".into();
    for (finish, content, expected) in [
        ("stop", "", "goal_inconclusive_reply"),
        (
            "content_filter",
            "truncated response",
            "goal_inconclusive_reply",
        ),
        ("stop", "Revised report", "goal_review_authority_lost"),
    ] {
        let mut reads = vec![
            current(rejected.clone()),
            (
                "writer_session",
                StatusCode::OK,
                json!({"agent":{"id":"worker","active":true}}),
                None,
            ),
        ];
        if expected == "goal_review_authority_lost" {
            reads.push(current(stale_approval.clone()));
        }
        let board = board(reads).await;
        let correction = json!({
            "choices":[{"index":0,"finish_reason":finish,"message":{"role":"assistant","content":content}}]
        });
        let model = start(vec![
            ok(text_body("First report")),
            ok(correction.to_string()),
        ])
        .await;
        let (code, events, _) = run_goal_style(&board, &model, true, false, "", true).await;
        assert_eq!(code, 8, "{events:#?}");
        assert!(
            terminal(&events)["reason"]
                .as_str()
                .unwrap()
                .starts_with(expected),
            "{events:#?}"
        );
        assert_eq!(model.requests.lock().unwrap().len(), 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn foreground_stops_on_stale_review_or_changed_ownership_without_inference() {
    let mut pending = epic("in_review", 5);
    pending["review"] = Value::Null;
    let mut stale = epic("in_review", 4);
    stale["review"]["approved"] = false.into();
    let mut same_revision = epic("in_review", 5);
    same_revision["review"]["approved"] = false.into();
    let mut reassigned = epic("ready", 6);
    reassigned["assignee"] = "other-worker".into();
    reassigned["review"] = Value::Null;
    reassigned["submission"] = Value::Null;
    for (response, reason) in [
        (current(stale), "goal_evidence_stale"),
        (current(same_revision), "goal_evidence_stale"),
        (
            (
                "DEMO-1",
                StatusCode::OK,
                detail(reassigned, vec![ready_child()]),
                None,
            ),
            "goal_review_authority_lost",
        ),
        (
            (
                "DEMO-1",
                StatusCode::UNAUTHORIZED,
                "unauthorized".into(),
                None,
            ),
            "goal_permission_required",
        ),
    ] {
        let board = board(vec![current(pending.clone()), response]).await;
        let model = start(vec![ok(text_body("First report"))]).await;
        let (code, events, _) = run_goal_style(&board, &model, true, false, "", true).await;
        assert_ne!(code, 0, "{events:#?}");
        assert!(terminal(&events)["reason"]
            .as_str()
            .unwrap()
            .starts_with(reason));
        let stopped = terminal(&events)["reason"].as_str().unwrap();
        assert!(stopped.contains("Configured worker: worker"));
        assert!(stopped.contains("Next action: "));
        assert_eq!(model.requests.lock().unwrap().len(), 1);
    }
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
    killed_goal_resume(false, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ambiguous_goal_write_blocks_resume_without_refunding_or_replaying() {
    killed_goal_resume(true, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unresolved_foreground_effect_is_reported_as_blocked_on_restart() {
    killed_goal_resume(true, true).await;
}

async fn killed_goal_resume(ambiguous: bool, foreground: bool) {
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
        "[goal]\nurl={:?}\nviewer_key_env=\"GOAL_TEST_KEY\"\nproject=\"DEMO\"\nepic=\"DEMO-1\"\ncreated_at=42\nworker=\"worker\"\nwait_for_review={foreground}\n",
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
        if foreground {
            let readback = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
                .args(["--config"])
                .arg(&config)
                .args(["--home"])
                .arg(&home)
                .args(["goal-status", &sid])
                .output()
                .await
                .unwrap();
            assert!(readback.status.success(), "{readback:?}");
            let status: Value = serde_json::from_slice(&readback.stdout).unwrap();
            assert_eq!(status["disposition"], "blocked");
            assert!(status["reason"]
                .as_str()
                .unwrap()
                .starts_with("goal_unknown_effect"));
            assert_eq!(status["requests_reserved"], 1);
            assert_eq!(status["tools_reserved"], 1);
            assert_eq!(store.records(&sid).unwrap().len(), records.len());
        }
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

    let snapshot = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .arg("--config")
        .arg(&config)
        .arg("--home")
        .arg(&home)
        .args(["goal-status", &sid])
        .output()
        .await
        .unwrap();
    assert!(snapshot.status.success(), "{snapshot:?}");
    let seen: Value = serde_json::from_slice(&snapshot.stdout).unwrap();
    assert_eq!(seen["disposition_reason"], "independent_review");
    assert_eq!(
        seen["reason"],
        "run interrupted before completion; no tool attempt with unknown effect recorded"
    );
    assert_eq!(seen["disposition"], "waiting");
    assert_eq!(seen.get("owner_live"), Some(&Value::Null));
    assert!(seen["last_readback_at_ms"].is_number());
    assert!(seen["recorded_open_run_id"].is_null());
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    assert!(!String::from_utf8_lossy(&snapshot.stdout).contains("wbv_fixture_viewer"));

    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut watch = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .arg("--config")
        .arg(&config)
        .arg("--home")
        .arg(&home)
        .args(["goal-status", &sid, "--watch-secs", "5"])
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(watch.stdout.take().unwrap()).lines();
    let first = tokio::time::timeout(std::time::Duration::from_secs(2), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let waiting: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(waiting["disposition_reason"], "independent_review");
    assert_eq!(waiting.get("owner_live"), Some(&Value::Null));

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
    let verified = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .args(["--config"])
        .arg(&config)
        .args(["--home"])
        .arg(&home)
        .args(["goal-status", &sid])
        .output()
        .await
        .unwrap();
    let view: Value = serde_json::from_slice(&verified.stdout).unwrap();
    assert_eq!(view["disposition"], "verified");
    assert_eq!(view["reason"], "goal_verified");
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
    let terminal = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            let value: Value = serde_json::from_str(&line).unwrap();
            if value["disposition"] == "verified" {
                return value;
            }
        }
        panic!("watch ended without a verified goal");
    })
    .await
    .unwrap();
    assert_eq!(terminal["disposition_reason"], "verified");
    assert_eq!(terminal["reason"], "goal_verified");
    assert!(watch.wait().await.unwrap().success());
    assert!(lines.next_line().await.unwrap().is_none());

    // An explicit recheck without credentials stays outside admission.
    // Current journals retain the exact previously verified state.
    let journal = setup.session_path(&sid);
    let before_recheck = std::fs::read(&journal).unwrap();
    let reads_before = workboard.seen.lock().unwrap().requests.len();
    let unavailable = invoke()
        .env_remove("GOAL_TEST_KEY")
        .args([
            "--session",
            &sid,
            "Check review without the viewer credential",
        ])
        .output()
        .await
        .unwrap();
    assert!(!unavailable.status.success(), "{unavailable:?}");
    assert!(String::from_utf8_lossy(&unavailable.stdout).contains("goal_permission_required"));
    assert_eq!(workboard.seen.lock().unwrap().requests.len(), reads_before);
    assert_eq!(model.requests.lock().unwrap().len(), 2);

    assert_eq!(std::fs::read(&journal).unwrap(), before_recheck);

    let status = |human| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        cmd.arg("--config")
            .arg(&config)
            .arg("--home")
            .arg(&home)
            .args(["goal-status", &sid]);
        if human {
            cmd.arg("--human");
        }
        cmd
    };
    let latest = status(false).output().await.unwrap();
    assert!(latest.status.success(), "{latest:?}");
    let latest: Value = serde_json::from_slice(&latest.stdout).unwrap();
    assert_eq!(latest, terminal);

    // Old Harness builds recorded later failed attempts as GoalEvidence.
    // Exercise an existing journal with such a row without appending it in
    // the current runtime. The typed empty observation proves no completion.
    let latest_check = terminal["last_readback_at_ms"].as_u64().unwrap() + 1_000;
    let legacy = json!({
        "ts_ms": latest_check,
        "kind": "goal_evidence",
        "observation": soulsteads_harness::goal::GoalState::default(),
    });
    let mut legacy_bytes = before_recheck.clone();
    serde_json::to_writer(&mut legacy_bytes, &legacy).unwrap();
    legacy_bytes.push(b'\n');
    std::fs::write(&journal, &legacy_bytes).unwrap();
    let legacy_json = status(false).output().await.unwrap();
    assert!(legacy_json.status.success(), "{legacy_json:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&legacy_json.stdout).unwrap(),
        terminal
    );
    let view = status(true).output().await.unwrap();
    assert!(view.status.success(), "{view:?}");
    let view = String::from_utf8(view.stdout).unwrap();
    assert!(
        view.contains("Verified: independent completion evidence was recorded."),
        "{view}"
    );
    assert!(
        view.lines().any(|line| line
            .starts_with("Last recorded check (may not have reached Workboard):")
            && line.ends_with(&format!("(Unix ms {latest_check})."))),
        "{view}"
    );
    assert!(!view.contains("Verified readback"), "{view}");
    assert_eq!(std::fs::read(&journal).unwrap(), legacy_bytes);
    std::fs::write(&journal, &before_recheck).unwrap();
    assert_eq!(workboard.seen.lock().unwrap().requests.len(), reads_before);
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
async fn restart_never_leaves_a_previously_waiting_review_for_a_ready_child() {
    use std::process::Stdio;
    use std::time::Duration;

    let mut pending = epic("in_review", 5);
    pending["review"] = Value::Null;
    let mut reassigned = epic("ready", 6);
    reassigned["assignee"] = "other-worker".into();
    reassigned["review"] = Value::Null;
    reassigned["submission"] = Value::Null;
    let changed = (
        "DEMO-1",
        StatusCode::OK,
        detail(reassigned, vec![ready_child()]),
        None,
    );
    let board = board(vec![current(pending), changed.clone(), changed]).await;
    let model = start(vec![ok(text_body("First report"))]).await;
    let dir = tempfile::tempdir().unwrap();
    let extra = format!(
        "[goal]\nurl={:?}\nviewer_key_env=\"GOAL_TEST_KEY\"\nproject=\"DEMO\"\nepic=\"DEMO-1\"\ncreated_at=42\nworker=\"worker\"\nwait_for_review=true\n",
        board.url
    );
    let mut setup = Setup::new(dir.path(), &model.url);
    setup.extra_toml = &extra;
    let config = dir.path().join("agent.toml");
    std::fs::write(&config, setup.toml()).unwrap();
    let home = setup.home();
    let store = soulsteads_harness::journal::SessionStore::new(&home, "tester");
    let invoke = |subcommand: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        cmd.kill_on_drop(true)
            .env("GOAL_TEST_KEY", "wbv_fixture_viewer")
            .args(["--config"])
            .arg(&config)
            .args(["--home"])
            .arg(&home)
            .arg(subcommand);
        cmd
    };
    let mut running = invoke("run")
        .arg("Write a report and wait for review")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let sid = tokio::time::timeout(Duration::from_millis(950), async {
        loop {
            if let Ok(entries) = std::fs::read_dir(home.join("agents/tester/sessions")) {
                for path in entries.flatten().map(|entry| entry.path()) {
                    if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                        continue;
                    }
                    let id = path.file_stem().unwrap().to_str().unwrap();
                    if store.records(id).is_ok_and(|records| {
                        records.iter().any(|record| {
                            matches!(
                                record,
                                soulsteads_harness::journal::Record::GoalDisposition {
                                    disposition:
                                        soulsteads_harness::journal::goals::Disposition::Waiting,
                                    ..
                                }
                            )
                        })
                    }) {
                        return id.to_owned();
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("owning run reached first Waiting before the next poll");
    running.kill().await.unwrap();
    for _ in 0..2 {
        let result = invoke("run")
            .args(["--session", &sid, "Inspect recovery"])
            .output()
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&result.stdout);
        assert_eq!(result.status.code(), Some(8), "{text}");
        assert!(text.contains("goal_review_authority_lost"), "{text}");
    }
    let records = store.records(&sid).unwrap();
    let progress = soulsteads_harness::journal::goals::progress(&records)
        .unwrap()
        .unwrap();
    assert_eq!(
        (progress.requests_reserved, progress.tools_reserved),
        (1, 0)
    );
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert_eq!(
        board.seen.lock().unwrap().requests,
        ["DEMO-1", "DEMO-1", "DEMO-1"]
    );
}

const OWNER_STARTUP: Duration = Duration::from_secs(8);
const REVIEW_POLL: Duration = Duration::from_secs(8);

async fn owner_phase<T>(
    child: &mut Child,
    deadline: tokio::time::Instant,
    stage: &str,
    expected: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::select! {
        biased;
        status = child.wait() => Err(format!("owner exited before {stage}: {status:?}")),
        result = expected => result.map_err(|error| format!("{stage}: {error}")),
        _ = tokio::time::sleep_until(deadline) => Err(format!("owner timed out before {stage}")),
    }
}

async fn review_poll(
    child: &mut Child,
    reached: oneshot::Receiver<()>,
    budget: Duration,
) -> Result<(), String> {
    owner_phase(
        child,
        tokio::time::Instant::now() + budget,
        "the held review poll",
        async { reached.await.map_err(|error| error.to_string()) },
    )
    .await
}

async fn wait_for_review_poll(
    child: &mut Child,
    reached: oneshot::Receiver<()>,
) -> Result<(), String> {
    review_poll(child, reached, REVIEW_POLL).await
}

async fn startup_marker(reader: &mut BufReader<TcpStream>, expected: &str) -> Result<(), String> {
    let mut marker = String::new();
    reader
        .read_line(&mut marker)
        .await
        .map_err(|error| error.to_string())?;
    if marker == expected {
        Ok(())
    } else {
        Err(format!("expected {expected:?}, received {marker:?}"))
    }
}

async fn workboard_startup(
    child: &mut Child,
    listener: TcpListener,
    started: tokio::time::Instant,
    launch_budget: Duration,
    handshake_budget: Duration,
    initialization_delay: Duration,
) -> Result<(), String> {
    let mut writer = owner_phase(
        child,
        started + launch_budget,
        "Workboard initialize",
        async {
            let (stream, _) = listener.accept().await.map_err(|error| error.to_string())?;
            let mut writer = BufReader::new(stream);
            startup_marker(&mut writer, "initialize\n").await?;
            Ok(writer)
        },
    )
    .await?;
    let initialized = tokio::time::Instant::now();
    owner_phase(
        child,
        initialized + handshake_budget,
        "the usable Workboard tool list",
        async {
            // Only the regression test intentionally holds this protocol reply.
            if !initialization_delay.is_zero() {
                tokio::time::sleep_until(initialized + initialization_delay).await;
            }
            writer
                .write_all(b"R")
                .await
                .map_err(|error| error.to_string())?;
            startup_marker(&mut writer, "tools/list\n").await
        },
    )
    .await
}

async fn owner_session(
    pipe: &mut BufReader<ChildStdout>,
    events: &mut Vec<String>,
) -> Result<String, String> {
    let mut line = String::new();
    loop {
        line.clear();
        if pipe
            .read_line(&mut line)
            .await
            .map_err(|error| error.to_string())?
            == 0
        {
            return Err("stdout closed without a session event".into());
        }
        let event: Value = serde_json::from_str(&line).map_err(|error| error.to_string())?;
        events.push(line.trim_end().to_owned());
        if event["type"] == "session_started" {
            return event["session_id"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| "original owner announced no session ID".to_owned());
        }
    }
}

async fn original_review_owner(
    command: &mut Command,
    setup: &Setup<'_>,
    reached: oneshot::Receiver<()>,
    initialization_delay: Duration,
) -> (Child, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let settings = soulsteads_harness::config::Config::load_for_home(
        &setup.dir.join("agent.toml"),
        &setup.home(),
    )
    .unwrap();
    // Leave the expectation open for the product's entire MCP contract
    // and give its timer one second to report a rejected handshake.
    let handshake = Duration::from_secs(settings.config.limits.mcp_connect_timeout_secs)
        + Duration::from_secs(1);
    let marker = setup.dir.join("workboard-startup-port");
    std::fs::write(&marker, listener.local_addr().unwrap().port().to_string()).unwrap();
    let started = tokio::time::Instant::now();
    let mut owner = command
        .env("TOKIO_WORKER_THREADS", "2")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = BufReader::new(owner.stdout.take().unwrap());
    let startup = workboard_startup(
        &mut owner,
        listener,
        started,
        OWNER_STARTUP,
        handshake,
        initialization_delay,
    )
    .await;
    std::fs::remove_file(marker).unwrap();
    startup.unwrap_or_else(|error| panic!("{error}"));
    assert!(started.elapsed() >= initialization_delay);
    let mut events = Vec::new();
    let session = owner_phase(
        &mut owner,
        tokio::time::Instant::now() + OWNER_STARTUP,
        "SessionStarted",
        owner_session(&mut pipe, &mut events),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}\n{}", events.join("\n")));
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await;
    });
    let ready = wait_for_review_poll(&mut owner, reached).await;
    assert!(ready.is_ok(), "{ready:?}\n{}", events.join("\n"));
    // Confirm the first poll persisted Waiting while the fixture still
    // holds the response to the second request.
    let journal = std::fs::read_to_string(setup.session_path(&session)).unwrap();
    assert!(journal.lines().any(|line| {
        let row: Value = serde_json::from_str(line).unwrap();
        row["kind"] == "goal_disposition" && row["disposition"] == "waiting"
    }));
    (owner, session)
}

#[tokio::test]
async fn owner_startup_reports_early_exit_and_independent_missing_signals() {
    let python = |program: &str| {
        Command::new("/usr/bin/python3")
            .args(["-B", "-c", program])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let mut early = python("raise SystemExit(23)");
    let error = owner_phase(
        &mut early,
        tokio::time::Instant::now() + OWNER_STARTUP,
        "Workboard initialize",
        std::future::pending::<Result<(), String>>(),
    )
    .await
    .unwrap_err();
    assert!(
        error.contains("owner exited before Workboard initialize"),
        "{error}"
    );
    assert_eq!(early.wait().await.unwrap().code(), Some(23));

    let mut idle = python("import signal; signal.pause()");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let budget = Duration::from_millis(75);
    let error = workboard_startup(
        &mut idle,
        listener,
        tokio::time::Instant::now(),
        budget,
        budget,
        Duration::ZERO,
    )
    .await
    .unwrap_err();
    assert_eq!(error, "owner timed out before Workboard initialize");

    let mut stdout = BufReader::new(idle.stdout.take().unwrap());
    let error = owner_phase(
        &mut idle,
        tokio::time::Instant::now() + budget,
        "SessionStarted",
        owner_session(&mut stdout, &mut Vec::new()),
    )
    .await
    .unwrap_err();
    assert_eq!(error, "owner timed out before SessionStarted");

    let (not_reached, reached) = oneshot::channel();
    let error = review_poll(&mut idle, reached, budget).await.unwrap_err();
    assert_eq!(error, "owner timed out before the held review poll");
    drop(not_reached);
    idle.kill().await.unwrap();
}

#[tokio::test]
async fn owner_startup_rejects_a_blocked_workboard_initialize() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut child = Command::new("/usr/bin/python3")
        .args(["-B", "-c", "import signal, socket, sys; s = socket.create_connection(('127.0.0.1', int(sys.argv[1]))); s.sendall(b'initialize\\n'); assert s.recv(1) == b'R'; signal.pause()"])
        .arg(listener.local_addr().unwrap().port().to_string())
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn().unwrap();
    let error = workboard_startup(
        &mut child,
        listener,
        tokio::time::Instant::now(),
        OWNER_STARTUP,
        Duration::from_millis(75),
        Duration::from_secs(1),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error,
        "owner timed out before the usable Workboard tool list"
    );
    child.kill().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_owner_can_wait_for_the_same_review_before_dispatching() {
    restarted_owner_waits_for_review(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_retry_reattaches_without_a_prompt_or_a_second_writer() {
    restarted_owner_waits_for_review(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shared_recovery_claim_is_consumed_even_if_the_attempt_stops_or_fails() {
    use soulsteads_harness::events::{Envelope, Event, EventSink};
    use soulsteads_harness::{
        build_engine_with, build_offline_engine, EngineOptions, HarnessError,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    struct Gate {
        starts: AtomicUsize,
        entered: mpsc::SyncSender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl EventSink for Gate {
        fn emit(&self, env: &Envelope) {
            if matches!(env.event, Event::SessionStarted { .. }) {
                assert_eq!(
                    self.starts.fetch_add(1, Ordering::SeqCst),
                    0,
                    "a second invocation entered SessionStarted with the shared claim"
                );
                self.entered.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
        }
    }

    let mut pending = epic("in_review", 4);
    pending["review"] = Value::Null;
    let workboard = board(vec![current(pending.clone()), current(pending.clone())]).await;
    let (original_wait, release_original) = workboard.hold_issue(2);
    let model = start(vec![
        ok(calls_body(&[(
            "select",
            "mcp_discover",
            r#"{"tool":"mcp__board__workboard_execute"}"#,
        )])),
        ok(calls_body(&[(
            "submit",
            "mcp__board__workboard_execute",
            r#"{"op":"issue_submit","key":"DEMO-1","expected_revision":3}"#,
        )])),
        ok(text_body("Original report")),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let extra = format!(
        "[goal]\nurl={:?}\nviewer_key_env=\"RECOVERY_RACE_TEST_VIEWER\"\nproject=\"DEMO\"\nepic=\"DEMO-1\"\ncreated_at=42\nworker=\"worker\"\nwait_for_review=true\n{}",
        workboard.url, writer_config(dir.path(), &workboard, Some(pending)),
    );
    let mut setup = Setup::new(dir.path(), &model.url);
    setup.extra_toml = &extra;
    let config = dir.path().join("agent.toml");
    std::fs::write(&config, setup.toml()).unwrap();
    let home = setup.home();
    let mut command = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
    command
        .kill_on_drop(true)
        .env("RECOVERY_RACE_TEST_VIEWER", "wbv_fixture_viewer")
        .env("WORKBOARD_API_KEY", "wb_fixture_worker")
        .arg("--config")
        .arg(&config)
        .arg("--home")
        .arg(&home)
        .args(["run", "Submit and wait for review"]);
    let (mut owner, session) =
        original_review_owner(&mut command, &setup, original_wait, Duration::ZERO).await;
    owner.kill().await.unwrap();
    drop(release_original);
    assert_eq!(
        workboard.seen.lock().unwrap().requests,
        ["DEMO-1", "DEMO-1"]
    );
    assert_eq!(model.requests.lock().unwrap().len(), 3);

    let loaded = soulsteads_harness::config::Config::load_for_home(&config, &home).unwrap();
    let offline = build_offline_engine(&loaded, &home, None).unwrap();
    let failed = Arc::new(offline.claim_goal_recovery(&session, None).unwrap());
    let original = std::fs::read(setup.session_path(&session)).unwrap();
    assert!(matches!(
        offline.recover_goal_review(failed.clone(), CancellationToken::new()).await,
        Err(HarnessError::Config(message)) if message.contains("not connected")
    ));
    let reuse_after_error = offline
        .recover_goal_review(failed.clone(), CancellationToken::new())
        .await;
    assert!(matches!(
        offline.claim_goal_recovery(&session, None),
        Err(HarnessError::SessionLocked(_))
    ));
    let point = failed.point.clone();
    drop(failed);
    let path = setup.session_path(&session);
    assert_eq!(std::fs::read(&path).unwrap(), original);

    // A stopped restoration may contain the same session, goal and run IDs
    // and number of rows while retaining a different receipt. Keep the
    // alternate fixture type-valid and separately eligible in its own right.
    let text = std::str::from_utf8(&original).unwrap();
    let mut alternate = String::new();
    let mut updated = 0;
    for line in text.lines() {
        let mut row: Value = serde_json::from_str(line).unwrap();
        if row["kind"] == "tool_result" && row["call_id"] == "submit" {
            let receipt = row["content"].as_str().unwrap();
            assert!(receipt.contains("report-1"), "{receipt}");
            row["content"] = receipt.replace("report-1", "restored-report").into();
            alternate.push_str(&row.to_string());
            updated += 1;
        } else {
            alternate.push_str(line);
        }
        alternate.push('\n');
    }
    assert_eq!(updated, 1);
    assert_eq!(text.lines().count(), alternate.lines().count());
    std::fs::write(&path, &alternate).unwrap();
    let alternate_point = offline
        .claim_goal_recovery(&session, None)
        .unwrap()
        .point
        .clone();
    assert_eq!(alternate_point.goal_id, point.goal_id);
    let calls_before_restore = workboard.seen.lock().unwrap().requests.len();
    let model_before_restore = model.requests.lock().unwrap().len();
    assert!(matches!(
        offline.claim_goal_recovery(&session, Some(&point)),
        Err(HarnessError::SessionInvalid(message)) if message.contains("changed before recovery")
    ));
    assert_eq!(std::fs::read(&path).unwrap(), alternate.as_bytes());
    assert_eq!(
        workboard.seen.lock().unwrap().requests.len(),
        calls_before_restore
    );
    assert_eq!(model.requests.lock().unwrap().len(), model_before_restore);

    std::fs::write(&path, &original).unwrap();
    let claim = Arc::new(offline.claim_goal_recovery(&session, Some(&point)).unwrap());
    // The fixture MCP requires an exact test-only key. Set it explicitly in
    // its child environment without modifying the test process environment.
    let mut connector = soulsteads_harness::config::Config::load_for_home(&config, &home).unwrap();
    connector.config.mcp_servers[0].env_pass.clear();
    connector.config.mcp_servers[0]
        .env
        .insert("WORKBOARD_API_KEY".into(), "wb_fixture_worker".into());
    let host = Arc::new(
        soulsteads_harness::connect_mcp(&connector, &[], None, &CancellationToken::new())
            .await
            .unwrap(),
    );
    let (entered, at_gate) = mpsc::sync_channel(1);
    let (release, released) = mpsc::sync_channel(1);
    let sink = Arc::new(Gate {
        starts: AtomicUsize::new(0),
        entered,
        release: Mutex::new(released),
    });
    let engine = build_engine_with(
        &loaded,
        &home,
        sink.clone(),
        EngineOptions {
            mcp: Some(host.clone()),
            ..EngineOptions::default()
        },
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let (engine, claim, cancel) = (engine.clone(), claim.clone(), cancel.clone());
        async move { engine.recover_goal_review(claim, cancel).await }
    });
    tokio::task::spawn_blocking(move || at_gate.recv_timeout(Duration::from_secs(6)))
        .await
        .unwrap()
        .expect("first caller opened its journal");
    let before = std::fs::read(setup.session_path(&session)).unwrap();
    let calls_before = workboard.seen.lock().unwrap().requests.len();
    let models_before = model.requests.lock().unwrap().len();
    let contender = tokio::spawn({
        let (engine, claim) = (engine.clone(), claim.clone());
        async move {
            engine
                .recover_goal_review(claim, CancellationToken::new())
                .await
        }
    });
    let denied = tokio::time::timeout(Duration::from_secs(3), contender).await;
    let unchanged = std::fs::read(setup.session_path(&session)).unwrap() == before;
    let no_reads = workboard.seen.lock().unwrap().requests.len() == calls_before;
    let no_model = model.requests.lock().unwrap().len() == models_before;
    cancel.cancel();
    release.send(()).unwrap();
    let first = tokio::time::timeout(Duration::from_secs(4), task)
        .await
        .unwrap();
    let reuse_after_cancel = engine
        .recover_goal_review(claim.clone(), CancellationToken::new())
        .await;
    assert!(matches!(
        offline.claim_goal_recovery(&session, None),
        Err(HarnessError::SessionLocked(_))
    ));
    host.shutdown().await;
    assert!(
        matches!(denied, Ok(Ok(Err(HarnessError::SessionInvalid(message)))) if message.contains("already consumed")),
        "shared claim was admitted a second time"
    );
    assert!(unchanged && no_reads && no_model);
    assert_eq!(sink.starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        first.unwrap().unwrap().status,
        soulsteads_harness::RunStatus::Cancelled
    );
    for reuse in [reuse_after_error, reuse_after_cancel] {
        assert!(
            matches!(reuse, Err(HarnessError::SessionInvalid(message)) if message.contains("already consumed"))
        );
    }
    let records = std::fs::read_to_string(setup.session_path(&session)).unwrap();
    assert_eq!(
        records
            .lines()
            .filter(|line| line.contains(r#""kind":"run_finished""#))
            .count(),
        1
    );
}

async fn restarted_owner_waits_for_review(chat_retry: bool) {
    use std::{process::Stdio, time::Duration};
    use tokio::io::AsyncWriteExt;

    const WRITER: &str = "mcp__board__workboard_execute";
    const SELECT: &str = r#"{"tool":"mcp__board__workboard_execute"}"#;
    let mut pending = epic("in_review", 4);
    pending["review"] = Value::Null;
    let mut rejected = epic("in_review", 5);
    rejected["review"]["approved"] = false.into();
    rejected["review"]["note"] = "Report the observed result.".into();
    let writer_identity = || {
        (
            "writer_session",
            StatusCode::OK,
            json!({"agent":{"id":"worker","active":true}}),
            None,
        )
    };
    let workboard = board(vec![current(pending.clone()), current(pending.clone())]).await;
    let (original_wait, release_original) = workboard.hold_issue(2);
    let model = start(vec![
        ok(calls_body(&[("select", "mcp_discover", SELECT)])),
        ok(calls_body(&[(
            "submit",
            WRITER,
            r#"{"op":"issue_submit","key":"DEMO-1","expected_revision":3}"#,
        )])),
        ok(text_body("Original report")),
        ok(text_body("Correction stopped on Workboard cancellation")),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let extra = format!(
        "[goal]\nurl={:?}\nviewer_key_env=\"GOAL_TEST_KEY\"\nproject=\"DEMO\"\nepic=\"DEMO-1\"\ncreated_at=42\nworker=\"worker\"\nwait_for_review=true\n{}",
        workboard.url,
        writer_config(dir.path(), &workboard, Some(pending.clone())),
    );
    let mut setup = Setup::new(dir.path(), &model.url);
    setup.extra_toml = &extra;
    let config = dir.path().join("agent.toml");
    std::fs::write(&config, setup.toml()).unwrap();
    let home = setup.home();
    let invoke = |subcommand: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        cmd.kill_on_drop(true)
            .env("TOKIO_WORKER_THREADS", "2")
            .env("GOAL_TEST_KEY", "wbv_fixture_viewer")
            .env("WORKBOARD_API_KEY", "wb_fixture_worker")
            .arg("--config")
            .arg(&config)
            .arg("--home")
            .arg(&home)
            .arg(subcommand);
        cmd
    };
    let (mut owner, session) = original_review_owner(
        invoke("run").arg("Submit and wait for independent review"),
        &setup,
        original_wait,
        if chat_retry {
            Duration::ZERO
        } else {
            Duration::from_millis(8300)
        },
    )
    .await;
    assert_eq!(model.requests.lock().unwrap().len(), 3);
    let recovery_engine = soulsteads_harness::build_offline_engine(
        &soulsteads_harness::config::Config::load_for_home(&config, &home).unwrap(),
        &home,
        None,
    )
    .unwrap();
    assert!(matches!(
        recovery_engine.claim_goal_recovery(&session, None),
        Err(soulsteads_harness::HarnessError::SessionLocked(_))
    ));
    owner.kill().await.unwrap();
    drop(release_original);
    assert_eq!(
        workboard.seen.lock().unwrap().requests,
        ["DEMO-1", "DEMO-1"]
    );
    let claim = recovery_engine.claim_goal_recovery(&session, None).unwrap();
    let point = claim.point.clone();
    assert!(matches!(
        recovery_engine.claim_goal_recovery(&session, Some(&point)),
        Err(soulsteads_harness::HarnessError::SessionLocked(_))
    ));
    drop(claim);
    drop(
        recovery_engine
            .claim_goal_recovery(&session, Some(&point))
            .unwrap(),
    );
    // Only the replacement receives these responses. Hold its first poll
    // after it has corroborated the pending review until the assertions finish.
    workboard.seen.lock().unwrap().expected.extend([
        current(pending),
        writer_identity(),
        current(rejected),
        writer_identity(),
        current(epic("canceled", 6)),
    ]);
    let (replacement_wait, release_review) = workboard.hold_issue(6);
    let retry = || {
        let mut cmd = invoke("chat");
        cmd.args(["--session", &session]).stdin(Stdio::piped());
        cmd
    };
    let mut resumed = if chat_retry {
        let mut child = retry()
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"/retry\n/exit\n")
            .await
            .unwrap();
        child
    } else {
        invoke("run")
            .args(["--session", &session, "--wait-for-review", ""])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    };
    if let Err(error) = wait_for_review_poll(&mut resumed, replacement_wait).await {
        let _ = resumed.start_kill();
        let output = tokio::time::timeout(Duration::from_secs(2), resumed.wait_with_output()).await;
        if let Ok(Ok(output)) = output {
            panic!(
                "replacement failed to corroborate the pending review: {error}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
        panic!("replacement failed to corroborate the pending review: {error}");
    }
    assert!(resumed.try_wait().unwrap().is_none());
    assert_eq!(
        workboard.seen.lock().unwrap().requests,
        [
            "DEMO-1",
            "DEMO-1",
            "DEMO-1",
            "writer_session",
            "writer_resource",
            "DEMO-1"
        ]
    );
    assert_eq!(model.requests.lock().unwrap().len(), 3);
    if chat_retry {
        let mut contender = retry()
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        contender
            .stdin
            .take()
            .unwrap()
            .write_all(b"/retry\n/exit\n")
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(4), contender.wait_with_output())
            .await
            .expect("second writer did not stop")
            .unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("session_locked"));
        assert_eq!(model.requests.lock().unwrap().len(), 3);
    }
    release_review.send(()).unwrap();

    let output = tokio::time::timeout(Duration::from_secs(6), resumed.wait_with_output())
        .await
        .expect("same owner processed the observed review")
        .unwrap();
    let text = String::from_utf8_lossy(if chat_retry {
        &output.stderr
    } else {
        &output.stdout
    });
    assert_eq!(output.status.code(), Some(8), "{text}");
    assert!(
        text.contains("goal_awaiting_review") && text.contains("goal_canceled"),
        "{text}"
    );
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[3].contains("Report the observed result."));
    assert!(requests.iter().all(|request| !request.contains("/retry")));
    let seen = workboard.seen.lock().unwrap();
    assert_eq!(
        seen.requests,
        [
            "DEMO-1",
            "DEMO-1",
            "DEMO-1",
            "writer_session",
            "writer_resource",
            "DEMO-1",
            "writer_session",
            "writer_resource",
            "DEMO-1"
        ]
    );
    assert!(seen.expected.is_empty());
    assert!(recovery_engine
        .claim_goal_recovery(&session, Some(&point))
        .is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn first_request_without_a_receipt_stops_for_reconciliation() {
    let idle = epic("in_progress", 3);
    let workboard = board(vec![
        (
            "DEMO-1",
            StatusCode::OK,
            detail(idle.clone(), vec![ready_child()]),
            None,
        ),
        (
            "DEMO-2",
            StatusCode::OK,
            detail(ready_child(), vec![]),
            None,
        ),
        current(idle),
        current(epic("canceled", 4)),
    ])
    .await;
    let model = start(vec![Step {
        status: 200,
        delay_ms: 20_000,
        body: text_body("response never received by the interrupted run"),
    }])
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
    let home = setup.home();
    let invoke = |subcommand: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        cmd.kill_on_drop(true)
            .env("GOAL_TEST_KEY", "wbv_fixture_viewer")
            .arg("--config")
            .arg(&config)
            .arg("--home")
            .arg(&home)
            .arg(subcommand);
        cmd
    };
    let mut active = invoke("run")
        .arg("Prepare the original report")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while model.requests.lock().unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the provider received the charged request");
    active.kill().await.unwrap();
    let journal = std::fs::read_dir(home.join("agents/tester/sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .unwrap();
    let sid = journal.file_stem().unwrap().to_str().unwrap();

    for reason in [
        "goal_initial_dispatch_unconfirmed",
        "goal_initial_dispatch_unconfirmed",
        "goal_canceled",
    ] {
        let resumed = invoke("run")
            .args(["--session", sid, ""])
            .output()
            .await
            .unwrap();
        assert_eq!(resumed.status.code(), Some(8), "{resumed:?}");
        let readback = invoke("goal-status").arg(sid).output().await.unwrap();
        assert!(readback.status.success(), "{readback:?}");
        let status: Value = serde_json::from_slice(&readback.stdout).unwrap();
        assert_eq!(status["disposition"], "blocked");
        assert_eq!(status["revision"], 1);
        assert_eq!(status["requests_reserved"], 1);
        assert_eq!(status["tools_reserved"], 0);
        assert_eq!(status["configured_worker"], "worker");
        let actual_reason = status["reason"].as_str().unwrap();
        assert!(actual_reason.starts_with(reason));
        if reason == "goal_initial_dispatch_unconfirmed" {
            assert!(actual_reason.contains("reconciliation"));
            assert!(status["next_action"]
                .as_str()
                .unwrap()
                .contains("do not replay"));
        }
    }
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert!(workboard.seen.lock().unwrap().expected.is_empty());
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

    workboard
        .seen
        .lock()
        .unwrap()
        .expected
        .push_back(ready_goal_reads()[0].clone());
    let (received_rx, release_tx) = workboard.hold_issue(2);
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

#[tokio::test(flavor = "multi_thread")]
async fn durable_goals_do_not_admit_a_separate_compaction_request() {
    let board = board(vec![current(epic("done", 3))]).await;
    let mut steps: Vec<_> = (0..4)
        .map(|i| {
            ok(calls_body(&[(
                &format!("read-{i}"),
                "read_file",
                r#"{"path":"fixture.txt"}"#,
            )]))
        })
        .collect();
    steps.push(ok(text_body("The goal is ready for independent readback.")));
    let model = start(steps).await;
    let dir = tempfile::tempdir().unwrap();
    let extra = format!(
        "[goal]\nurl={:?}\nviewer_key_env=\"GOAL_TEST_KEY\"\nproject=\"DEMO\"\nepic=\"DEMO-1\"\ncreated_at=42\nworker=\"worker\"\n",
        board.url
    );
    let mut setup = Setup::new(dir.path(), &model.url);
    setup.extra_toml = &extra;
    setup.limits = "max_turns = 5\nmax_tool_calls = 5";
    let config = setup.config_path();
    std::fs::write(
        setup.workspace().join("fixture.txt"),
        "Evidence.\n".repeat(300),
    )
    .unwrap();
    let invoke = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        cmd.arg("--config")
            .arg(&config)
            .arg("--home")
            .arg(setup.home())
            .env("GOAL_TEST_KEY", "wbv_fixture_viewer");
        cmd
    };
    let goal = invoke()
        .args(["run", "Check the evidence and review."])
        .output()
        .await
        .unwrap();
    assert!(goal.status.success(), "{goal:?}");
    let events: Vec<Value> = String::from_utf8(goal.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let sid = events
        .iter()
        .find_map(|e| e["session_id"].as_str())
        .unwrap();
    let journal = setup.session_path(sid);
    let before = std::fs::read(&journal).unwrap();
    let compact = invoke()
        .args(["context", "compact", "--session", sid])
        .output()
        .await
        .unwrap();
    assert!(!compact.status.success(), "{compact:?}");
    assert_eq!(
        model.requests.lock().unwrap().len(),
        5,
        "unexpected compaction request"
    );
    assert!(
        String::from_utf8_lossy(&compact.stdout)
            .contains("compaction is not admitted for durable goal sessions"),
        "{compact:?}"
    );
    // Removing the verifier from a fresh configuration does not turn the
    // recorded durable session into an ordinary compactable chat.
    let ordinary = dir.path().join("ordinary.toml");
    let configured = std::fs::read_to_string(&config).unwrap();
    let (ordinary_config, _) = configured.split_once("[goal]").unwrap();
    std::fs::write(&ordinary, ordinary_config).unwrap();
    let reopen = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        cmd.arg("--config")
            .arg(&ordinary)
            .arg("--home")
            .arg(setup.home())
            .args(["context", "compact", "--session", sid]);
        cmd
    };
    let unacknowledged = reopen().output().await.unwrap();
    assert!(!unacknowledged.status.success(), "{unacknowledged:?}");
    let refusal: Value = serde_json::from_slice(&unacknowledged.stdout).unwrap();
    assert_eq!(refusal["code"], "grants_changed");

    // Even explicit acknowledgment by this fixture's operator still does
    // not give a bound goal a new checkpoint reservation.
    let reopened = reopen()
        .arg("--allow-grants-change")
        .output()
        .await
        .unwrap();
    assert!(!reopened.status.success(), "{reopened:?}");
    assert!(
        String::from_utf8_lossy(&reopened.stdout)
            .contains("compaction is not admitted for durable goal sessions"),
        "{reopened:?}"
    );
    assert_eq!(model.requests.lock().unwrap().len(), 5);
    assert_eq!(std::fs::read(journal).unwrap(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_local_owner_can_cancel_only_the_exact_inactive_goal() {
    let workboard = board(vec![current(epic("in_review", 2))]).await;
    let model = start(vec![ok(text_body("Ready for review"))]).await;
    let dir = tempfile::tempdir().unwrap();
    let goal_config = format!(
        "[goal]\nurl={:?}\nviewer_key_env=\"GOAL_TEST_KEY\"\nproject=\"DEMO\"\nepic=\"DEMO-1\"\ncreated_at=42\nworker=\"worker\"\n",
        workboard.url
    );
    let mut setup = Setup::new(dir.path(), &model.url);
    setup.extra_toml = &goal_config;
    let file = setup.config_path();
    let home = setup.home();
    let invoke = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        cmd.env("GOAL_TEST_KEY", "wbv_fixture_viewer")
            .arg("--config")
            .arg(&file)
            .arg("--home")
            .arg(&home);
        cmd
    };
    let initial = invoke()
        .args(["run", "Check the work"])
        .output()
        .await
        .unwrap();
    let lines: Vec<Value> = String::from_utf8(initial.stdout)
        .unwrap()
        .lines()
        .map(|row| serde_json::from_str(row).unwrap())
        .collect();
    let sid = lines
        .iter()
        .find_map(|event| event["session_id"].as_str())
        .unwrap();
    let status = invoke().args(["goal-status", sid]).output().await.unwrap();
    assert!(status.status.success(), "{status:?}");
    let state: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(state["disposition"], "waiting");
    let id = state["goal_id"].as_str().unwrap();
    let journal = setup.session_path(sid);
    let original_journal = std::fs::read(&journal).unwrap();
    use tokio::io::{AsyncBufReadExt, BufReader};
    let spawn_watch = || {
        invoke()
            .env_remove("GOAL_TEST_KEY")
            .args(["goal-status", sid, "--human", "--watch-secs", "8"])
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let mut detached = spawn_watch();
    let mut first_view = BufReader::new(detached.stdout.take().unwrap()).lines();
    let line = tokio::time::timeout(std::time::Duration::from_secs(2), first_view.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(line.contains(id), "{line}");
    drop(first_view);
    detached.kill().await.unwrap();
    assert_eq!(std::fs::read(&journal).unwrap(), original_journal);
    let mut attached = spawn_watch();
    let mut next_view = BufReader::new(attached.stdout.take().unwrap()).lines();
    let waiting = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let mut lines = Vec::new();
        for _ in 0..5 {
            lines.push(next_view.next_line().await.unwrap().unwrap());
        }
        lines.join("\n")
    })
    .await
    .unwrap();
    assert!(
        waiting.contains("Waiting: independent review is pending"),
        "{waiting}"
    );
    assert!(
        waiting.contains("Last recorded check (may not have reached Workboard)"),
        "{waiting}"
    );
    let requests =
        state["max_requests"].as_u64().unwrap() - state["requests_reserved"].as_u64().unwrap();
    let tools = state["max_tools"].as_u64().unwrap() - state["tools_reserved"].as_u64().unwrap();
    assert!(
        waiting.contains(&format!(
            "Budget remaining: {requests} model requests, {tools} tool calls"
        )),
        "{waiting}"
    );
    assert!(waiting.contains("eligible if inactive"), "{waiting}");
    assert!(!waiting.contains("next wake"), "{waiting}");
    assert_eq!(std::fs::read(&journal).unwrap(), original_journal);
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(1100),
            next_view.next_line()
        )
        .await
        .is_err(),
        "elapsed time must not repeat the same snapshot"
    );

    // Add a historical readback row without changing the disposition or budgets.
    let check_at = state["last_readback_at_ms"].as_u64().unwrap() + 1;
    let latest_check = json!({
        "ts_ms": check_at,
        "kind": "goal_evidence",
        "observation": soulsteads_harness::goal::GoalState::default(),
    });
    let mut check_line = serde_json::to_vec(&latest_check).unwrap();
    check_line.push(b'\n');
    {
        use std::io::Write as _;
        let mut writer = std::fs::OpenOptions::new()
            .append(true)
            .open(&journal)
            .unwrap();
        writer.write_all(&check_line).unwrap();
    }
    let updated = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let mut lines = Vec::new();
        for _ in 0..5 {
            lines.push(next_view.next_line().await.unwrap().unwrap());
        }
        lines.join("\n")
    })
    .await
    .unwrap();
    assert!(
        updated.contains("Waiting: independent review is pending"),
        "{updated}"
    );
    assert!(
        updated.contains(&format!("(Unix ms {check_at})")),
        "{updated}"
    );
    let mut expected_bytes = original_journal;
    expected_bytes.extend(check_line);
    assert_eq!(std::fs::read(&journal).unwrap(), expected_bytes);
    let wrong = uuid::Uuid::new_v4().to_string();
    let refused = invoke()
        .args(["cancel-goal", sid, &wrong])
        .output()
        .await
        .unwrap();
    assert!(!refused.status.success());
    let first = invoke()
        .args(["cancel-goal", sid, id])
        .output()
        .await
        .unwrap();
    assert!(first.status.success(), "{first:?}");
    let final_view = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        let mut lines = Vec::new();
        while let Some(line) = next_view.next_line().await.unwrap() {
            lines.push(line);
        }
        lines.join("\n")
    })
    .await
    .unwrap();
    assert!(attached.wait().await.unwrap().success());
    assert!(
        final_view.contains("Cancelled: the operator cancelled this goal"),
        "{final_view}"
    );
    assert!(
        final_view.contains("Cancellation: already cancelled"),
        "{final_view}"
    );
    assert!(!final_view.contains("wbv_fixture_viewer"));
    let again = invoke()
        .args(["cancel-goal", sid, id])
        .output()
        .await
        .unwrap();
    assert_eq!(again.stdout, first.stdout);
    let path = setup.session_path(sid);
    let saved = std::fs::read_to_string(&path).unwrap();
    let mut removed = 0;
    let mut legacy = String::new();
    for line in saved.lines() {
        let mut row: Value = serde_json::from_str(line).unwrap();
        if row["kind"] == "goal_disposition" && row["disposition"] == "cancelled" {
            assert!(row.as_object_mut().unwrap().remove("reason").is_some());
            removed += 1;
            legacy.push_str(&row.to_string());
        } else {
            legacy.push_str(line);
        }
        legacy.push('\n');
    }
    assert_eq!(removed, 1);

    // Earlier journals persisted the terminal disposition without its reason.
    // Resuming either row reports cancellation without inventing a transition.
    for before in [saved, legacy] {
        std::fs::write(&path, &before).unwrap();
        let resume = invoke()
            .args(["run", "--session", sid, "Do not run again"])
            .output()
            .await
            .unwrap();
        assert_eq!(resume.status.code(), Some(4), "{resume:?}");
        assert!(String::from_utf8_lossy(&resume.stdout).contains("goal_cancelled"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert_eq!(workboard.seen.lock().unwrap().requests, ["DEMO-1"]);
}
