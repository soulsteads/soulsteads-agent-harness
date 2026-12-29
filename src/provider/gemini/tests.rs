use super::*;
use axum::{extract::Request, routing::post, Router};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
const KEY: &str = "fixture-secret-key";
fn req() -> ModelRequest {
    ModelRequest {
        reasoning_effort: None,
        max_output_tokens: Some(128),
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
            description: "fixture".into(),
            parameters: json!({"type":"object","properties":{"path":{"type":"string"}}}),
        }],
        require_tool_call: false,
        max_response_bytes: 4096,
    }
}
fn client(url: &str) -> Gemini {
    crate::tls::ensure_provider();
    let mut key = reqwest::header::HeaderValue::from_static(KEY);
    key.set_sensitive(true);
    Gemini {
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
        max_tokens: Some(256),
        temperature: None,
        stream: false,
    }
}
fn response(parts: Value, reason: &str) -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":parts},"finishReason":reason}],"modelVersion":"fixture-model","usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":3,"cachedContentTokenCount":2}})
}
async fn fixture(
    handler: impl Fn(Value, usize) -> (axum::http::StatusCode, Value) + Clone + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let app = Router::new().route(
        "/v1beta/models/fixture-model:generateContent",
        post(move |r: Request| {
            let sink = sink.clone();
            let handler = handler.clone();
            async move {
                assert_eq!(r.headers()["x-goog-api-key"], KEY);
                assert!(!r.headers().contains_key("authorization"));
                assert!(r.uri().query().is_none());
                let bytes = axum::body::to_bytes(r.into_body(), 65536).await.unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                let n = {
                    let mut s = sink.lock().unwrap();
                    s.push(body.clone());
                    s.len()
                };
                let (status, out) = handler(body, n);
                (
                    status,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    out.to_string(),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1beta/models/fixture-model:generateContent",
        listener.local_addr().unwrap()
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen, task)
}
#[tokio::test]
async fn function_round_trip_uses_named_results_and_bounded_output() {
    let (url,seen,peer)=fixture(|_,n| if n==1 {(axum::http::StatusCode::OK,response(json!([{"text":"Checking."},{"functionCall":{"name":"read_file","args":{"path":"file.txt"}}}]),"STOP"))} else {(axum::http::StatusCode::OK,response(json!([{"text":"Done."}]),"STOP"))}).await;
    let api = client(&url);
    let mut r = req();
    let first = api.complete(&r).await.unwrap();
    assert_eq!(first.content.as_deref(), Some("Checking."));
    assert_eq!(first.tool_calls[0].name, "read_file");
    assert_eq!(first.usage.prompt_tokens, Some(10));
    r.messages.push(Message::Assistant {
        content: first.content,
        tool_calls: first.tool_calls,
    });
    r.messages.push(Message::Tool {
        tool_call_id: "gemini_0".into(),
        content: "file contents".into(),
    });
    assert_eq!(
        api.complete(&r).await.unwrap().content.as_deref(),
        Some("Done.")
    );
    let s = seen.lock().unwrap();
    assert_eq!(s.len(), 2);
    assert_eq!(s[0]["generationConfig"]["maxOutputTokens"], 128);
    assert_eq!(s[0]["systemInstruction"]["parts"][0]["text"], "system");
    assert_eq!(
        s[0]["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]["type"],
        "object"
    );
    assert_eq!(
        s[1]["contents"][2]["parts"][0]["functionResponse"]["name"],
        "read_file"
    );
    assert_eq!(
        s[1]["contents"][2]["parts"][0]["functionResponse"]["response"]["result"],
        "file contents"
    );
    peer.abort();
}
#[test]
fn refusals_signatures_secrets_and_malformed_outputs_fail_closed() {
    let r = req();
    for p in [
        json!([{"text":"hidden","thoughtSignature":"opaque"}]),
        json!([{"text":"hidden","thought":true}]),
        json!([{"functionCall":{"name":"read_file","args":{"nested":[KEY]}}}]),
        json!([{"unknown":{}}]),
        json!([{"functionCall":{"name":"other","args":{}}}]),
    ] {
        assert!(decode(response(p, "STOP").to_string().as_bytes(), KEY, &r).is_err());
    }
    assert!(decode(
        response(json!([{"text":"private"}]), "SAFETY")
            .to_string()
            .as_bytes(),
        KEY,
        &r
    )
    .is_err());
    let max = decode(
        response(
            json!([{"functionCall":{"name":"read_file","args":{}}}]),
            "MAX_TOKENS",
        )
        .to_string()
        .as_bytes(),
        KEY,
        &r,
    )
    .unwrap();
    assert_eq!(max.finish_reason.as_deref(), Some("length"));
    assert!(max.tool_calls.is_empty());
    assert!(decode(br#"{"candidates":[],"candidates":[]}"#, KEY, &r).is_err());
    assert!(decode(
        response(
            json!([{ "text":"fixture-" }, { "text":"secret-key" }]),
            "STOP"
        )
        .to_string()
        .as_bytes(),
        KEY,
        &r
    )
    .is_err());
    let repeated = response(
        json!([
            {"functionCall":{"name":"read_file","args":{"path":"a"}}},
            {"functionCall":{"name":"read_file","args":{"path":"b"}}}
        ]),
        "STOP",
    );
    assert!(decode(repeated.to_string().as_bytes(), KEY, &r).is_err());
    let counts = usage(&json!({"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":3,"thoughtsTokenCount":2}})).unwrap();
    assert_eq!(counts.completion_tokens, Some(5));
    assert_eq!(counts.details.reasoning_output_tokens, Some(2));
    let mut required = req();
    required.require_tool_call = true;
    assert!(decode(
        response(json!([{"text":"none"}]), "STOP")
            .to_string()
            .as_bytes(),
        KEY,
        &required
    )
    .is_err());
}
#[test]
fn configuration_and_history_reject_unsupported_features() {
    let mut cfg = ProviderConfig {
        kind: Some("gemini-generate-content".into()),
        api_key_env: Some("FIXTURE_KEY".into()),
        base_url: Some("https://example.test/v1beta".into()),
        ..Default::default()
    };
    assert!(cfg.kind().is_ok());
    assert!(base_url(&cfg).is_ok());
    cfg.base_url = Some("http://example.test/v1beta".into());
    assert!(base_url(&cfg).is_err());
    cfg.base_url = Some("http://127.0.0.1:8080/v1beta?key=secret".into());
    assert!(base_url(&cfg).is_err());
    cfg.stream = Some(true);
    assert!(cfg.kind().is_ok());
    cfg.stream = None;
    cfg.vision = Some(true);
    assert!(cfg.kind().is_err());
    let api = client("http://127.0.0.1:1/v1beta/models/fixture-model:generateContent");
    let mut r = req();
    r.messages.push(Message::Tool {
        tool_call_id: "unknown".into(),
        content: "result".into(),
    });
    assert!(api.body(&r).is_err());
    let mut r = req();
    r.require_tool_call = true;
    assert_eq!(
        api.body(&r).unwrap()["toolConfig"]["functionCallingConfig"]["mode"],
        "ANY"
    );
}
#[tokio::test]
async fn bounded_errors_and_timeouts_are_sanitized_and_never_retried() {
    let (url, seen, peer) = fixture(|_, _| {
        (
            axum::http::StatusCode::BAD_REQUEST,
            json!({"error":format!("private {KEY}")}),
        )
    })
    .await;
    let error = client(&url).complete(&req()).await.unwrap_err().to_string();
    assert!(!error.contains(KEY));
    assert!(!error.contains("private"));
    assert_eq!(seen.lock().unwrap().len(), 1);
    peer.abort();
    let (url, seen, peer) = fixture(|_, _| {
        (
            axum::http::StatusCode::OK,
            response(json!([{"text":"a".repeat(8000)}]), "STOP"),
        )
    })
    .await;
    assert!(client(&url).complete(&req()).await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 1);
    peer.abort();
    let calls = Arc::new(AtomicUsize::new(0));
    let sink = calls.clone();
    let app = Router::new().route(
        "/v1beta/models/fixture-model:generateContent",
        post(move || {
            let sink = sink.clone();
            async move {
                sink.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(1)).await;
                "late"
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1beta/models/fixture-model:generateContent",
        listener.local_addr().unwrap()
    );
    let peer = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    assert!(client(&url).complete(&req()).await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    peer.abort();
}

fn event(value: Value) -> String {
    format!("data: {value}\r\n\r\n")
}
fn streamed(reason: &str) -> String {
    [event(json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"Hello"}]}}],"modelVersion":"fixture-model"})), event(json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":" world"}]},"finishReason":reason}],"usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":3}}))].concat()
}
#[test]
fn stream_requires_single_terminal_and_clean_framing() {
    let r = req();
    let wire = streamed("STOP");
    let out = stream::decode_stream(wire.as_bytes(), KEY, &r).unwrap();
    assert_eq!(out.content.as_deref(), Some("Hello world"));
    assert_eq!(out.usage.completion_tokens, Some(3));
    assert!(stream::decode_stream(wire.trim_end().as_bytes(), KEY, &r).is_err());
    assert!(stream::decode_stream(
        event(json!({"candidates":[{"content":{"role":"model","parts":[{"text":"incomplete"}]}}]}))
            .as_bytes(),
        KEY,
        &r
    )
    .is_err());
    assert!(stream::decode_stream(
        format!("{wire}{}", event(json!({"candidates":[]}))).as_bytes(),
        KEY,
        &r
    )
    .is_err());
    assert!(stream::decode_stream(streamed("SAFETY").as_bytes(), KEY, &r).is_err());
    assert!(stream::decode_stream(wire.replace("Hello", KEY).as_bytes(), KEY, &r).is_err());
    assert!(stream::decode_stream(
        wire.replace("\"index\":0", "\"index\":0,\"index\":0")
            .as_bytes(),
        KEY,
        &r
    )
    .is_err());
    let part = event(
        json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"read_file","args":{"path":"file.txt"}}}]},"finishReason":"STOP"}]}),
    );
    let result = stream::decode_stream(part.as_bytes(), KEY, &r).unwrap();
    assert_eq!(result.tool_calls[0].name, "read_file");
}
#[tokio::test]
async fn streamed_http_holds_output_and_validates_media_type() {
    let count = Arc::new(AtomicUsize::new(0));
    let sink = count.clone();
    let app = Router::new().route(
        "/v1beta/models/fixture-model:streamGenerateContent",
        post(move |r: Request| {
            let sink = sink.clone();
            async move {
                assert_eq!(r.uri().query(), Some("alt=sse"));
                assert_eq!(r.headers()["x-goog-api-key"], KEY);
                let n = sink.fetch_add(1, Ordering::SeqCst);
                let ty = if n == 0 {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                ([(axum::http::header::CONTENT_TYPE, ty)], streamed("STOP"))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1beta/models/fixture-model:generateContent",
        listener.local_addr().unwrap()
    );
    let peer = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut api = client(&url);
    api.stream = true;
    let fragments = AtomicUsize::new(0);
    let callback = |_: &str| {
        fragments.fetch_add(1, Ordering::SeqCst);
    };
    assert_eq!(
        api.complete_streaming(&req(), &callback)
            .await
            .unwrap()
            .content
            .as_deref(),
        Some("Hello world")
    );
    assert_eq!(fragments.load(Ordering::SeqCst), 0);
    assert!(api.complete_streaming(&req(), &callback).await.is_err());
    assert_eq!(count.load(Ordering::SeqCst), 2);
    peer.abort();
}

#[tokio::test]
async fn cancellation_drops_the_request_without_retry() {
    let count = Arc::new(AtomicUsize::new(0));
    let sink = count.clone();
    let app = Router::new().route(
        "/v1beta/models/fixture-model:generateContent",
        post(move || {
            let sink = sink.clone();
            async move {
                sink.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<()>().await;
                "unreachable"
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1beta/models/fixture-model:generateContent",
        listener.local_addr().unwrap()
    );
    let peer = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let task = tokio::spawn(async move { client(&url).complete(&req()).await });
    tokio::time::timeout(Duration::from_secs(1), async {
        while count.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(count.load(Ordering::SeqCst), 1);
    peer.abort();
}
