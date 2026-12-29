use super::*;
use axum::{extract::Request, routing::post, Router};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

const KEY: &str = "fixture-secret-key";
fn request() -> ModelRequest {
    ModelRequest {
        reasoning_effort: None,
        max_output_tokens: Some(256),
        messages: vec![
            Message::System {
                content: "system".into(),
            },
            Message::User {
                content: "hello".into(),
            },
        ],
        tools: vec![ToolDef {
            name: "read_file".into(),
            description: "Read fixture".into(),
            parameters: json!({"type":"object","properties":{}}),
        }],
        require_tool_call: false,
        max_response_bytes: 4096,
    }
}
fn client(url: &str) -> Anthropic {
    crate::tls::ensure_provider();
    let mut key = reqwest::header::HeaderValue::from_static(KEY);
    key.set_sensitive(true);
    Anthropic {
        client: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .read_timeout(Duration::from_millis(150))
            .build()
            .unwrap(),
        url: reqwest::Url::parse(url).unwrap(),
        endpoint_sha256: "fixture".into(),
        model: "fixture-model".into(),
        key,
        secret: KEY.into(),
        max_tokens: Some(512),
        temperature: None,
        stream: false,
    }
}
fn message(content: Value, stop: &str) -> Value {
    json!({"type":"message","role":"assistant","model":"fixture-model","stop_reason":stop,
        "content":content,"usage":{"input_tokens":10,"output_tokens":3,"cache_read_input_tokens":2,"cache_creation_input_tokens":1}})
}
async fn fixture(
    handler: impl Fn(Value, usize) -> (axum::http::StatusCode, Value) + Clone + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(move |req: Request| {
            let sink = sink.clone();
            let handler = handler.clone();
            async move {
                assert_eq!(req.headers()["x-api-key"], KEY);
                assert_eq!(req.headers()["anthropic-version"], "2023-06-01");
                assert!(!req.headers().contains_key("authorization"));
                let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                let index = {
                    let mut seen = sink.lock().unwrap();
                    seen.push(body.clone());
                    seen.len()
                };
                let (status, output) = handler(body, index);
                (
                    status,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    output.to_string(),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    let peer = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen, peer)
}

#[tokio::test]
async fn tool_round_trip_retains_ids_order_usage_and_output_cap() {
    let (url, seen, peer) = fixture(|_, n| (axum::http::StatusCode::OK, if n == 1 {
        message(json!([{"type":"text","text":"Checking."},{"type":"tool_use","id":"toolu_1","name":"read_file","input":{"path":"file.txt"}}]), "tool_use")
    } else { message(json!([{"type":"text","text":"Done."}]), "end_turn") })).await;
    let api = client(&url);
    let mut req = request();
    let first = api.complete(&req).await.unwrap();
    assert_eq!(first.content.as_deref(), Some("Checking."));
    assert_eq!(first.tool_calls.len(), 1);
    assert_eq!(first.usage.prompt_tokens, Some(13));
    assert_eq!(first.usage.details.cached_input_tokens, Some(2));
    req.messages.push(Message::Assistant {
        content: first.content,
        tool_calls: first.tool_calls,
    });
    req.messages.push(Message::Tool {
        tool_call_id: "toolu_1".into(),
        content: "fixture content".into(),
    });
    let second = api.complete(&req).await.unwrap();
    assert_eq!(second.content.as_deref(), Some("Done."));
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["system"], "system");
    assert_eq!(requests[0]["max_tokens"], 256);
    assert_eq!(
        requests[0]["tool_choice"]["disable_parallel_tool_use"],
        true
    );
    assert_eq!(requests[1]["messages"][1]["content"][1]["id"], "toolu_1");
    assert_eq!(
        requests[1]["messages"][2]["content"][0]["tool_use_id"],
        "toolu_1"
    );
    assert_eq!(
        requests[1]["messages"][2]["content"][0]["content"],
        "fixture content"
    );
    peer.abort();
}

#[test]
fn response_rejects_refusals_unknown_blocks_credentials_and_truncated_calls() {
    let req = request();
    let data = |v: Value| serde_json::to_vec(&v).unwrap();
    let err = decode(
        &data(message(
            json!([{"type":"text","text":"private refusal"}]),
            "refusal",
        )),
        KEY,
        &req,
    )
    .unwrap_err();
    assert!(!err.to_string().contains("private refusal"));
    for value in [
        message(json!([{"type":"text","text":KEY}]), "end_turn"),
        message(
            json!([{"type":"thinking","thinking":"private"}]),
            "end_turn",
        ),
        message(
            json!([{"type":"tool_use","id":"toolu_1","name":"unexpected","input":{}}]),
            "tool_use",
        ),
        message(
            json!([{"type":"tool_use","id":"toolu_1","name":"read_file","input":{}}]),
            "end_turn",
        ),
        message(
            json!([{"type":"tool_use","id":"toolu_1","name":"read_file","input":{}},{"type":"text","text":"late"}]),
            "tool_use",
        ),
    ] {
        assert!(decode(&data(value), KEY, &req).is_err());
    }
    let limited = decode(
        &data(message(
            json!([{"type":"tool_use","id":"partial"}]),
            "max_tokens",
        )),
        KEY,
        &req,
    )
    .unwrap();
    assert_eq!(limited.finish_reason.as_deref(), Some("length"));
    assert!(limited.content.is_none() && limited.tool_calls.is_empty());
}

#[test]
fn request_fails_closed_on_wrong_history_and_unsupported_inputs() {
    let api = client("http://127.0.0.1:1234/v1/messages");
    let mut req = request();
    req.messages.push(Message::Tool {
        tool_call_id: "unknown".into(),
        content: "value".into(),
    });
    assert!(api.request_body(&req).is_err());
    let mut req = request();
    req.tools.clear();
    req.require_tool_call = true;
    assert!(api.request_body(&req).is_err());
    let mut req = request();
    req.max_output_tokens = Some(0);
    assert!(api.request_body(&req).is_err());
    let mut req = request();
    req.messages.push(Message::System {
        content: "late".into(),
    });
    assert!(api.request_body(&req).is_err());
}

#[test]
fn destination_and_features_are_explicit_and_do_not_resolve_secrets() {
    let mut cfg = ProviderConfig {
        kind: Some("anthropic-messages".into()),
        api_key_env: Some("TEST_MISSING_KEY".into()),
        base_url: Some("https://api.example.test/v1".into()),
        ..Default::default()
    };
    assert!(cfg.kind().is_ok());
    assert!(base_url(&cfg).is_ok());
    for url in [
        "http://private.example/v1",
        "http://10.0.0.1/v1",
        "http://127.1/v1",
        "https://user@x/v1",
        "https://@x/v1",
        "https://x/v1?x=secret",
        "https://x/v1#fragment",
        "https://x/\\path",
    ] {
        cfg.base_url = Some(url.into());
        assert!(base_url(&cfg).is_err(), "{url}");
    }
    for url in ["http://127.0.0.1:8000/v1", "http://[::1]:8000/v1"] {
        cfg.base_url = Some(url.into());
        assert!(base_url(&cfg).is_ok());
    }
    cfg.stream = Some(true);
    assert!(cfg.kind().is_ok());
    cfg.stream = None;
    cfg.vision = Some(true);
    assert!(cfg.kind().is_err());
    cfg.vision = None;
    cfg.api_key_env = None;
    assert!(cfg.kind().is_err());
}

#[tokio::test]
async fn bounded_responses_errors_and_timeout_never_repeat_request() {
    let (url, seen, peer) = fixture(|_, _| {
        (
            axum::http::StatusCode::OK,
            message(json!([{"type":"text","text":"x".repeat(5000)}]), "end_turn"),
        )
    })
    .await;
    assert!(client(&url).complete(&request()).await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 1);
    peer.abort();
    let (url, seen, peer) = fixture(|_, _| {
        (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            json!({"error":KEY}),
        )
    })
    .await;
    let error = client(&url).complete(&request()).await.unwrap_err();
    assert!(!error.to_string().contains(KEY));
    assert_eq!(seen.lock().unwrap().len(), 1);
    peer.abort();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(move || {
            let calls = observed.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(1)).await;
                message(json!([{"type":"text","text":"late"}]), "end_turn").to_string()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    let peer = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    assert!(client(&url).complete(&request()).await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    peer.abort();
}

fn sse_event(kind: &str, value: Value) -> String {
    format!("event: {kind}\r\ndata: {value}\r\n\r\n")
}
fn stream_fixture(stop: &str) -> String {
    [
        sse_event("message_start", json!({"type":"message_start","message":{"type":"message","role":"assistant","model":"fixture-model","content":[],"stop_reason":null,"usage":{"input_tokens":10}}})),
        sse_event("content_block_start", json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})),
        sse_event("content_block_delta", json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}})),
        sse_event("content_block_stop", json!({"type":"content_block_stop","index":0})),
        sse_event("message_delta", json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":3}})),
        sse_event("message_stop", json!({"type":"message_stop"})),
    ].concat()
}
#[test]
fn streamed_messages_require_a_single_clean_terminal_lifecycle() {
    let req = request();
    let good = stream_fixture("end_turn");
    let output = stream::decode_stream(good.as_bytes(), KEY, &req).unwrap();
    assert_eq!(output.content.as_deref(), Some("Hello"));
    assert_eq!(output.usage.prompt_tokens, Some(10));
    assert_eq!(output.usage.completion_tokens, Some(3));
    assert!(stream::decode_stream(good.trim_end().as_bytes(), KEY, &req).is_err());
    assert!(stream::decode_stream(
        good.replace("\"index\":0", "\"index\":1").as_bytes(),
        KEY,
        &req
    )
    .is_err());
    assert!(stream::decode_stream(
        format!("{good}{}", sse_event("ping", json!({"type":"ping"}))).as_bytes(),
        KEY,
        &req
    )
    .is_err());
    assert!(stream::decode_stream(stream_fixture("refusal").as_bytes(), KEY, &req).is_err());
    assert!(stream::decode_stream(good.replace("Hello", KEY).as_bytes(), KEY, &req).is_err());
    assert!(stream::decode_stream(
        good.replace("\"index\":0", "\"index\":0,\"index\":0")
            .as_bytes(),
        KEY,
        &req
    )
    .is_err());
}
#[test]
fn streamed_tool_input_is_assembled_and_verified() {
    let mut wire = sse_event(
        "message_start",
        json!({"type":"message_start","message":{"type":"message","role":"assistant","content":[],"stop_reason":null,"usage":{"input_tokens":1}}}),
    );
    wire += &sse_event(
        "content_block_start",
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"read_file","input":{}}}),
    );
    for part in ["{\"path\":", "\"file.txt\"}"] {
        wire += &sse_event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":part}}),
        );
    }
    wire += &sse_event(
        "content_block_stop",
        json!({"type":"content_block_stop","index":0}),
    );
    wire += &sse_event(
        "message_delta",
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":2}}),
    );
    wire += &sse_event("message_stop", json!({"type":"message_stop"}));
    let result = stream::decode_stream(wire.as_bytes(), KEY, &request()).unwrap();
    assert_eq!(result.tool_calls[0].id, "toolu_1");
    assert_eq!(
        serde_json::from_str::<Value>(&result.tool_calls[0].arguments).unwrap()["path"],
        "file.txt"
    );
}
#[test]
fn duplicate_fields_and_nested_credential_echoes_are_rejected() {
    let req = request();
    assert!(decode(
        message(
            json!([{ "type":"text", "text":"fixture-" }, { "type":"text", "text":"secret-key" }]),
            "end_turn"
        )
        .to_string()
        .as_bytes(),
        KEY,
        &req
    )
    .is_err());
    let duplicate = br#"{"type":"message","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"a","text":"b"}]}"#;
    assert!(decode(duplicate, KEY, &req).is_err());
    for input in [json!({"nested": [KEY]}), json!({KEY: "value"})] {
        let body = message(
            json!([{"type":"tool_use","id":"toolu_1","name":"read_file","input":input}]),
            "tool_use",
        );
        assert!(decode(body.to_string().as_bytes(), KEY, &req).is_err());
    }
}

#[tokio::test]
async fn streaming_http_holds_output_and_rejects_unexpected_media() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(move |req: Request| {
            let seen = seen.clone();
            async move {
                let n = seen.fetch_add(1, Ordering::SeqCst);
                let body = axum::body::to_bytes(req.into_body(), 1024 * 1024)
                    .await
                    .unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap()["stream"],
                    true
                );
                let ty = if n == 0 {
                    "text/event-stream; charset=utf-8"
                } else {
                    "application/json"
                };
                (
                    [(axum::http::header::CONTENT_TYPE, ty)],
                    stream_fixture("end_turn"),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    let peer = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut api = client(&url);
    api.stream = true;
    let fragments = AtomicUsize::new(0);
    let callback = |_: &str| {
        fragments.fetch_add(1, Ordering::SeqCst);
    };
    let result = api.complete_streaming(&request(), &callback).await.unwrap();
    assert_eq!(result.content.as_deref(), Some("Hello"));
    assert_eq!(fragments.load(Ordering::SeqCst), 0);
    assert!(api.complete_streaming(&request(), &callback).await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    peer.abort();
}

#[tokio::test]
async fn dropping_request_cancels_without_a_retry() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(move || {
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<()>().await;
                "unreachable"
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    let peer = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let task = tokio::spawn(async move { client(&url).complete(&request()).await });
    tokio::time::timeout(Duration::from_secs(1), async {
        while calls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    peer.abort();
}
