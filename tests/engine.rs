mod common;

use common::*;
use serde_json::json;
use serde_json::Value;
use soulsteads_harness::config::Config;
use soulsteads_harness::events::{Event, NullSink};
use soulsteads_harness::journal::SessionStore;
use soulsteads_harness::{build_engine, Engine, HarnessError, RunOutcome, RunRequest, RunStatus};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

async fn run(e: &Engine, task: &str, session: Option<&str>) -> Result<RunOutcome, HarnessError> {
    e.run(
        RunRequest {
            task: task.into(),
            session_id: session.map(str::to_string),
            ack_interrupted: vec![],
            allow_instruction_change: false,
            allow_grants_change: false,
        },
        CancellationToken::new(),
    )
    .await
}

async fn run_ack(
    e: &Engine,
    task: &str,
    session: &str,
    ack: &[&str],
    allow_instr: bool,
) -> Result<RunOutcome, HarnessError> {
    e.run(
        RunRequest {
            task: task.into(),
            session_id: Some(session.into()),
            ack_interrupted: ack.iter().map(|s| s.to_string()).collect(),
            allow_instruction_change: allow_instr,
            allow_grants_change: false,
        },
        CancellationToken::new(),
    )
    .await
}

fn journal(home: &std::path::Path, agent: &str, sid: &str) -> Vec<Value> {
    let p = home
        .join("agents")
        .join(agent)
        .join("sessions")
        .join(format!("{sid}.jsonl"));
    std::fs::read_to_string(p)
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

#[tokio::test]
async fn tool_loop_writes_file_and_journals_attempt_before_result() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "write_file",
            r#"{"path":"out/a.txt","content":"hello"}"#,
        )])),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, sink) = s.engine();
    let o = run(&e, "write a file", None).await.unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    assert_eq!(o.final_text.as_deref(), Some("done"));
    assert_eq!(
        std::fs::read_to_string(s.workspace().join("out/a.txt")).unwrap(),
        "hello"
    );
    let j = journal(&s.home(), "tester", &o.session_id);
    let k = kinds(&j);
    let att = k.iter().position(|x| x == "tool_attempt").unwrap();
    let res = k.iter().position(|x| x == "tool_result").unwrap();
    assert!(att < res);
    // second request carries the tool result
    let reqs = srv.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[1].contains("\"role\":\"tool\"") && reqs[1].contains("wrote 5 bytes"));
    assert!(sink
        .events()
        .iter()
        .any(|e| matches!(e.event, Event::ToolAttempt { .. })));
}

#[tokio::test]
async fn native_round_preserves_order_and_exact_results_before_next_request() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            (
                "first",
                "write_file",
                r#"{"path":"ordered.txt","content":"ordered fixture"}"#,
            ),
            ("denied", "unregistered_fixture", "{}"),
            ("invalid", "write_file", "{not json"),
            ("last", "read_file", r#"{"path":"ordered.txt"}"#),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, _) = s.engine();
    let o = run(&e, "exercise one ordered fixture round", None)
        .await
        .unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    assert_eq!(o.turns, 2);
    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let next: Value = serde_json::from_str(&requests[1]).unwrap();
    let results: Vec<_> = next["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    let ids: Vec<_> = results
        .iter()
        .map(|m| m["tool_call_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["first", "denied", "invalid", "last"]);
    assert!(results[0]["content"].as_str().unwrap().contains("wrote"));
    assert!(results[2]["content"]
        .as_str()
        .unwrap()
        .contains("not valid JSON"));
    assert!(results[3]["content"]
        .as_str()
        .unwrap()
        .contains("ordered fixture"));
    let entries = journal(&s.home(), "tester", &o.session_id);
    let actual: Vec<_> = entries
        .iter()
        .filter(|r| r["kind"] == "tool_result")
        .collect();
    assert_eq!(actual.len(), 4);
    assert_eq!(actual[1]["status"], "denied");
    assert_eq!(actual[2]["status"], "error");
    for (wire, recorded) in results.iter().zip(actual) {
        assert_eq!(wire["tool_call_id"], recorded["call_id"]);
    }
}

#[tokio::test]
async fn text_claiming_a_tool_ran_is_not_an_action() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body(
        "I called write_file and created out.txt",
    ))])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, _) = s.engine();
    let o = run(&e, "write out.txt", None).await.unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    assert_eq!(o.tool_calls, 0);
    assert!(!s.workspace().join("out.txt").exists());
    assert!(
        !kinds(&journal(&s.home(), "tester", &o.session_id)).contains(&"tool_attempt".to_string())
    );
}

#[tokio::test]
async fn ungranted_tool_is_denied_in_code() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "write_file",
            r#"{"path":"x.txt","content":"no"}"#,
        )])),
        ok(text_body("ok")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["read_file"];
    let (e, sink) = s.engine();
    let o = run(&e, "go", None).await.unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    assert!(!s.workspace().join("x.txt").exists());
    assert!(sink
        .events()
        .iter()
        .any(|e| matches!(&e.event, Event::ToolDenied { name, .. } if name == "write_file")));
    let k = kinds(&journal(&s.home(), "tester", &o.session_id));
    assert!(!k.contains(&"tool_attempt".to_string()));
}

#[tokio::test]
async fn traversal_absolute_and_symlink_escapes_are_denied() {
    let d = tempfile::tempdir().unwrap();
    let outside = d.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "SECRET").unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            ("c1", "read_file", r#"{"path":"../outside/secret.txt"}"#),
            (
                "c2",
                "read_file",
                &format!(r#"{{"path":"{}"}}"#, outside.join("secret.txt").display()),
            ),
            ("c3", "read_file", r#"{"path":"flink"}"#),
            ("c4", "write_file", r#"{"path":"flink","content":"PWNED"}"#),
            (
                "c5",
                "write_file",
                r#"{"path":"dlink/new.txt","content":"PWNED"}"#,
            ),
            ("c6", "list_dir", r#"{"path":"dlink"}"#),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let ws = s.workspace();
    std::os::unix::fs::symlink(outside.join("secret.txt"), ws.join("flink")).unwrap();
    std::os::unix::fs::symlink(&outside, ws.join("dlink")).unwrap();
    let (e, sink) = s.engine();
    let o = run(&e, "escape", None).await.unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    let denied = sink
        .events()
        .iter()
        .filter(|e| matches!(e.event, Event::ToolDenied { .. }))
        .count();
    assert_eq!(denied, 6);
    assert_eq!(
        std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
        "SECRET"
    );
    assert!(!outside.join("new.txt").exists());
    let reqs = srv.requests.lock().unwrap().clone();
    assert!(!reqs[1].contains("SECRET"));
}

#[tokio::test]
async fn cross_agent_session_access_is_denied() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("a"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let (ea, _) = s.engine();
    let o = run(&ea, "hi", None).await.unwrap();

    let srv2 = start(vec![ok(text_body("b"))]).await;
    let mut s2 = Setup::new(d.path(), &srv2.url);
    s2.agent = "other";
    let (eb, _) = s2.engine();
    let err = run(&eb, "steal", Some(&o.session_id)).await.unwrap_err();
    assert_eq!(err.code(), "session_not_found");
    // Even a copied file is refused because the header names the other agent.
    let dst = s.home().join("agents/other/sessions");
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::copy(
        s.home()
            .join(format!("agents/tester/sessions/{}.jsonl", o.session_id)),
        dst.join(format!("{}.jsonl", o.session_id)),
    )
    .unwrap();
    let err = run(&eb, "steal", Some(&o.session_id)).await.unwrap_err();
    assert_eq!(err.code(), "session_agent_mismatch");
    assert_eq!(srv2.requests.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn session_ids_cannot_traverse() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let (e, _) = Setup::new(d.path(), &srv.url).engine();
    let err = run(&e, "x", Some("../../etc/passwd")).await.unwrap_err();
    assert_eq!(err.code(), "session_invalid");
}

#[tokio::test]
async fn session_continuation_keeps_history_and_rejects_model_switch() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("first")), ok(text_body("second"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, _) = s.engine();
    let o1 = run(&e, "remember PINEAPPLE", None).await.unwrap();
    let o2 = run(&e, "what did I say", Some(&o1.session_id))
        .await
        .unwrap();
    assert_eq!(o2.session_id, o1.session_id);
    let reqs = srv.requests.lock().unwrap().clone();
    assert!(reqs[1].contains("PINEAPPLE") && reqs[1].contains("first"));

    let mut s2 = Setup::new(d.path(), &srv.url);
    s2.model = "different-model";
    let (e2, _) = s2.engine();
    let err = run(&e2, "x", Some(&o1.session_id)).await.unwrap_err();
    assert_eq!(err.code(), "model_mismatch");
}

#[test]
fn missing_model_endpoint_credential_and_unsupported_grants_fail_structured() {
    let d = tempfile::tempdir().unwrap();
    let load = |t: &str| {
        let p = d.path().join("c.toml");
        std::fs::write(&p, t).unwrap();
        Config::load(&p)
    };
    let build = |t: &str| {
        build_engine(&load(t).unwrap(), d.path(), Arc::new(NullSink))
            .err()
            .unwrap()
    };
    assert_eq!(
        build("[agent]\nid=\"a\"\n[provider]\nbase_url=\"http://127.0.0.1:1/v1\"\n").code(),
        "missing_model"
    );
    assert_eq!(
        build("[agent]\nid=\"a\"\n[provider]\nmodel=\"m\"\n").code(),
        "missing_endpoint"
    );
    assert_eq!(
        build("[agent]\nid=\"a\"\n[provider]\nmodel=\"m\"\nbase_url=\"http://127.0.0.1:1/v1\"\napi_key_env=\"SOULSTEADS_TEST_UNSET_KEY_VAR\"\n").code(),
        "missing_credential"
    );
    assert_eq!(
        load("[agent]\nid=\"a\"\n[grants]\ntools=[\"shell\"]\nworkspace=\".\"\n")
            .err()
            .unwrap()
            .code(),
        "unsupported"
    );
    assert_eq!(
        load("[agent]\nid=\"a\"\n[provider]\nkind=\"anthropic\"\n")
            .err()
            .unwrap()
            .code(),
        "unsupported"
    );
    assert_eq!(
        load("[agent]\nid=\"A/../b\"\n").err().unwrap().code(),
        "config_invalid"
    );
    assert_eq!(
        load("[agent]\nid=\"a\"\n[grants]\ntools=[\"read_file\"]\n")
            .err()
            .unwrap()
            .code(),
        "config_invalid"
    );
}

#[tokio::test]
async fn malformed_oversize_and_http_error_responses_fail_the_run() {
    for (body, status, limits, needle) in [
        (
            "this is not json".to_string(),
            200u16,
            "",
            "malformed_response",
        ),
        (
            r#"{"choices":[]}"#.to_string(),
            200,
            "",
            "malformed_response",
        ),
        (
            text_body(&"x".repeat(5000)),
            200,
            "max_model_response_bytes = 300",
            "response_too_large",
        ),
        ("boom".to_string(), 500, "", "http_status"),
        (
            calls_body(&[("d", "list_dir", "{}"), ("d", "list_dir", "{}")]),
            200,
            "",
            "duplicate tool call id",
        ),
    ] {
        let d = tempfile::tempdir().unwrap();
        let srv = start(vec![Step {
            delay_ms: 0,
            status,
            body,
        }])
        .await;
        let mut s = Setup::new(d.path(), &srv.url);
        s.limits = limits;
        let (e, _) = s.engine();
        let o = run(&e, "go", None).await.unwrap();
        assert_eq!(o.status, RunStatus::Failed, "{needle}");
        assert!(
            o.error.unwrap().to_string().contains(needle) || o.reason.unwrap().contains(needle)
        );
    }
}

#[tokio::test]
async fn http_auth_and_rate_limit_failures_persist_one_typed_redacted_diagnostic() {
    let credentialed_auth_body = [
        "{\"err", "or\":\"", "bad k", "ey fo", "r htt", "p://u", ":pw@i", "ntern", "al:9/",
        "v1?k=", "s Bea", "rer s", "k-abc", "\"}",
    ]
    .concat();
    for (status, body) in [
        (401u16, credentialed_auth_body.as_str()),
        (429u16, r#"{"error":"slow down"}"#),
    ] {
        let d = tempfile::tempdir().unwrap();
        // A second scripted step exists: it must never be requested.
        let srv = start(vec![
            Step {
                delay_ms: 0,
                status,
                body: body.into(),
            },
            ok(text_body("must not be used")),
        ])
        .await;
        let s = Setup::new(d.path(), &srv.url);
        let (e, _) = s.engine();
        let o = run(&e, "go", None).await.unwrap();
        assert_eq!(o.status, RunStatus::Failed);
        assert_eq!(srv.requests.lock().unwrap().len(), 1, "no retry/fallback");
        let j = journal(&s.home(), "tester", &o.session_id);
        assert!(!kinds(&j).contains(&"tool_attempt".to_string()));
        let fin = j.iter().find(|r| r["kind"] == "run_finished").unwrap();
        let dg = &fin["provider_failure"];
        assert_eq!(dg["http_status"], status, "{dg}");
        assert_eq!(dg["stage"], "http_status");
        assert_eq!(dg["kind"], "http_status");
        assert_eq!(dg["request_ordinal"], 1);
        assert_eq!(dg["requested_model"], "fake-model");
        assert_eq!(dg["stream_requested"], false);
        assert!(
            dg.get("served_model").is_none(),
            "not known for an error body"
        );
        assert_eq!(dg["endpoint_sha256"], j[0]["endpoint_sha256"]);
        let detail = dg["detail"].as_str().unwrap();
        assert!(
            !detail.contains("://") && !detail.contains("sk-abc") && !detail.contains("pw@"),
            "{detail}"
        );
        // The same diagnostic reaches the caller's error object.
        assert_eq!(o.error.unwrap()["provider_diagnostic"], *dg);
    }
}

/// F1: server error bodies (compact/spaced JSON token fields, relative
/// credential queries, URL userinfo, bearer forms) never reach the
/// diagnostic, the legacy reason/error text, the events or the journal.
#[tokio::test]
async fn provider_error_bodies_are_withheld_from_every_projection() {
    let markers = [
        "F1_JSON_TOK",
        "F1_SPACED_TOK",
        "F1_QUERY_TOK",
        "F1_USERINFO_PW",
        "F1_BEARER_TOK",
    ];
    let credentialed_projection_body = [
        "{ \"er", "ror\" ", ": { \"", "token", "\" : \"", "F1_SP", "ACED_", "TOK\",", " \"url",
        "\" : \"", "https", "://u:", "F1_US", "ERINF", "O_PW@", "h/x\" ", ", \"au", "th\": ",
        "\"Bear", "er F1", "_BEAR", "ER_TO", "K\" } ", "}",
    ]
    .concat();
    for body in [
        r#"{"error":{"message":"bad","token":"F1_JSON_TOK","path":"/v1?api_key=F1_QUERY_TOK"}}"#,
        credentialed_projection_body.as_str(),
        r#"Authorization:Bearer	F1_BEARER_TOK see /v1?token=F1_QUERY_TOK"#,
    ] {
        let d = tempfile::tempdir().unwrap();
        let srv = start(vec![
            Step {
                delay_ms: 0,
                status: 401,
                body: body.into(),
            },
            ok(text_body("must not be used")),
        ])
        .await;
        let s = Setup::new(d.path(), &srv.url);
        let (e, sink) = s.engine();
        let o = run(&e, "go", None).await.unwrap();
        assert_eq!(o.status, RunStatus::Failed);
        assert_eq!(srv.requests.lock().unwrap().len(), 1, "no retry/fallback");
        let j = journal(&s.home(), "tester", &o.session_id);
        assert!(!kinds(&j).contains(&"tool_attempt".to_string()));
        let dg = &j.iter().find(|r| r["kind"] == "run_finished").unwrap()["provider_failure"];
        assert_eq!(
            (dg["stage"].as_str(), dg["http_status"].as_u64()),
            (Some("http_status"), Some(401))
        );
        assert!(
            dg["detail"]
                .as_str()
                .unwrap()
                .starts_with("HTTP 401 Unauthorized"),
            "{dg}"
        );
        let all = format!(
            "{}\n{:?}\n{:?}\n{:?}",
            serde_json::to_string(&j).unwrap(),
            o.reason,
            o.error,
            sink.events()
        );
        for m in markers {
            assert!(!all.contains(m), "{m} leaked: {all}");
        }
    }
}

#[tokio::test]
async fn a_success_status_with_bad_json_is_typed_200_not_inferred_from_text() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok("HTTP 503 service unavailable".into())]).await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, _) = s.engine();
    let o = run(&e, "go", None).await.unwrap();
    let j = journal(&s.home(), "tester", &o.session_id);
    let dg = &j.iter().find(|r| r["kind"] == "run_finished").unwrap()["provider_failure"];
    assert_eq!(
        (dg["stage"].as_str(), dg["http_status"].as_u64()),
        (Some("parse"), Some(200))
    );
}

#[tokio::test]
async fn transport_failure_has_no_http_status_and_one_attempt() {
    let d = tempfile::tempdir().unwrap();
    // Nothing listens on this port (bound then dropped).
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", l.local_addr().unwrap());
    drop(l);
    let s = Setup::new(d.path(), &url);
    let (e, _) = s.engine();
    let o = run(&e, "go", None).await.unwrap();
    assert_eq!(o.status, RunStatus::Failed);
    let j = journal(&s.home(), "tester", &o.session_id);
    let dg = &j.iter().find(|r| r["kind"] == "run_finished").unwrap()["provider_failure"];
    assert_eq!(dg["stage"], "send");
    assert_eq!(dg["kind"], "transport");
    assert!(dg.get("http_status").is_none());
    assert!(
        !dg["detail"].as_str().unwrap().contains("127.0.0.1"),
        "{dg}"
    );
}

#[tokio::test]
async fn malformed_tool_arguments_become_error_results_without_attempt() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[("c1", "write_file", "{not json")])),
        ok(text_body("ok")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, _) = s.engine();
    let o = run(&e, "go", None).await.unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    let reqs = srv.requests.lock().unwrap().clone();
    assert!(reqs[1].contains("not valid JSON"));
    assert!(
        !kinds(&journal(&s.home(), "tester", &o.session_id)).contains(&"tool_attempt".to_string())
    );
}

#[tokio::test]
async fn max_turns_and_max_tool_calls_are_enforced_and_history_stays_valid() {
    let d = tempfile::tempdir().unwrap();
    let step = || ok(calls_body(&[("c", "list_dir", r#"{"path":"."}"#)]));
    // max_turns
    let srv = start(vec![
        ok(calls_body(&[("t1", "list_dir", r#"{"path":"."}"#)])),
        ok(calls_body(&[("t2", "list_dir", r#"{"path":"."}"#)])),
        step(),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "max_turns = 2";
    let (e, _) = s.engine();
    let o = run(&e, "loop", None).await.unwrap();
    assert_eq!(o.status, RunStatus::LimitExceeded);
    assert_eq!(o.reason.as_deref(), Some("max_turns"));
    assert_eq!(o.turns, 2);
    assert_eq!(srv.requests.lock().unwrap().len(), 2);

    // max_tool_calls: third call in one message is answered "not_executed"
    let d2 = tempfile::tempdir().unwrap();
    let srv2 = start(vec![ok(calls_body(&[
        ("a", "list_dir", r#"{"path":"."}"#),
        ("b", "list_dir", r#"{"path":"."}"#),
        ("c", "list_dir", r#"{"path":"."}"#),
    ]))])
    .await;
    let mut s2 = Setup::new(d2.path(), &srv2.url);
    s2.limits = "max_tool_calls = 2";
    let (e2, _) = s2.engine();
    let o2 = run(&e2, "many", None).await.unwrap();
    assert_eq!(o2.status, RunStatus::LimitExceeded);
    assert_eq!(o2.tool_calls, 2);
    let j = journal(&s2.home(), "tester", &o2.session_id);
    let results: Vec<_> = j.iter().filter(|v| v["kind"] == "tool_result").collect();
    assert_eq!(results.len(), 3);
    assert_eq!(results[2]["status"], "not_executed");
}

#[tokio::test]
async fn zero_turn_cap_allows_the_worker_to_finish_past_the_default_limit() {
    let dir = tempfile::tempdir().unwrap();
    let default_cap = soulsteads_harness::config::Limits::default().max_turns;
    let mut steps: Vec<_> = (0..default_cap)
        .map(|i| {
            ok(calls_body(&[(
                &format!("list-{i}"),
                "list_dir",
                r#"{"path":"."}"#,
            )]))
        })
        .collect();
    steps.push(ok(text_body("Finished naturally.")));
    let srv = start(steps).await;
    let mut setup = Setup::new(dir.path(), &srv.url);
    setup.limits = "max_turns = 0\nmax_tool_calls = 32";
    let (engine, _) = setup.engine();
    let outcome = run(&engine, "List then finish", None).await.unwrap();
    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(outcome.turns, default_cap + 1);
    assert_eq!(outcome.tool_calls, default_cap);
    assert_eq!(
        srv.requests.lock().unwrap().len(),
        (default_cap + 1) as usize
    );
}

#[tokio::test]
async fn tool_output_and_write_limits_are_enforced() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            (
                "w1",
                "write_file",
                &format!(r#"{{"path":"big.txt","content":"{}"}}"#, "y".repeat(100)),
            ),
            ("w2", "write_file", r#"{"path":"small.txt","content":"z"}"#),
            ("r1", "read_file", r#"{"path":"small.txt"}"#),
        ])),
        ok(text_body("k")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "max_write_bytes = 50";
    let (e, sink) = s.engine();
    let o = run(&e, "limits", None).await.unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    assert!(!s.workspace().join("big.txt").exists());
    assert!(s.workspace().join("small.txt").exists());
    assert!(sink.events().iter().any(
        |e| matches!(&e.event, Event::ToolDenied { reason, .. } if reason.contains("write limit"))
    ));
}

#[tokio::test]
async fn deadline_ends_run_as_timed_out() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![Step {
        delay_ms: 5000,
        status: 200,
        body: text_body("late"),
    }])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "deadline_secs = 1";
    let (e, _) = s.engine();
    let t = std::time::Instant::now();
    let o = run(&e, "slow", None).await.unwrap();
    assert_eq!(o.status, RunStatus::TimedOut);
    assert!(t.elapsed().as_secs() < 4);
}

#[tokio::test]
async fn cancellation_ends_run_as_cancelled() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![Step {
        delay_ms: 5000,
        status: 200,
        body: text_body("late"),
    }])
    .await;
    let (e, _) = Setup::new(d.path(), &srv.url).engine();
    let cancel = CancellationToken::new();
    let c = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        c.cancel();
    });
    let t = std::time::Instant::now();
    let o = e
        .run(
            RunRequest {
                task: "slow".into(),
                session_id: None,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            cancel,
        )
        .await
        .unwrap();
    assert_eq!(o.status, RunStatus::Cancelled);
    assert!(t.elapsed().as_secs() < 3);
    let j = journal(
        &Setup::new(d.path(), &srv.url).home(),
        "tester",
        &o.session_id,
    );
    assert_eq!(j.last().unwrap()["status"], "cancelled");
}

#[tokio::test]
async fn parallel_sessions_are_isolated_and_one_session_cannot_run_twice() {
    let d = tempfile::tempdir().unwrap();
    let a = start(vec![ok(text_body("answer-A"))]).await;
    let b = start(vec![ok(text_body("answer-B"))]).await;
    let (ea, _) = Setup::new(d.path(), &a.url).engine();
    let (eb, _) = Setup::new(d.path(), &b.url).engine();
    let (ra, rb) = tokio::join!(run(&ea, "task-A", None), run(&eb, "task-B", None));
    let (ra, rb) = (ra.unwrap(), rb.unwrap());
    assert_ne!(ra.session_id, rb.session_id);
    let home = d.path().join("home");
    let ja = serde_json::to_string(&journal(&home, "tester", &ra.session_id)).unwrap();
    let jb = serde_json::to_string(&journal(&home, "tester", &rb.session_id)).unwrap();
    assert!(ja.contains("task-A") && !ja.contains("task-B") && !ja.contains("answer-B"));
    assert!(jb.contains("task-B") && !jb.contains("task-A") && !jb.contains("answer-A"));

    // same session, concurrent: second is refused by the lock
    let slow = start(vec![
        ok(text_body("create")),
        Step {
            delay_ms: 800,
            status: 200,
            body: text_body("s"),
        },
        ok(text_body("s2")),
    ])
    .await;
    let (es, _) = Setup::new(d.path(), &slow.url).engine();
    // a session on the slow endpoint (resume requires the same endpoint)
    let ra = run(&es, "create", None).await.unwrap();
    let first = tokio::spawn({
        let sid = ra.session_id.clone();
        async move { run(&es, "again", Some(&sid)).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let (e2, _) = Setup::new(d.path(), &slow.url).engine();
    let err = run(&e2, "clash", Some(&ra.session_id)).await.unwrap_err();
    assert_eq!(err.code(), "session_locked");
    assert_eq!(first.await.unwrap().unwrap().status, RunStatus::Completed);
}

const ARGS: &str = r#"{"path":"w.txt","content":"v"}"#;

fn r_start() -> Value {
    rec("run_started", json!({"run_id":"r0","system_sha256":"x"}))
}
fn r_user() -> Value {
    rec("user_message", json!({"run_id":"r0","content":"write it"}))
}
/// assistant message with one call: (provider call id, harness attempt id)
fn r_asst(call_id: &str, aid: &str) -> Value {
    rec(
        "assistant_message",
        json!({"run_id":"r0","content":null,
               "tool_calls":[{"id":call_id,"name":"write_file","arguments":ARGS}],
               "attempt_ids":[aid]}),
    )
}
fn r_attempt(call_id: &str, aid: &str) -> Value {
    rec(
        "tool_attempt",
        json!({"run_id":"r0","attempt_id":aid,"call_id":call_id,"name":"write_file",
               "arguments":ARGS,"effect":"mutating"}),
    )
}
fn r_result(call_id: &str, aid: &str) -> Value {
    rec(
        "tool_result",
        json!({"run_id":"r0","attempt_id":aid,"call_id":call_id,"status":"ok",
               "content":"wrote 1 bytes","truncated":false}),
    )
}

/// Crash after the attempt was made durable: no result, no run_finished.
fn seed_interrupted(s: &Setup, session: &str) {
    s.seed(
        session,
        &[
            r_start(),
            r_user(),
            r_asst("call-int", "att-int"),
            r_attempt("call-int", "att-int"),
        ],
    );
}

fn append_raw(p: &std::path::Path, bytes: &[u8]) {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(p)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

fn sidecars(s: &Setup, sid: &str) -> Vec<std::path::PathBuf> {
    let dir = s.session_path(sid).parent().unwrap().to_path_buf();
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("{sid}.torn-"))
        })
        .collect();
    v.sort();
    v
}

#[tokio::test]
async fn interrupted_tool_attempt_is_never_replayed_automatically() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("noted"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, _) = s.engine();
    let sid = "11111111-2222-3333-4444-555555555555";
    seed_interrupted(&s, sid);

    let err = run(&e, "continue", Some(sid)).await.unwrap_err();
    assert_eq!(err.code(), "interrupted_effect");
    assert!(err.to_string().contains("att-int"));
    assert_eq!(
        srv.requests.lock().unwrap().len(),
        0,
        "no model call, no replay"
    );
    assert!(!s.workspace().join("w.txt").exists());
    let j = journal(&s.home(), "tester", sid);
    assert_eq!(j.last().unwrap()["kind"], "run_finished");
    assert_eq!(j.last().unwrap()["status"], "uncertain");

    // Unknown ack id is rejected.
    // (the provider's call id is not an attempt id)
    for nope in ["nope", "call-int"] {
        let bad = run_ack(&e, "c", sid, &[nope], false).await.unwrap_err();
        assert_eq!(bad.code(), "unknown_ack");
    }

    // Operator acknowledgement records an uncertain result, still no replay.
    let o = run_ack(&e, "continue", sid, &["att-int"], false)
        .await
        .unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    assert!(!s.workspace().join("w.txt").exists());
    let req = srv.requests.lock().unwrap()[0].clone();
    assert!(req.contains("NOT replayed"));
}

const SID1: &str = "aaaaaaaa-0000-0000-0000-000000000001";
const SID2: &str = "aaaaaaaa-0000-0000-0000-000000000002";

// ---------------------------------------------------------------- S1

#[tokio::test]
async fn reused_provider_call_ids_do_not_mask_an_interrupted_attempt() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("noted"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, _) = s.engine();

    // (a) interrupted attempt AFTER an earlier, resolved turn that used the same provider id.
    s.seed(
        SID1,
        &[
            r_start(),
            r_user(),
            r_asst("call_0", "att-1"),
            r_attempt("call_0", "att-1"),
            r_result("call_0", "att-1"),
            r_asst("call_0", "att-2"),
            r_attempt("call_0", "att-2"),
        ],
    );
    let err = run(&e, "go", Some(SID1)).await.unwrap_err();
    assert_eq!(err.code(), "interrupted_effect");
    assert!(err.to_string().contains("att-2") && !err.to_string().contains("att-1"));

    // (b) interrupted attempt BEFORE a later turn that reuses the id and resolves it.
    s.seed(
        SID2,
        &[
            r_start(),
            r_user(),
            r_asst("call_0", "att-1"),
            r_attempt("call_0", "att-1"),
            r_asst("call_0", "att-2"),
            r_attempt("call_0", "att-2"),
            r_result("call_0", "att-2"),
        ],
    );
    let err = run(&e, "go", Some(SID2)).await.unwrap_err();
    assert_eq!(err.code(), "interrupted_effect");
    assert!(err.to_string().contains("att-1") && !err.to_string().contains("att-2"));
    assert_eq!(
        srv.requests.lock().unwrap().len(),
        0,
        "no model call, no replay"
    );
    assert!(!s.workspace().join("w.txt").exists());
}

#[tokio::test]
async fn live_run_with_reused_provider_call_ids_gets_distinct_attempt_ids() {
    let d = tempfile::tempdir().unwrap();
    let step = || ok(calls_body(&[("call_0", "list_dir", r#"{"path":"."}"#)]));
    let srv = start(vec![
        step(),
        step(),
        ok(text_body("done")),
        ok(text_body("again")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, _) = s.engine();
    let o = run(&e, "list twice", None).await.unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    let j = journal(&s.home(), "tester", &o.session_id);
    let ids = |kind: &str| -> Vec<String> {
        j.iter()
            .filter(|v| v["kind"] == kind)
            .map(|v| v["attempt_id"].as_str().unwrap().to_string())
            .collect()
    };
    let (att, res) = (ids("tool_attempt"), ids("tool_result"));
    assert_eq!(att.len(), 2);
    assert_ne!(att[0], att[1]);
    assert_eq!(att, res);
    // resume is clean: nothing dangling although the provider id repeated.
    let o2 = run(&e, "next", Some(&o.session_id)).await.unwrap();
    assert_eq!(o2.status, RunStatus::Completed);
}

// ---------------------------------------------------------------- S2 / S3

fn seed_torn_tool_attempt(s: &Setup, sid: &str) -> std::path::PathBuf {
    let p = s.seed(sid, &[r_start(), r_user(), r_asst("call-t", "att-t")]);
    append_raw(&p, b"{\"ts_ms\":1,\"kind\":\"tool_att");
    p
}

#[tokio::test]
async fn inspect_never_mutates_a_journal_with_a_torn_tail() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let p = seed_torn_tool_attempt(&s, SID1);
    let before = std::fs::read(&p).unwrap();
    let dir = p.parent().unwrap().to_path_buf();
    let listing = || {
        let mut v: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        v.sort();
        v
    };
    let files = listing();
    let st = SessionStore::new(&s.home(), "tester")
        .inspect(SID1)
        .unwrap();
    let t = st.torn_tail.expect("torn tail reported honestly");
    assert!(t.possible_tool_attempt);
    assert!(!st.repaired_tail);
    assert_eq!(st.dangling.len(), 1);
    assert!(st.dangling[0].from_torn_tail);
    assert_eq!(std::fs::read(&p).unwrap(), before, "journal byte-identical");
    assert_eq!(listing(), files, "no sidecar or marker created");
}

#[tokio::test]
async fn complete_but_corrupt_final_record_fails_closed_and_is_preserved() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("x"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, _) = s.engine();
    let p = s.seed(SID1, &[r_start(), r_user(), r_asst("call-t", "att-t")]);
    // newline-terminated, unparsable, could have been a tool_attempt
    append_raw(
        &p,
        b"{\"ts_ms\":1,\"kind\":\"tool_attempt\",\"run_id\":\"r0\",\"att BROKEN\n",
    );
    let before = std::fs::read(&p).unwrap();
    let err = run(&e, "go", Some(SID1)).await.unwrap_err();
    assert_eq!(err.code(), "journal_corrupt");
    assert_eq!(std::fs::read(&p).unwrap(), before, "bytes preserved");
    assert!(
        p.with_extension("attention").exists(),
        "operator-attention marker"
    );
    assert!(sidecars(&s, SID1).is_empty());
    assert_eq!(srv.requests.lock().unwrap().len(), 0);
    let err = SessionStore::new(&s.home(), "tester")
        .inspect(SID1)
        .unwrap_err();
    assert_eq!(err.code(), "journal_corrupt");
}

#[tokio::test]
async fn mid_journal_corruption_is_rejected_without_changes() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, _) = s.engine();
    let p = s.seed(SID1, &[r_start(), r_user()]);
    let mut text = std::fs::read_to_string(&p).unwrap();
    text.insert_str(0, "NOT JSON\n");
    std::fs::write(&p, &text).unwrap();
    let err = run(&e, "x", Some(SID1)).await.unwrap_err();
    assert_eq!(err.code(), "journal_corrupt");
    assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
}

#[tokio::test]
async fn torn_tail_that_may_be_a_tool_attempt_is_preserved_and_treated_as_interrupted() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("noted"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, sink) = s.engine();
    let p = seed_torn_tool_attempt(&s, SID1);
    let err = run(&e, "go", Some(SID1)).await.unwrap_err();
    assert_eq!(err.code(), "interrupted_effect");
    assert!(err.to_string().contains("att-t"));
    // torn bytes preserved in a sidecar; journal truncated to the last full record
    let side = sidecars(&s, SID1);
    assert_eq!(side.len(), 1);
    assert_eq!(
        std::fs::read(&side[0]).unwrap(),
        b"{\"ts_ms\":1,\"kind\":\"tool_att"
    );
    assert!(std::fs::read(&p).unwrap().ends_with(b"\n"));
    assert!(sink.events().iter().any(|e| matches!(
        &e.event,
        Event::SessionStarted {
            repaired_tail: true,
            ..
        }
    )));
    // the unknown-effect attempt is now explicit in the journal: still refused on a later resume
    let err = run(&e, "go again", Some(SID1)).await.unwrap_err();
    assert_eq!(err.code(), "interrupted_effect");
    assert_eq!(sidecars(&s, SID1).len(), 1);
    // after the operator acknowledges it, it is recorded uncertain and NOT replayed
    let o = run_ack(&e, "continue", SID1, &["att-t"], false)
        .await
        .unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    assert!(srv.requests.lock().unwrap()[0].contains("NOT replayed"));
    assert!(!s.workspace().join("w.txt").exists());
}

#[tokio::test]
async fn torn_tail_that_cannot_be_a_tool_attempt_is_repaired_with_bytes_preserved() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(text_body("one")),
        ok(text_body("two")),
        ok(text_body("three")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, _) = s.engine();
    let o = run(&e, "hi", None).await.unwrap();
    let sid = o.session_id;
    let p = s.session_path(&sid);
    // a known non-attempt kind
    append_raw(&p, b"{\"ts_ms\":1,\"kind\":\"user_mess");
    let o2 = run(&e, "again", Some(&sid)).await.unwrap();
    assert_eq!(o2.status, RunStatus::Completed);
    let side = sidecars(&s, &sid);
    assert_eq!(side.len(), 1);
    assert_eq!(
        std::fs::read(&side[0]).unwrap(),
        b"{\"ts_ms\":1,\"kind\":\"user_mess"
    );
    // kind not yet written, but there is no unanswered call, so it cannot be an attempt
    append_raw(&p, b"{\"ts_ms\":12");
    let o3 = run(&e, "third", Some(&sid)).await.unwrap();
    assert_eq!(o3.status, RunStatus::Completed);
    assert_eq!(sidecars(&s, &sid).len(), 2);
    for l in std::fs::read_to_string(&p).unwrap().lines() {
        serde_json::from_str::<Value>(l).unwrap();
    }
}

#[tokio::test]
async fn valid_final_record_missing_only_its_newline_is_kept() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("ok"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, _) = s.engine();
    let p = s.seed(SID1, &[r_start(), r_user()]);
    let mut b = std::fs::read(&p).unwrap();
    b.pop(); // drop final newline; record is complete and parses
    std::fs::write(&p, &b).unwrap();
    let o = run(&e, "go", Some(SID1)).await.unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    assert!(sidecars(&s, SID1).is_empty(), "nothing was deleted");
    let j = journal(&s.home(), "tester", SID1);
    assert_eq!(j[2]["kind"], "user_message");
    assert_eq!(j[2]["content"], "write it");
}

// ---------------------------------------------------------------- S4

#[tokio::test]
async fn resume_refuses_provider_endpoint_and_changed_instructions() {
    let d = tempfile::tempdir().unwrap();
    let a = start(vec![
        ok(text_body("one")),
        ok(text_body("two")),
        ok(text_body("three")),
    ])
    .await;
    let b = start(vec![ok(text_body("never"))]).await;
    let s = Setup::new(d.path(), &a.url);
    let (e, _) = s.engine();
    let o = run(&e, "hi", None).await.unwrap();
    let sid = o.session_id;

    // different endpoint serving the same model name
    let (eb, _) = Setup::new(d.path(), &b.url).engine();
    let err = run(&eb, "x", Some(&sid)).await.unwrap_err();
    assert_eq!(err.code(), "provider_mismatch");
    assert!(err.to_string().contains("endpoint"));
    assert!(
        !err.to_string().contains("127.0.0.1"),
        "no URL in the error"
    );
    assert_eq!(b.requests.lock().unwrap().len(), 0);

    // different provider kind recorded in the journal
    let kind = s.seed_with(SID1, json!({"provider": "something-else"}), &[]);
    let _ = kind;
    let err = run(&e, "x", Some(SID1)).await.unwrap_err();
    assert_eq!(err.code(), "provider_mismatch");

    // changed instructions: refused by default
    let mut s2 = Setup::new(d.path(), &a.url);
    s2.instructions = "Be verbose.";
    let (e2, sink2) = s2.engine();
    let err = run(&e2, "x", Some(&sid)).await.unwrap_err();
    assert_eq!(err.code(), "instructions_changed");
    assert_eq!(a.requests.lock().unwrap().len(), 1);
    // ...allowed only with the explicit flag, journaled and emitted
    let o2 = run_ack(&e2, "x", &sid, &[], true).await.unwrap();
    assert_eq!(o2.status, RunStatus::Completed);
    let j = journal(&s.home(), "tester", &sid);
    assert_eq!(
        j.iter()
            .filter(|v| v["kind"] == "instructions_changed")
            .count(),
        1
    );
    assert!(sink2
        .events()
        .iter()
        .any(|e| matches!(e.event, Event::InstructionsChanged { .. })));
    // the new instructions are now the session's: no flag needed again...
    let o3 = run(&e2, "y", Some(&sid)).await.unwrap();
    assert_eq!(o3.status, RunStatus::Completed);
    // ...and the old ones are now the mismatch
    let err = run(&e, "z", Some(&sid)).await.unwrap_err();
    assert_eq!(err.code(), "instructions_changed");
}

#[tokio::test]
async fn journal_records_endpoint_hash_not_the_url() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("one"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, _) = s.engine();
    let o = run(&e, "hi", None).await.unwrap();
    let raw = std::fs::read_to_string(s.session_path(&o.session_id)).unwrap();
    assert!(raw.contains(&e.provider.endpoint_id()));
    assert!(!raw.contains("127.0.0.1"));
}

// ---------------------------------------------------------------- lock

#[tokio::test]
async fn leftover_lock_file_with_dead_pid_does_not_block() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("ok"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let (e, _) = s.engine();
    let p = s.seed(SID1, &[]);
    std::fs::write(p.with_extension("lock"), "4294967").unwrap();
    let o = run(&e, "go", Some(SID1)).await.unwrap();
    assert_eq!(o.status, RunStatus::Completed);
}

// ---------------------------------------------------------------- S5

fn mkfifo(p: &std::path::Path) {
    assert!(std::process::Command::new("mkfifo")
        .arg(p)
        .status()
        .unwrap()
        .success());
}

#[tokio::test]
async fn fifo_in_workspace_is_denied_promptly_for_read_and_write() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            ("c1", "read_file", r#"{"path":"pipe"}"#),
            ("c2", "write_file", r#"{"path":"pipe","content":"x"}"#),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    mkfifo(&s.workspace().join("pipe"));
    let (e, sink) = s.engine();
    let o = tokio::time::timeout(std::time::Duration::from_secs(10), run(&e, "fifo", None))
        .await
        .expect("must not hang on a FIFO")
        .unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    let denied = sink
        .events()
        .iter()
        .filter(|e| matches!(e.event, Event::ToolDenied { .. }))
        .count();
    assert_eq!(denied, 2);
}

#[tokio::test]
async fn final_component_symlinks_are_denied_and_no_dirs_escape() {
    let d = tempfile::tempdir().unwrap();
    let outside = d.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            ("c1", "write_file", r#"{"path":"inlink","content":"PWNED"}"#),
            (
                "c2",
                "write_file",
                r#"{"path":"dangling","content":"PWNED"}"#,
            ),
            (
                "c3",
                "write_file",
                r#"{"path":"dlink/sub/deep/new.txt","content":"PWNED"}"#,
            ),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let ws = s.workspace();
    std::fs::write(ws.join("real.txt"), "REAL").unwrap();
    std::os::unix::fs::symlink(ws.join("real.txt"), ws.join("inlink")).unwrap();
    std::os::unix::fs::symlink(ws.join("nowhere"), ws.join("dangling")).unwrap();
    std::os::unix::fs::symlink(&outside, ws.join("dlink")).unwrap();
    let (e, sink) = s.engine();
    let o = run(&e, "links", None).await.unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    let denied = sink
        .events()
        .iter()
        .filter(|e| matches!(e.event, Event::ToolDenied { .. }))
        .count();
    assert_eq!(denied, 3);
    assert_eq!(
        std::fs::read_to_string(ws.join("real.txt")).unwrap(),
        "REAL"
    );
    assert!(!ws.join("nowhere").exists());
    assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
}
