//! Account-free HTTP capture through the actual Harness CLI.
mod common;

use common::*;
use serde_json::Value;
use std::process::{Command, Output};

const FIXED: &str = r#"
[provider.reasoning]
model = "fake-model"
supported_levels = ["low", "medium"]
mode = "fixed"
baseline = "medium"
"#;
const ADAPTIVE: &str = r#"
[provider.reasoning]
model = "fake-model"
supported_levels = ["low", "high"]
mode = "adaptive"
baseline = "low"
elevated = "high"
max_escalations = 1

[hooks.before_stop]
enabled = true
prompt = "Check acceptance criteria."
"#;
const CONTINUE: &str = r#"{"decision":"continue","reason":"Missing check","unmet_criteria":["the file still needs verification"],"next_action":"Read the test file again"}"#;
const BLOCKED: &str = r#"{"decision":"blocked","reason":"Needs approval","blocker":"operator must authorize access"}"#;

async fn run(s: &Setup<'_>) -> (Output, Vec<Value>) {
    let cfg = s.config_path();
    let home = s.home();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .arg("--config")
            .arg(cfg)
            .arg("--home")
            .arg(home)
            .args(["run", "Check the fixture file"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let events = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}")))
        .collect();
    (out, events)
}

fn requests(server: &FakeServer) -> Vec<Value> {
    server
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|raw| serde_json::from_str(raw).unwrap())
        .collect()
}

fn tool(id: &str) -> Step {
    ok(calls_body(&[(
        id,
        "read_file",
        r#"{"path":"fixture.txt"}"#,
    )]))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fixed_maps_every_working_request_and_omission_keeps_old_wire_shape() {
    for (extra, expected) in [(FIXED, Some("medium")), ("", None)] {
        let server = start(vec![tool("read1"), ok(text_body("done"))]).await;
        let dir = tempfile::tempdir().unwrap();
        let mut s = Setup::new(dir.path(), &server.url);
        s.extra_toml = extra;
        s.provider_extra = "max_tokens = 80";
        std::fs::write(s.workspace().join("fixture.txt"), "trusted fixture bytes").unwrap();
        let (out, events) = run(&s).await;
        assert!(out.status.success(), "{events:?}");
        let requests = requests(&server);
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1]["messages"].as_array().unwrap().last().unwrap()["role"],
            "tool"
        );
        for req in requests {
            assert_eq!(req["model"], "fake-model");
            assert_eq!(req["reasoning_effort"].as_str(), expected);
            if expected.is_some() {
                assert_eq!(req["max_completion_tokens"], 80);
                assert!(req.get("max_tokens").is_none());
            } else {
                assert_eq!(req["max_tokens"], 80);
                assert!(req.get("max_completion_tokens").is_none());
                assert!(req.get("reasoning_effort").is_none());
            }
        }
        let model_events: Vec<_> = events
            .iter()
            .filter(|e| e["type"] == "model_request")
            .collect();
        assert_eq!(model_events.len(), 2);
        for event in model_events {
            assert_eq!(event["requested_reasoning_effort"].as_str(), expected);
            if expected.is_some() {
                assert_eq!(event["reasoning_effort_reason"], "fixed");
            } else {
                assert!(event.get("requested_reasoning_effort").is_none());
                assert!(event.get("reasoning_effort_reason").is_none());
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adaptive_sets_one_replan_request_then_steps_back_without_switching_models() {
    let server = start(vec![
        tool("read1"),
        ok(text_body("first draft")),
        ok(text_body(CONTINUE)),
        tool("read2"),
        ok(text_body("second draft")),
        ok(text_body(CONTINUE)),
        ok(text_body("third draft")),
        ok(text_body(BLOCKED)),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut s = Setup::new(dir.path(), &server.url);
    s.extra_toml = ADAPTIVE;
    s.provider_extra = "max_tokens = 80";
    std::fs::write(s.workspace().join("fixture.txt"), "same file").unwrap();
    let (_out, events) = run(&s).await;
    assert_eq!(events.last().unwrap()["status"], "blocked", "{events:?}");
    let req = requests(&server);
    assert!(req.iter().all(|body| body["model"] == "fake-model"));
    for body in &req {
        assert_eq!(body["max_completion_tokens"], 80);
        assert!(body.get("max_tokens").is_none());
    }
    assert_eq!(
        req.iter()
            .map(|body| body["reasoning_effort"].as_str())
            .collect::<Vec<_>>(),
        [
            Some("low"),
            Some("low"),
            None,
            Some("high"),
            Some("low"),
            None,
            Some("low"),
            None
        ]
    );
    assert_eq!(
        req[4]["messages"].as_array().unwrap().last().unwrap()["role"],
        "tool"
    );
    let elevated: Vec<_> = events
        .iter()
        .filter(|e| e["requested_reasoning_effort"] == "high")
        .collect();
    assert_eq!(elevated.len(), 1);
    assert_eq!(
        elevated[0]["reasoning_effort_reason"],
        "before_stop_continue"
    );
    assert!(events
        .iter()
        .all(|e| e.get("honored_reasoning_effort").is_none()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn policy_denial_and_exhausted_turns_are_not_escalation_signals() {
    let server = start(vec![
        tool("denied1"),
        ok(text_body("not authorized")),
        // Even an incorrect checker Continue is not a reason to raise effort
        // after a real authorization denial in the working evidence.
        ok(text_body(CONTINUE)),
        ok(text_body("ask the operator")),
        ok(text_body(BLOCKED)),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut s = Setup::new(dir.path(), &server.url);
    s.extra_toml = ADAPTIVE;
    s.grants_extra = r#"approval = {read_file="ask"}"#;
    let (_out, events) = run(&s).await;
    assert!(
        events.iter().any(|e| e["type"] == "tool_denied"),
        "{events:?}"
    );
    assert_eq!(events.last().unwrap()["status"], "blocked");
    assert_eq!(
        requests(&server)
            .iter()
            .map(|body| body["reasoning_effort"].as_str())
            .collect::<Vec<_>>(),
        [Some("low"), Some("low"), None, Some("low"), None]
    );

    let server = start(vec![ok(text_body("draft")), ok(text_body(CONTINUE))]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut s = Setup::new(dir.path(), &server.url);
    s.extra_toml = ADAPTIVE;
    s.limits = "max_turns = 2";
    let (_out, events) = run(&s).await;
    assert_eq!(
        events.last().unwrap()["status"],
        "limit_exceeded",
        "{events:?}"
    );
    assert_eq!(
        requests(&server)
            .iter()
            .map(|body| body["reasoning_effort"].as_str())
            .collect::<Vec<_>>(),
        [Some("low"), None]
    );

    let server = start(vec![ok(text_body("draft"))]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut s = Setup::new(dir.path(), &server.url);
    s.extra_toml = ADAPTIVE;
    s.limits = "max_session_tokens = 2";
    let (_out, events) = run(&s).await;
    let finished = events.last().unwrap();
    assert_eq!(finished["status"], "failed");
    assert!(finished["reason"]
        .as_str()
        .unwrap()
        .contains("max_session_tokens"));
    assert_eq!(requests(&server).len(), 1);
    assert_eq!(requests(&server)[0]["reasoning_effort"], "low");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupported_effort_and_static_conflict_are_explicit_before_the_wire() {
    let server = start(vec![]).await;
    for (suffix, provider, expected) in [
        (
            FIXED.replace("baseline = \"medium\"", "baseline = \"high\""),
            "",
            "supported_levels",
        ),
        (
            FIXED.to_owned(),
            r#"extra_body = {reasoning_effort="high"}"#,
            "extra_body.reasoning_effort",
        ),
        (
            FIXED.to_owned(),
            r#"kind = "openai-responses"
api_key_env = "HARNESS_FIXTURE_UNUSED_API_KEY""#,
            "requires openai-compat",
        ),
        (
            ADAPTIVE.replace(
                "[hooks.before_stop]\nenabled = true",
                "[hooks.before_stop]\nenabled = false",
            ),
            "",
            "requires enabled hooks.before_stop",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Setup::new(dir.path(), &server.url);
        s.extra_toml = &suffix;
        s.provider_extra = provider;
        let (out, events) = run(&s).await;
        assert!(!out.status.success());
        assert!(
            events.iter().any(|e| e["message"]
                .as_str()
                .is_some_and(|msg| msg.contains(expected))),
            "{expected}: {events:?}"
        );
    }
    assert!(requests(&server).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicitly_refused_output_does_not_reach_the_checker_or_raise_effort() {
    let refusal_json = serde_json::json!({"choices":[{"index":0,"finish_reason":"stop",
        "message":{"content":null,"refusal":"private refusal body"}}]})
    .to_string();
    let refusal_sse = sse(&[
        serde_json::json!({"choices":[{"index":0,"delta":{"refusal":"private refusal body"}}]}),
        serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
    ]);
    for (fixture, provider) in [(refusal_json, ""), (refusal_sse, "stream = true")] {
        let server = start(vec![ok(fixture)]).await;
        let dir = tempfile::tempdir().unwrap();
        let mut s = Setup::new(dir.path(), &server.url);
        s.extra_toml = ADAPTIVE;
        s.provider_extra = provider;
        let (out, events) = run(&s).await;
        assert!(!out.status.success(), "{events:?}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("private refusal body"));
        assert_eq!(requests(&server).len(), 1);
        assert_eq!(requests(&server)[0]["reasoning_effort"], "low");
        assert!(
            !events.iter().any(|e| e["type"] == "before_stop_check"),
            "{events:?}"
        );
    }
}
