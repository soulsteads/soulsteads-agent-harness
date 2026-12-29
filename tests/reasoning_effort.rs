//! Account-free HTTP capture through the actual Harness CLI.
mod common;

use common::*;
use serde_json::{json, Value};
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
const RESPONSES_PROFILE: &str = r#"
kind = "openai-responses"
api_key_env = "HARNESS_TEST_RESPONSES_KEY"
responses_encrypted_replay = true
max_tokens = 128
"#;
const OPAQUE: &str = "opaque-responses-fixture";

async fn run(s: &Setup<'_>) -> (Output, Vec<Value>) {
    let cfg = s.config_path();
    let home = s.home();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .env("HARNESS_TEST_RESPONSES_KEY", "synthetic-loopback-key")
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

fn responses_output(items: Vec<Value>) -> Value {
    json!({"object":"response", "id":"resp_fixture", "status":"completed",
           "model":"fake-model", "output":items})
}

fn responses_tool(index: usize) -> Value {
    responses_output(vec![
        json!({"type":"reasoning", "id":format!("rs_{index}"), "summary":[],
               "encrypted_content":format!("{OPAQUE}-{index}")}),
        json!({"type":"function_call", "id":format!("fc_{index}"),
               "call_id":format!("call_{index}"), "status":"completed", "name":"read_file",
               "arguments":r#"{"path":"fixture.txt"}"#}),
    ])
}

fn responses_text(text: &str) -> Value {
    responses_output(vec![
        json!({"type":"message", "role":"assistant", "status":"completed",
                                "content":[{"type":"output_text", "text":text}]}),
    ])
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
async fn responses_effort_follows_multiple_tool_rounds_and_stays_out_of_checker() {
    for stream in [false, true] {
        let working = |body: Value| {
            if stream {
                ok(format!(
                    "data: {}\n\n",
                    json!({"type":"response.completed", "sequence_number":0, "response":body})
                ))
            } else {
                ok(body.to_string())
            }
        };
        let server = start(vec![
            working(responses_tool(0)),
            working(responses_tool(1)),
            working(responses_text("Initial check")),
            ok(responses_text(CONTINUE).to_string()),
            working(responses_tool(2)),
            working(responses_text("The fixture was checked")),
            ok(responses_text(BLOCKED).to_string()),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let mut s = Setup::new(dir.path(), &server.url);
        let profile = format!("{RESPONSES_PROFILE}\nstream = {stream}");
        s.provider_extra = &profile;
        s.extra_toml = ADAPTIVE;
        std::fs::write(s.workspace().join("fixture.txt"), "trusted fixture bytes").unwrap();
        let (out, events) = run(&s).await;
        let end = events.last().unwrap();
        assert_eq!(end["status"], "blocked", "{end}");
        let requests = requests(&server);
        assert_eq!(requests.len(), 7);
        for (wire, effort) in requests.iter().zip([
            Some("low"),
            Some("low"),
            Some("low"),
            None,
            Some("high"),
            Some("low"),
            None,
        ]) {
            assert_eq!(wire["model"], "fake-model");
            assert_eq!(wire["max_output_tokens"], 128);
            assert_eq!(wire["store"], false);
            assert!(wire.get("reasoning_effort").is_none());
            assert!(wire.get("previous_response_id").is_none());
            if let Some(effort) = effort {
                assert_eq!(wire["reasoning"], json!({"effort":effort}));
                assert_eq!(wire["include"], json!(["reasoning.encrypted_content"]));
                assert_eq!(wire["stream"], stream);
            } else {
                assert!(!wire.to_string().contains(OPAQUE));
                assert!(wire.get("tools").is_none() && wire.get("include").is_none());
                assert!(wire.get("reasoning").is_none());
                assert_eq!(wire["stream"], false);
            }
        }
        for (wire, indexes) in [
            (&requests[1], vec![0]),
            (&requests[2], vec![0, 1]),
            (&requests[4], vec![]),
            (&requests[5], vec![2]),
        ] {
            let input = wire["input"].as_array().unwrap();
            assert_eq!(
                input
                    .iter()
                    .filter(|item| item["type"] == "reasoning")
                    .count(),
                indexes.len()
            );
            for index in indexes {
                let output = responses_tool(index);
                let position = input
                    .iter()
                    .position(|item| item == &output["output"][0])
                    .unwrap();
                assert_eq!(input[position + 1], output["output"][1]);
                assert_eq!(
                    input[position + 2]["call_id"],
                    output["output"][1]["call_id"]
                );
                assert_eq!(input[position + 2]["type"], "function_call_output");
            }
        }
        assert_eq!(
            events.iter().filter(|e| e["type"] == "tool_result").count(),
            3
        );
        let log =
            std::fs::read_to_string(s.session_path(end["session_id"].as_str().unwrap())).unwrap();
        assert!(!log.contains(OPAQUE) && !String::from_utf8_lossy(&out.stdout).contains(OPAQUE));
    }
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
            "requires provider.responses_encrypted_replay = true",
        ),
        (
            FIXED.replace("fake-model", "other-model"),
            RESPONSES_PROFILE,
            "model must exactly match the configured provider model",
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
