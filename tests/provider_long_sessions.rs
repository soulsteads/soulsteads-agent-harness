//! Loopback qualification of token exhaustion and idle transport behavior.
mod common;

use axum::{
    body::{Body, Bytes},
    response::IntoResponse,
    routing::post,
    Router,
};
use common::Setup;
use futures::{stream, StreamExt};
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

#[derive(Clone, Copy)]
enum Protocol {
    ChatCompletions,
    Responses,
}

impl Protocol {
    fn route(self) -> &'static str {
        match self {
            Self::ChatCompletions => "/v1/chat/completions",
            Self::Responses => "/v1/responses",
        }
    }

    fn profile(self) -> &'static str {
        match self {
            Self::ChatCompletions => "kind = 'openai-compat'",
            Self::Responses => "kind = 'openai-responses'\napi_key_env = 'HARNESS_FIXTURE_KEY'",
        }
    }

    fn terminal(self, streaming: bool, limited: bool) -> String {
        let args = r#"{"path":"should-not-exist","content":"truncated provider text"}"#;
        match self {
            Self::ChatCompletions => {
                let tool = json!({"id":"call_fixture","type":"function",
                    "function":{"name":"write_file","arguments":args}});
                let message = if limited {
                    json!({"role":"assistant","content":"truncated provider text","tool_calls":[tool]})
                } else {
                    json!({"role":"assistant","content":"Complete after keepalives."})
                };
                let key = if streaming { "delta" } else { "message" };
                let finish = if limited { "length" } else { "stop" };
                let mut choice = json!({"index":0,"finish_reason":finish});
                choice[key] = message;
                let body = json!({"model":"fixture-served","choices":[choice],
                    "usage":{"prompt_tokens":19,"completion_tokens":11,
                             "completion_tokens_details":{"reasoning_tokens":7}}});
                if streaming {
                    format!("data: {body}\n\ndata: [DONE]\n\n")
                } else {
                    body.to_string()
                }
            }
            Self::Responses => {
                let (kind, response) = if limited {
                    (
                        "response.incomplete",
                        json!({"object":"response","id":"resp_fixture","status":"incomplete",
                        "error":null,"incomplete_details":{"reason":"max_output_tokens"},
                        "output":[{"type":"function_call","status":"incomplete","id":"fc_fixture",
                                   "call_id":"call_fixture","name":"write_file","arguments":args}]}),
                    )
                } else {
                    (
                        "response.completed",
                        json!({"object":"response","id":"resp_fixture","status":"completed",
                        "output":[{"type":"message","role":"assistant","status":"completed",
                                   "content":[{"type":"output_text","text":"Complete after keepalives.","annotations":[]}]}]}),
                    )
                };
                let mut response = response;
                response["model"] = json!("fixture-served");
                response["usage"] = json!({"input_tokens":19,"output_tokens":11,
                                           "output_tokens_details":{"reasoning_tokens":7}});
                if streaming {
                    let event = json!({"type":kind,"sequence_number":0,"response":response});
                    format!("event: {kind}\ndata: {event}\n\n")
                } else {
                    response.to_string()
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Delivery {
    TokenLimit,
    StallBeforeHeaders,
    StallInBody,
    Keepalives,
}

async fn responses(
    protocol: Protocol,
    streaming: bool,
    delivery: Delivery,
    calls: Arc<AtomicUsize>,
) -> impl IntoResponse {
    calls.fetch_add(1, Ordering::SeqCst);
    let media_type = if streaming {
        "text/event-stream"
    } else {
        "application/json"
    };
    let body = match delivery {
        Delivery::TokenLimit => Body::from(protocol.terminal(streaming, true)),
        Delivery::StallBeforeHeaders => {
            std::future::pending::<()>().await;
            unreachable!("fixture times out before response headers");
        }
        Delivery::StallInBody => {
            let prefix = if streaming {
                ": connection ready\n\n"
            } else {
                "{"
            };
            let first = stream::iter([Ok::<_, Infallible>(Bytes::from_static(prefix.as_bytes()))]);
            Body::from_stream(first.chain(stream::pending::<Result<Bytes, Infallible>>()))
        }
        Delivery::Keepalives => {
            let mut frames = vec![": still working\n\n".to_owned(); 3];
            frames.push(protocol.terminal(true, false));
            Body::from_stream(stream::iter(frames).then(|frame| async move {
                tokio::time::sleep(Duration::from_millis(360)).await;
                Ok::<_, Infallible>(Bytes::from(frame))
            }))
        }
    };
    ([("content-type", media_type)], body)
}

async fn exercise(
    protocol: Protocol,
    streaming: bool,
    delivery: Delivery,
) -> (Vec<Value>, Vec<Value>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let app = Router::new().route(
        protocol.route(),
        post(move || responses(protocol, streaming, delivery, count)),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let temp = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(temp.path(), &url);
    let profile = format!(
        "{}\nstream = {streaming}\nread_timeout_secs = 1",
        protocol.profile()
    );
    setup.provider_extra = &profile;
    setup.limits = "deadline_secs = 10\nretry_interrupted_stream = true";
    let mut cli = tokio::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
    cli.env_clear()
        .env("HOME", setup.home())
        .env("HARNESS_FIXTURE_KEY", "only-a-loopback-fixture-key")
        .arg("--config")
        .arg(setup.config_path())
        .arg("--home")
        .arg(setup.home())
        .args(["run", "Use the test provider.", "--format", "jsonl"])
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(8), cli.output())
        .await
        .unwrap()
        .unwrap();
    server.abort();
    let _ = server.await;
    let stdout = String::from_utf8(output.stdout).unwrap();
    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let run = events.last().unwrap_or_else(|| {
        panic!(
            "no run records: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    let session = run["session_id"].as_str().unwrap();
    let journal = std::fs::read_to_string(setup.session_path(session)).unwrap();
    let rows = journal
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(calls.load(Ordering::SeqCst), 1, "{stdout}");
    assert!(!setup.workspace().join("should-not-exist").exists());
    assert!(
        !stdout.contains("truncated provider text") && !journal.contains("truncated provider text")
    );
    assert!(!events.iter().any(|row| matches!(
        row["type"].as_str(),
        Some("provider_stream_retry" | "tool_attempt")
    )));
    (events, rows)
}

#[tokio::test]
async fn output_limits_discard_truncated_calls_and_keep_usage_for_both_adapters() {
    for protocol in [Protocol::ChatCompletions, Protocol::Responses] {
        for streaming in [false, true] {
            let (events, rows) = exercise(protocol, streaming, Delivery::TokenLimit).await;
            let end = events.last().unwrap();
            assert_eq!(end["status"], "limit_exceeded", "{end}");
            assert_eq!(end["reason"], "max_tokens");
            assert!(end["final_text"].is_null());
            assert!(!events.iter().any(|row| row["type"] == "assistant_delta"));
            let usage = rows
                .iter()
                .find(|row| row["kind"] == "model_usage")
                .unwrap();
            assert_eq!(usage["prompt_tokens"], 19);
            assert_eq!(usage["completion_tokens"], 11);
            assert_eq!(usage["details"]["reasoning_output_tokens"], 7);
        }
    }
}

#[tokio::test]
async fn idle_timeouts_stop_partial_streams_and_waiting_headers_without_an_extra_request() {
    for protocol in [Protocol::ChatCompletions, Protocol::Responses] {
        for (streaming, delivery, stage) in [
            (false, Delivery::StallBeforeHeaders, "send"),
            (false, Delivery::StallInBody, "read_body"),
            (true, Delivery::StallInBody, "stream_read"),
        ] {
            let (events, _) = exercise(protocol, streaming, delivery).await;
            let end = events.last().unwrap();
            assert_eq!(end["status"], "failed", "{end}");
            assert_eq!(end["provider_failure"]["kind"], "provider_idle_timeout");
            assert_eq!(end["provider_failure"]["stage"], stage);
            assert!(end["final_text"].is_null());
        }
    }
}

#[tokio::test]
async fn provider_stream_activity_renews_the_idle_timeout() {
    for protocol in [Protocol::ChatCompletions, Protocol::Responses] {
        let (events, _) = exercise(protocol, true, Delivery::Keepalives).await;
        let end = events.last().unwrap();
        assert_eq!(end["status"], "completed", "{end}");
        assert_eq!(end["final_text"], "Complete after keepalives.");
    }
}
