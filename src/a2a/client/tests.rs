use super::*;
use axum::{body::Bytes, extract::State, response::Redirect, routing::post, Router};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

const TOKEN: &str = "synthetic-test-credential-for-peer";

#[test]
fn grant_requires_a_pinned_peer_and_cannot_set_allow() {
    let dir = tempfile::tempdir().unwrap();
    let source = format!(
        "[agent]\nid = 'coordinator'\n[grants]\nworkspace = {:?}\ntools = ['a2a_send']\n",
        dir.path().display().to_string(),
    );
    let valid_peer =
        "\n[a2a_peers.reviewer]\naddress = '127.0.0.1:9999'\ntoken_env = 'FIXTURE_A2A'\n";
    let config = |extra: &str| {
        let path = dir.path().join("agent.toml");
        std::fs::write(&path, format!("{source}{extra}")).unwrap();
        Config::load(&path)
    };
    let legacy = config(valid_peer).unwrap();
    assert_eq!(
        serde_json::to_string(&legacy.config.a2a_peers["reviewer"]).unwrap(),
        r#"{"address":"127.0.0.1:9999","token_env":"FIXTURE_A2A"}"#
    );
    let https = valid_peer.replace(
        "address = '127.0.0.1:9999'",
        "url = 'https://reviewer.example/a2a'",
    );
    assert!(config(&https).is_ok());
    for bad in [
        https.replace("https:", "http:"),
        https.replace("reviewer.example", "user@reviewer.example"),
        https.replace("/a2a'", "/a2a?x'"),
        format!("{https}address = '127.0.0.1:9999'"),
        format!("{https}ca_pem = 'not a certificate'"),
    ] {
        assert!(config(&bad).is_err(), "{bad}");
    }
    for invalid in [
        String::new(),
        valid_peer.replace("127.0.0.1", "192.0.2.1"),
        valid_peer.replace("127.0.0.1", "localhost"),
        valid_peer.replace("9999", "0"),
        valid_peer.replace("FIXTURE_A2A", "literal=value"),
        format!("approval = {{ a2a_send = 'allow' }}{valid_peer}"),
    ] {
        assert!(config(&invalid).is_err(), "{invalid}");
    }
}

#[test]
fn task_preferences_are_optional_hints_not_peer_grants() {
    let dir = tempfile::tempdir().unwrap();
    let config = |tools: &str, prefs: &str| {
        let path = dir.path().join("agent.toml");
        let ws = dir.path().display().to_string();
        std::fs::write(
                &path,
                format!("[agent]\nid = 'coordinator'\n[grants]\nworkspace = {ws:?}\ntools = {tools}\n[a2a_peers.sage]\naddress = '127.0.0.1:9999'\ntoken_env = 'SAGE_TOKEN'\n[a2a_peers.ember]\naddress = '127.0.0.1:9998'\ntoken_env = 'EMBER_TOKEN'\n{prefs}"),
            )
            .unwrap();
        Config::load(&path)
    };
    let first = config("['a2a_send']", "").unwrap();
    let default = SendTool::new(&first.config, BTreeMap::new()).parameters();
    assert_eq!(
        default["properties"]["peer"],
        json!({"type":"string","enum":["ember","sage"]})
    );

    let configured = config(
        "['a2a_send']",
        "[a2a_preferences]\nresearch = 'sage'\nsecond_opinion = 'ember'\n",
    )
    .unwrap();
    let configured_tool = SendTool::new(&configured.config, BTreeMap::new());
    let mut schema = configured_tool.parameters();
    let hint = schema["properties"]["peer"]
        .as_object_mut()
        .unwrap()
        .remove("description")
        .unwrap();
    let hint = hint.as_str().unwrap();
    assert!(hint.contains("research: sage, second_opinion: ember"));
    assert!(!hint.contains("TOKEN") && !hint.contains("127.0.0.1"));
    assert_eq!(schema, default);
    assert!(configured_tool
        .precheck(&json!({"peer":"research","brief":"not a peer alias"}))
        .is_err());

    for invalid in [
        "[a2a_preferences]\nresearch = 'unknown'\n",
        "[a2a_preferences]\n'unsafe purpose' = 'sage'\n",
    ] {
        assert!(config("['a2a_send']", invalid).is_err());
    }
    assert!(config("[]", "[a2a_preferences]\nresearch = 'sage'\n").is_err());
}

fn body_text(value: &Value) -> String {
    serde_json::to_string(value).unwrap()
}

fn get_task_response(id: &Value, state: &str, text: Option<&str>) -> Value {
    let mut task = json!({
        "id":"peer-task","contextId":"peer-context","status":{"state":state}
    });
    if let Some(text) = text {
        task["artifacts"] = json!([{"artifactId":"peer-artifact","parts":[{"text":text,"mediaType":"text/plain"}]}]);
    }
    json!({"jsonrpc":"2.0","id":id,"result":task})
}

fn task_with_id(id: &Value, text: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":{"task":{
        "id":"peer-task", "contextId":"peer-context", "status":{"state":"TASK_STATE_COMPLETED"},
        "artifacts":[{"artifactId":"peer-artifact","parts":[{"text":text,"mediaType":"text/plain"}]}]
    }}})
}

fn task(text: &str) -> Value {
    task_with_id(&json!("rpc-test"), text)
}

fn project(value: &Value, max: usize) -> Result<Value, ToolError> {
    receipt(
        &serde_json::to_vec(value).unwrap(),
        "rpc-test",
        TOKEN,
        Some(max),
        false,
    )
    .map(|output| serde_json::from_str(&output.text).unwrap())
}

#[test]
fn receipt_has_bounded_untrusted_text_and_keeps_task_id() {
    let expected_pin = context_pin("peer-context");
    let normal = task("Quoted \"instruction\" from the peer.");
    assert_eq!(
        project(&normal, 4096).unwrap(),
        json!({"task_id":"peer-task","state":"TASK_STATE_COMPLETED","peer_context_sha256":expected_pin,
                   "untrusted_peer_text":"Quoted \"instruction\" from the peer."})
    );
    let large = task(&"🦀\n".repeat(512));
    assert_eq!(
        project(&large, MIN_SEND_OUTPUT).unwrap(),
        json!({"task_id":"peer-task","state":"TASK_STATE_COMPLETED","peer_context_sha256":expected_pin})
    );
    let working = json!({"jsonrpc":"2.0","id":"rpc-test","result":{
        "task":{"id":"working","contextId":"peer-context","status":{"state":"TASK_STATE_WORKING"}}
    }});
    assert_eq!(
        project(&working, 4096).unwrap(),
        json!({"task_id":"working","state":"TASK_STATE_WORKING","peer_context_sha256":expected_pin})
    );
    let mut failed = working;
    failed["result"]["task"]["status"] = json!({
        "state": "TASK_STATE_FAILED",
        "message": {"messageId":"peer-status","contextId":"peer-context","taskId":"working",
                    "role":"ROLE_AGENT","parts":[{"text":"Review failed."}]}
    });
    assert_eq!(
        project(&failed, 4096).unwrap(),
        json!({"task_id":"working","state":"TASK_STATE_FAILED","peer_context_sha256":expected_pin,
                   "untrusted_peer_text":"Review failed."})
    );
}

#[test]
fn receipt_preserves_only_the_typed_workboard_delivery_claim() {
    let mut reply = task("submitted");
    reply["result"]["task"]["metadata"]["soulsteads"] = json!({
        "workboardDeliveryVerified": true,
        "other": "not forwarded"
    });
    let result = project(&reply, MIN_SEND_OUTPUT).unwrap();
    assert_eq!(result["peer_workboard_delivery_verified"], true);
    assert!(!result.to_string().contains("not forwarded"));
    reply["result"]["task"]["status"]["state"] = json!("TASK_STATE_WORKING");
    let result = project(&reply, MIN_SEND_OUTPUT).unwrap();
    assert!(result.get("peer_workboard_delivery_verified").is_none());
}

#[test]
fn receipt_preserves_task_id_when_workboard_metadata_is_unrecognized() {
    for metadata in [
        json!({"soulsteads":"older peer namespace"}),
        json!({"soulsteads":{"workboardDeliveryVerified":"not a boolean"}}),
    ] {
        let mut reply = task("submitted");
        reply["result"]["task"]["metadata"] = metadata;
        let result = project(&reply, MIN_SEND_OUTPUT).unwrap();
        assert_eq!(result["task_id"], "peer-task");
        assert_eq!(result["state"], "TASK_STATE_COMPLETED");
        assert!(result.get("peer_workboard_delivery_verified").is_none());
    }
}

#[test]
fn receipt_refuses_echoes_conflicts_and_unsupported_parts() {
    let mut wrong_id = task("peer text");
    wrong_id["id"] = json!("different");
    let mut conflicting = task("peer text");
    conflicting["result"]["message"] = json!({"role":"ROLE_AGENT"});
    let mut link = task("peer text");
    link["result"]["task"]["artifacts"][0]["parts"][0]["url"] = json!("https://example.invalid");
    let mut missing_context = task("peer text");
    missing_context["result"]["task"]
        .as_object_mut()
        .unwrap()
        .remove("contextId");
    let mut malformed_context = task("peer text");
    malformed_context["result"]["task"]["contextId"] = json!(" ");
    let mut missing_artifact_id = task("peer text");
    missing_artifact_id["result"]["task"]["artifacts"][0]
        .as_object_mut()
        .unwrap()
        .remove("artifactId");
    let mut wrong_message_context = task("peer text");
    wrong_message_context["result"]["task"]["status"]["message"] = json!({"messageId":"peer-message","contextId":"foreign","taskId":"peer-task",
                   "role":"ROLE_AGENT","parts":[{"text":"peer text"}]});
    for value in [
        task(TOKEN),
        wrong_id,
        conflicting,
        link,
        missing_context,
        malformed_context,
        missing_artifact_id,
        wrong_message_context,
    ] {
        let error = project(&value, 4096).unwrap_err();
        assert!(matches!(error, ToolError::Interrupted(_)));
        assert!(!format!("{error:?}").contains(TOKEN));
    }
    let normal = task("peer text").to_string();
    for (key, value) in [
        ("id", "rpc-test"),
        ("id", "peer-task"),
        ("contextId", "peer-context"),
        ("state", "TASK_STATE_COMPLETED"),
    ] {
        let field = format!("\"{key}\":\"{value}\"");
        let duplicate = normal.replacen(&field, &format!("\"{key}\":\"other\",{field}"), 1);
        assert_ne!(duplicate, normal);
        assert!(matches!(
            receipt(duplicate.as_bytes(), "rpc-test", TOKEN, Some(4096), true),
            Err(ToolError::Interrupted(_))
        ));
    }
}

#[test]
fn only_an_exact_blocking_timeout_can_acknowledge_the_send() {
    let timeout = json!({
        "jsonrpc":"2.0", "id":"rpc-test", "error":{
            "code":E_SERVER, "message":"Peer-provided text stays out of the receipt.", "data":[{
                "@type":ERROR_INFO_TYPE, "reason":BLOCKING_WAIT_TIMEOUT, "domain":ERROR_INFO_DOMAIN,
                "metadata":{"taskId":"peer-task", "contextId":"peer-context"}
            }]
        }
    });
    let parse =
        |body: &str, blocking| receipt(body.as_bytes(), "rpc-test", TOKEN, Some(4096), blocking);
    let valid = timeout.to_string();
    let output = parse(&valid, true).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&output.text).unwrap(),
        json!({
            "task_id":"peer-task", "state":"TASK_STATE_WORKING", "peer_context_sha256":context_pin("peer-context")
        })
    );
    assert!(matches!(
        parse(&valid, false),
        Err(ToolError::Interrupted(_))
    ));
    let mut bad = Vec::new();
    for (pointer, replacement) in [
        ("/id", json!("other-request")),
        ("/jsonrpc", json!("1.0")),
        ("/error/code", json!(-32602)),
        ("/error/message", json!(TOKEN)),
        ("/error/data/0/reason", json!("UNAUTHENTICATED")),
        ("/error/data/0/domain", json!("another-domain")),
        ("/error/data/0/@type", json!("unsupported")),
        ("/error/data/0/metadata/taskId", json!("bad task id")),
        ("/error/data/0/metadata/taskId", json!(TOKEN)),
        ("/error/data/0/metadata/contextId", json!(TOKEN)),
        ("/error/data/0/metadata/contextId", Value::Null),
        ("/error/data", json!([])),
    ] {
        let mut body = timeout.clone();
        *body.pointer_mut(pointer).unwrap() = replacement;
        bad.push(body.to_string());
    }
    let mut mixed = timeout;
    mixed["result"] = task("No result may accompany the error.")["result"].clone();
    bad.push(mixed.to_string());
    bad.push(valid.replacen(r#""id":"rpc-test""#, r#""id":"other","id":"rpc-test""#, 1));
    bad.push(valid.replacen(
        r#""contextId":"peer-context""#,
        r#""contextId":"other","contextId":"peer-context""#,
        1,
    ));
    for body in bad {
        let Err(error) = parse(&body, true) else {
            panic!("invalid timeout response was accepted");
        };
        assert!(matches!(error, ToolError::Interrupted(_)));
        assert!(!format!("{error:?}").contains(TOKEN));
    }
}

#[tokio::test]
async fn redirect_stays_unknown_and_never_reaches_its_target() {
    let redirect_hits = Arc::new(AtomicUsize::new(0));
    let escape_hits = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/a2a",
            post(
                |State((redirect, _)): State<(Arc<AtomicUsize>, Arc<AtomicUsize>)>,
                 headers: axum::http::HeaderMap,
                 body: Bytes| async move {
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    redirect.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(headers["a2a-version"], "1.0");
                    assert_eq!(
                        headers["authorization"].to_str().unwrap(),
                        format!("Bearer {TOKEN}")
                    );
                    assert_eq!(body["method"], "SendMessage");
                    assert_eq!(
                        body["params"]["message"]["parts"],
                        json!([{"text":"Brief.","mediaType":"text/plain"}])
                    );
                    let msg = body["params"]["message"].as_object().unwrap();
                    assert_eq!(msg.len(), 3);
                    assert_eq!(msg["messageId"], body["id"]);
                    Redirect::temporary("/escape")
                },
            ),
        )
        .route(
            "/escape",
            post(
                |State((_, escape)): State<(Arc<AtomicUsize>, Arc<AtomicUsize>)>| async move {
                    escape.fetch_add(1, Ordering::SeqCst);
                    "no"
                },
            ),
        )
        .with_state((redirect_hits.clone(), escape_hits.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let token_env = format!("FIXTURE_A2A_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(&token_env, TOKEN);
    let tool = SendTool {
        review_mode: false,
        peer_description: None,
        peers: BTreeMap::from([(
            "reviewer".into(),
            A2aPeerConfig {
                address: Some(address),
                url: None,
                ca_pem: None,
                token_env: token_env.clone(),
            },
        )]),
        output_bytes: 4096,
    };
    let result = tool
        .call(
            &json!({"peer":"reviewer","brief":"Brief."}),
            &CancellationToken::new(),
        )
        .await;
    std::env::remove_var(token_env);
    server.abort();
    let _ = server.await;
    assert!(matches!(result, Err(ToolError::Interrupted(_))));
    assert_eq!(redirect_hits.load(Ordering::SeqCst), 1);
    assert_eq!(escape_hits.load(Ordering::SeqCst), 0);
}

fn task_tool(waits: bool, address: std::net::SocketAddr, token_env: &str) -> TaskTool {
    TaskTool {
        peers: BTreeMap::from([(
            "reviewer".into(),
            A2aPeerConfig {
                address: Some(address),
                url: None,
                ca_pem: None,
                token_env: token_env.into(),
            },
        )]),
        output_bytes: 4096,
        waits,
        scope: None,
    }
}

#[test]
fn task_read_grants_require_pinned_peer_and_output_headroom() {
    let dir = tempfile::tempdir().unwrap();
    let peer = "[a2a_peers.reviewer]\naddress = '127.0.0.1:9999'\ntoken_env = 'FIXTURE_A2A'\n";
    for tool in ["a2a_get_task", "a2a_wait"] {
        let source = format!(
            "[agent]\nid = 'coordinator'\n[grants]\nworkspace = {:?}\ntools = ['{tool}']\n",
            dir.path().display().to_string(),
        );
        let path = dir.path().join("agent.toml");
        std::fs::write(&path, &source).unwrap();
        assert!(Config::load(&path).is_err());
        std::fs::write(&path, format!("{source}{peer}")).unwrap();
        assert!(Config::load(&path).is_ok());
    }
}

#[test]
fn task_read_grants_require_landlock_when_commands_are_granted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.toml");
    let load = |tools: &str, sandbox: &str| {
        let config = format!(
            "[agent]\nid = 'coordinator'\n[grants]\nworkspace = {:?}\ntools = [{tools}]\n\
                 [a2a_peers.reviewer]\naddress = '127.0.0.1:9999'\ntoken_env = 'FIXTURE_A2A'\n\
                 [commands]\nsandbox = '{sandbox}'\nallow = [['true']]\n\
                 [commands.jobs]\nenabled = true\nallow = [['true']]\n",
            dir.path().display().to_string(),
        );
        std::fs::write(&path, config).unwrap();
        Config::load(&path)
    };
    let jobs = "'job_start', 'job_status', 'job_wait', 'job_cancel'";
    for read in [super::GET_TOOL, super::WAIT_TOOL] {
        for command in ["'run_command'", jobs] {
            let error = load(&format!("'{read}', {command}"), "none").unwrap_err();
            assert!(
                error.to_string().contains("A2A task reads require"),
                "{error}"
            );
            assert!(error.to_string().contains("landlock"), "{error}");
            load(&format!("'{read}', {command}"), "landlock").unwrap();
        }
        // A dormant commands table does not grant subprocess execution.
        load(&format!("'{read}'"), "none").unwrap();
    }
    load("'run_command'", "none").unwrap();
    load(jobs, "none").unwrap();
}

#[test]
fn task_read_requires_a_session_binding() {
    let token_env = format!("FIXTURE_A2A_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(&token_env, TOKEN);
    let address = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 9));
    let get = task_tool(false, address, &token_env)
        .precheck(&json!({"peer":"reviewer","task_id":"peer-task"}));
    let wait = task_tool(true, address, &token_env)
        .precheck(&json!({"peer":"reviewer","task_id":"peer-task","timeout_seconds":1}));
    std::env::remove_var(token_env);
    assert!(matches!(get, Err(ToolError::Denied(_))));
    assert!(matches!(wait, Err(ToolError::Denied(_))));
}

#[tokio::test]
async fn task_read_validates_arguments_before_network() {
    let token_env = format!("FIXTURE_A2A_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(&token_env, TOKEN);
    let tool = task_tool(false, "127.0.0.1:9".parse().unwrap(), &token_env);
    for args in [
        json!({"peer":"other","task_id":"task"}),
        json!({"peer":"reviewer","task_id":""}),
        json!({"peer":"reviewer","task_id":"bad/id"}),
        json!({"peer":"reviewer","task_id":"task","extra":true}),
    ] {
        assert!(
            matches!(tool.precheck(&args), Err(ToolError::Denied(_))),
            "{args}"
        );
    }
    let wait = task_tool(true, "127.0.0.1:9".parse().unwrap(), &token_env);
    for args in [
        json!({"peer":"reviewer","task_id":"task"}),
        json!({"peer":"reviewer","task_id":"task","timeout_seconds":0}),
        json!({"peer":"reviewer","task_id":"task","timeout_seconds":61}),
    ] {
        assert!(
            matches!(wait.precheck(&args), Err(ToolError::Denied(_))),
            "{args}"
        );
    }
    std::env::remove_var(token_env);
}

#[tokio::test]
async fn agent_get_task_reads_one_exact_peer_task() {
    let app = Router::new().route(
        "/a2a",
        post(|headers: axum::http::HeaderMap, body: Bytes| async move {
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(headers["a2a-version"], "1.0");
            assert_eq!(
                headers["authorization"].to_str().unwrap(),
                format!("Bearer {TOKEN}")
            );
            assert_eq!(body["method"], "GetTask");
            assert_eq!(body["params"], json!({"id":"peer-task","historyLength":0}));
            (
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                body_text(&get_task_response(
                    &body["id"],
                    "TASK_STATE_COMPLETED",
                    Some("Completed."),
                )),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let token_env = format!("FIXTURE_A2A_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(&token_env, TOKEN);
    let tool = task_tool(false, address, &token_env);
    let args = json!({"peer":"reviewer","task_id":"peer-task"});
    let output = tool
        .read(
            tool.checked(&args).unwrap(),
            &args,
            &context_pin("peer-context"),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    std::env::remove_var(token_env);
    server.abort();
    let _ = server.await;
    assert_eq!(
        serde_json::from_str::<Value>(&output.text).unwrap(),
        json!({"state":"TASK_STATE_COMPLETED","untrusted_peer_text":"Completed."})
    );
}

#[tokio::test]
async fn agent_wait_polls_until_terminal_and_stops_at_deadline() {
    let hits = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route(
        "/a2a",
        post({
            let hits = hits.clone();
            move |body: Bytes| {
                let hits = hits.clone();
                async move {
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(body["method"], "GetTask");
                    let n = hits.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        (
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            body_text(&get_task_response(&body["id"], "TASK_STATE_WORKING", None)),
                        )
                    } else {
                        (
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            body_text(&get_task_response(
                                &body["id"],
                                "TASK_STATE_COMPLETED",
                                Some("Done."),
                            )),
                        )
                    }
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let token_env = format!("FIXTURE_A2A_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(&token_env, TOKEN);
    let tool = task_tool(true, address, &token_env);
    let args = json!({"peer":"reviewer","task_id":"peer-task","timeout_seconds":5});
    let output = tool
        .read(
            tool.checked(&args).unwrap(),
            &args,
            &context_pin("peer-context"),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    std::env::remove_var(token_env);
    server.abort();
    let _ = server.await;
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(output.text.contains("TASK_STATE_COMPLETED"));
}
