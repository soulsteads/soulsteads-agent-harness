mod common;

use axum::{
    http::{HeaderMap, StatusCode},
    routing::post,
    Router,
};
use serde_json::{json, Value};
use soulsteads_harness::{
    config::ProviderConfig,
    events::Event,
    provider::{ModelRequest, OpenAiCompat, Provider, ProviderDiagnostic, RouterErrorCategory},
    RunRequest, RunStatus,
};
use std::time::Duration;
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::sync::CancellationToken;

const REQUEST_ID: &str = "0123456789abcdef0123456789abcdef";
const KNOWN_ERROR: &[u8] = br#"{"error":{"message":"fixture provider prose","type":"invalid_request_error","code":"context_length_exceeded"}}"#;

async fn fixture_response(body: &[u8], request_ids: &[&str]) -> (String, JoinHandle<()>) {
    fixture(
        body,
        request_ids,
        StatusCode::BAD_REQUEST,
        "application/json",
    )
    .await
}

async fn fixture(
    body: &[u8],
    request_ids: &[&str],
    status: StatusCode,
    content_type: &'static str,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let body = body.to_vec();
    let mut headers = HeaderMap::new();
    headers.insert("content-type", content_type.parse().unwrap());
    for id in request_ids {
        headers.append("x-request-id", id.parse().unwrap());
    }
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || async move { (status, headers, body) }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}/v1"), server)
}

#[tokio::test]
async fn retains_only_a_validated_request_id_on_interrupted_streams() {
    let key = uuid::Uuid::new_v4().simple().to_string();
    let env = format!("FIXTURE_ROUTER_KEY_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(&env, &key);
    for (ids, expected) in [
        (vec![REQUEST_ID], Some(REQUEST_ID)),
        (vec!["invalid"], None),
        (vec![REQUEST_ID, REQUEST_ID], None),
        (vec![key.as_str()], None),
    ] {
        let (url, server) = fixture(
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n",
            &ids,
            StatusCode::OK,
            "text/event-stream",
        )
        .await;
        let provider = OpenAiCompat::from_config(&ProviderConfig {
            base_url: Some(url),
            model: Some("router-fixture".into()),
            stream: Some(true),
            api_key_env: Some(env.clone()),
            ..ProviderConfig::default()
        })
        .unwrap();
        let req = ModelRequest {
            reasoning_effort: None,
            max_output_tokens: Some(16),
            messages: vec![],
            tools: vec![],
            require_tool_call: false,
            max_response_bytes: 1024,
        };
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            provider.complete_streaming(&req, &|_| {}),
        )
        .await;
        server.abort();
        let _ = server.await;
        let error = result.unwrap().unwrap_err();
        let diag = ProviderDiagnostic::from_error(
            &error,
            1,
            &provider.endpoint_id(),
            provider.model(),
            true,
            None,
        )
        .unwrap();
        assert_eq!(diag.stage, "stream_incomplete");
        assert_eq!(diag.request_id.as_deref(), expected);
    }
    std::env::remove_var(&env);
}

async fn diagnostic_for(
    body: &[u8],
    ids: &[&str],
    api_key_env: Option<String>,
) -> ProviderDiagnostic {
    let (url, server) = fixture_response(body, ids).await;
    let provider = OpenAiCompat::from_config(&ProviderConfig {
        base_url: Some(url),
        model: Some("router-fixture".into()),
        api_key_env,
        ..ProviderConfig::default()
    })
    .unwrap();
    let request = ModelRequest {
        reasoning_effort: None,
        max_output_tokens: Some(16),
        messages: Vec::new(),
        tools: Vec::new(),
        require_tool_call: false,
        max_response_bytes: 1024,
    };
    let result = tokio::time::timeout(Duration::from_secs(5), provider.complete(&request)).await;
    server.abort();
    let _ = server.await;
    let error = result
        .expect("provider fixture request timed out")
        .expect_err("fixture returns HTTP 400");
    let diagnostic = ProviderDiagnostic::from_error(
        &error,
        1,
        &provider.endpoint_id(),
        provider.model(),
        false,
        None,
    )
    .unwrap();
    assert_eq!(diagnostic.http_status, Some(400));
    diagnostic
}

#[tokio::test]
async fn captures_only_validated_router_id_and_known_error_category() {
    let diagnostic = diagnostic_for(KNOWN_ERROR, &[REQUEST_ID], None).await;
    assert_eq!(diagnostic.request_id.as_deref(), Some(REQUEST_ID));
    assert_eq!(
        diagnostic.router_error_category,
        Some(RouterErrorCategory::ContextLengthExceeded)
    );
    let json = serde_json::to_string(&diagnostic).unwrap();
    assert!(!json.contains("fixture provider prose"));
    assert!(!json.contains("invalid_request_error"));
}

#[tokio::test]
async fn omits_unknown_error_code_and_invalid_or_duplicate_ids() {
    let body = br#"{"error":{"message":"fixture detail","code":"nonstandard_fixture_code"}}"#;
    for ids in [&["not-a-router-id"][..], &[REQUEST_ID, REQUEST_ID][..], &[]] {
        let diagnostic = diagnostic_for(body, ids, None).await;
        let value = serde_json::to_value(&diagnostic).unwrap();
        assert!(value.get("request_id").is_none());
        assert!(value.get("router_error_category").is_none());
        assert!(!value.to_string().contains("nonstandard_fixture_code"));
        let restored: ProviderDiagnostic = serde_json::from_value(value).unwrap();
        assert_eq!(restored, diagnostic);
    }
}

#[tokio::test]
async fn omits_error_category_when_body_was_truncated_after_valid_prefix() {
    let mut body = KNOWN_ERROR.to_vec();
    body.resize(4096, b' ');
    body.push(b'x');
    let diagnostic = diagnostic_for(&body, &[REQUEST_ID], None).await;
    assert!(diagnostic.detail.contains("2048 bytes read"));
    assert_eq!(diagnostic.router_error_category, None);
    assert_eq!(diagnostic.request_id.as_deref(), Some(REQUEST_ID));
}

#[tokio::test]
async fn omits_configured_credential_echo_even_when_it_has_request_id_shape() {
    let fixture_key = uuid::Uuid::new_v4().simple().to_string();
    let key_env = format!("FIXTURE_ROUTER_KEY_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(&key_env, &fixture_key);
    let diagnostic = diagnostic_for(KNOWN_ERROR, &[&fixture_key], Some(key_env.clone())).await;
    std::env::remove_var(key_env);
    assert!(
        diagnostic.request_id.is_none(),
        "configured credential was retained"
    );
}

#[tokio::test]
async fn keeps_router_metadata_out_of_run_outcome_events_and_show() {
    let (url, provider) = fixture_response(KNOWN_ERROR, &[REQUEST_ID]).await;
    let temp = tempfile::tempdir().unwrap();
    let setup = common::Setup::new(temp.path(), &url);
    let (engine, sink) = setup.engine();
    let outcome = engine
        .run(
            RunRequest {
                task: "Run the fixture.".into(),
                session_id: None,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    provider.abort();
    let _ = provider.await;
    assert_eq!(outcome.status, RunStatus::Failed);
    let journal = std::fs::read_to_string(setup.session_path(&outcome.session_id)).unwrap();
    let terminal = journal
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|record| record["kind"] == "run_finished")
        .unwrap();
    let mut expected = terminal["provider_failure"].as_object().unwrap().clone();
    assert_eq!(expected.remove("request_id").unwrap(), REQUEST_ID);
    assert_eq!(
        expected.remove("router_error_category").unwrap(),
        "context_length_exceeded"
    );
    assert_eq!(expected["http_status"], 400);

    let terminal_event = sink
        .events()
        .into_iter()
        .find(|envelope| matches!(&envelope.event, Event::RunFinished { .. }))
        .unwrap();
    let event = serde_json::to_value(terminal_event).unwrap();
    let shown = show(&setup, &outcome.session_id);
    let expected = serde_json::Value::Object(expected);
    let projections = [
        (
            "run outcome",
            outcome.error.unwrap()["provider_diagnostic"].clone(),
        ),
        ("run event", event["provider_failure"].clone()),
        ("show", shown["runs"][0]["provider_failure"].clone()),
    ];
    let differing: Vec<_> = projections
        .iter()
        .filter_map(|(name, value)| (value != &expected).then_some(*name))
        .collect();
    assert!(
        differing.is_empty(),
        "provider diagnostic projection differs in {differing:?}"
    );
}

fn show(setup: &common::Setup<'_>, session: &str) -> Value {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .arg("--config")
        .arg(setup.config_path())
        .arg("--home")
        .arg(setup.home())
        .args(["show", session])
        .output()
        .unwrap();
    assert!(output.status.success());
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
async fn keeps_compaction_router_metadata_in_the_journal_and_out_of_show() {
    let (url, provider) = fixture_response(KNOWN_ERROR, &[REQUEST_ID]).await;
    let temp = tempfile::tempdir().unwrap();
    let setup = common::Setup::new(temp.path(), &url);
    let sid = uuid::Uuid::new_v4().to_string();
    let mut history = Vec::new();
    for i in 0..4 {
        let run = format!("fixture-run-{i}");
        history.extend([
            common::rec(
                "run_started",
                json!({"run_id":run,"system_sha256":"fixture"}),
            ),
            common::rec(
                "user_message",
                json!({"run_id":run,"content":"Run the fixture."}),
            ),
            common::rec(
                "assistant_message",
                json!({"run_id":run,"content":"Done.","tool_calls":[]}),
            ),
            common::rec("run_finished", json!({"run_id":run,"status":"completed"})),
        ]);
    }
    let path = setup.seed(&sid, &history);
    let (engine, _) = setup.engine();
    let result = engine
        .compact(
            RunRequest {
                task: String::new(),
                session_id: Some(sid.clone()),
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            CancellationToken::new(),
        )
        .await;
    provider.abort();
    let _ = provider.await;
    assert!(result.is_err());
    let journal = std::fs::read_to_string(path).unwrap();
    let record = journal
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|record| record["kind"] == "compaction_finished")
        .unwrap();
    let stored = &record["result"]["diagnostic"];
    assert_eq!(stored["request_id"], REQUEST_ID);
    assert_eq!(stored["router_error_category"], "context_length_exceeded");
    let shown = show(&setup, &sid);
    let value = &shown["compaction_charges"][1]["diagnostic"];
    assert_eq!(value["http_status"], 400);
    assert!(value.get("request_id").is_none());
    assert!(value.get("router_error_category").is_none());
}

#[tokio::test]
async fn keeps_router_metadata_in_the_journal_and_out_of_a2a() {
    let (url, provider) = fixture_response(KNOWN_ERROR, &[REQUEST_ID]).await;
    let temp = tempfile::tempdir().unwrap();
    let mut setup = common::Setup::new(temp.path(), &url);
    let token = uuid::Uuid::new_v4().simple().to_string();
    let token_env = format!("FIXTURE_A2A_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(&token_env, &token);
    let cfg = format!("[a2a]\nenabled = true\nbind = \"127.0.0.1:0\"\ntoken_env = \"{token_env}\"\nrequest_timeout_secs = 5\n");
    setup.extra_toml = &cfg;
    let server = soulsteads_harness::a2a::start(setup.loaded(), setup.home()).await;
    std::env::remove_var(token_env);
    let server = server.unwrap();
    let response: serde_json::Value = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(8))
        .build().unwrap()
        .post(format!("http://{}/a2a", server.local_addr()))
        .bearer_auth(token)
        .header("a2a-version", "1.0")
        .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"message":{
            "messageId":"fixture-message","role":"ROLE_USER","parts":[{"text":"Run the fixture."}]
        }}}))
        .send().await.unwrap().json().await.unwrap();
    server.shutdown().await;
    provider.abort();
    let _ = provider.await;
    let task = &response["result"]["task"];
    assert_eq!(task["status"]["state"], "TASK_STATE_FAILED");
    let wire = response.to_string();
    for private in [
        REQUEST_ID,
        "context_length_exceeded",
        "fixture provider prose",
    ] {
        assert!(!wire.contains(private));
    }
    let context = task["contextId"].as_str().unwrap();
    let journal = std::fs::read_to_string(setup.session_path(context)).unwrap();
    for line in journal.lines() {
        let record: serde_json::Value = serde_json::from_str(line).unwrap();
        if record["kind"] == "run_finished" {
            assert_eq!(record["provider_failure"]["request_id"], REQUEST_ID);
            assert_eq!(
                record["provider_failure"]["router_error_category"],
                "context_length_exceeded"
            );
            assert!(!journal.contains("fixture provider prose"));
            return;
        }
    }
    panic!("the failed run did not record its ending");
}
