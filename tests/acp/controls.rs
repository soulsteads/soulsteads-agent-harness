//! Exercise both ACP editor selectors through the real stdio process.
use super::*;

fn option<'a>(wire: &'a Value, id: &str) -> Option<&'a Value> {
    wire["configOptions"]
        .as_array()?
        .iter()
        .find(|item| item["id"] == id)
}

#[tokio::test]
async fn plan_restricts_tools_and_build_returns_to_profile_approvals() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(calls_body(&[
            ("inspect", "read_file", r#"{"path":"notes.txt"}"#),
            ("unoffered", "write_file", WRITE),
        ])),
        ok(text_body("Plan proposed")),
        ok(calls_body(&[("execute", "write_file", WRITE)])),
        ok(text_body("Build complete")),
    ])
    .await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.grants_extra = "approval={read_file='ask',write_file='ask'}";
    let ws = setup.workspace();
    std::fs::write(ws.join("notes.txt"), "PLAN-MARKER").unwrap();
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&setup), async |cx| {
            init(&cx).await;
            let created = cx
                .send_request(s::NewSessionRequest::new(ws.clone()))
                .block_task()
                .await?;
            let sid = created.session_id.0.to_string();
            assert_eq!(created.modes.unwrap().current_mode_id.0.as_ref(), "build");
            let selected = cx
                .send_request(s::SetSessionConfigOptionRequest::new(
                    sid.clone(),
                    "mode",
                    "plan",
                ))
                .block_task()
                .await?;
            assert_eq!(
                option(&serde_json::to_value(selected).unwrap(), "mode").unwrap()["currentValue"],
                "plan"
            );
            let bad = cx
                .send_request(s::SetSessionModeRequest::new(sid.clone(), "unrestricted"))
                .block_task()
                .await;
            assert_eq!(code(&bad.unwrap_err()), -32602);
            let response = prompt(&cx, &sid, text("Inspect notes and propose a plan.")).await?;
            assert_eq!(response.stop_reason, s::StopReason::EndTurn);
            assert!(!ws.join("a.txt").exists());
            assert_eq!(rec.perms.lock().unwrap().len(), 1, "only the read can ask");

            let fork = cx
                .send_request(s::ForkSessionRequest::new(sid.clone(), ws.clone()))
                .block_task()
                .await?;
            assert_eq!(fork.modes.unwrap().current_mode_id.0.as_ref(), "plan");
            let resumed = cx
                .send_request(s::ResumeSessionRequest::new(sid.clone(), ws.clone()))
                .block_task()
                .await?;
            assert_eq!(resumed.modes.unwrap().current_mode_id.0.as_ref(), "plan");
            cx.send_request(s::SetSessionModeRequest::new(sid.clone(), "build"))
                .block_task()
                .await?;
            prompt(&cx, &sid, text("Implement the plan.")).await?;
            assert_eq!(rec.perms.lock().unwrap().len(), 2);
            assert_eq!(std::fs::read(ws.join("a.txt")).unwrap(), b"hello");
            let journal = journal(&setup, &sid);
            let writes: Vec<_> = journal
                .iter()
                .filter(|r| r["kind"] == "tool_attempt" && r["name"] == "write_file")
                .collect();
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0]["call_id"], "execute");
            assert!(!journal.iter().any(|r| r["kind"] == "grants_changed"));
            Ok(())
        })
        .await
        .unwrap();
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    let plan: Value = serde_json::from_str(&requests[0]).unwrap();
    assert!(plan["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("Plan mode"));
    let tool_names = |request: Value| -> Vec<String> {
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(tool_names(plan), ["list_dir", "read_file"]);
    assert!(requests[1].contains("PLAN-MARKER"));
    let build: Value = serde_json::from_str(&requests[2]).unwrap();
    assert!(!build["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("Plan mode"));
    assert_eq!(tool_names(build), ["list_dir", "read_file", "write_file"]);
}

#[tokio::test]
async fn active_turn_rejects_control_changes() {
    let dir = tempfile::tempdir().unwrap();
    let (server, received, release) =
        start_with_response_gate(vec![ok(text_body("finished"))], 0).await;
    let setup = Setup::new(dir.path(), &server.url);
    let mut peer = Raw::spawn(&setup);
    peer.call(1, "initialize", json!({"protocolVersion":1}))
        .await;
    let result = peer
        .call(
            2,
            "session/new",
            json!({"cwd":setup.workspace(),"mcpServers":[]}),
        )
        .await;
    let sid = &result["result"]["sessionId"];
    peer.send(
        &json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{
        "sessionId":sid,"prompt":[{"type":"text","text":"wait here"}]}})
        .to_string(),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(10), received)
        .await
        .unwrap()
        .unwrap();
    for (id, method, params) in [
        (
            4,
            "session/set_mode",
            json!({"sessionId":sid,"modeId":"plan"}),
        ),
        (
            5,
            "session/set_config_option",
            json!({"sessionId":sid,"configId":"mode","value":"plan"}),
        ),
    ] {
        let denied = peer.call(id, method, params).await;
        assert_eq!(denied["error"]["code"], -32602);
        assert!(denied.to_string().contains("active turn"));
    }
    release.send(()).unwrap();
    loop {
        let frame = peer.recv().await;
        if frame["id"] == 3 {
            assert_eq!(frame["result"]["stopReason"], "end_turn");
            break;
        }
    }
    let resumed = peer
        .call(
            6,
            "session/resume",
            json!({"sessionId":sid,"cwd":setup.workspace(),"mcpServers":[]}),
        )
        .await;
    assert_eq!(resumed["result"]["modes"]["currentModeId"], "build");
}

#[tokio::test]
async fn effort_uses_declared_levels_and_an_alternate_model_gets_no_override() {
    let dir = tempfile::tempdir().unwrap();
    let server = start((0..4).map(|_| ok(text_body("ok"))).collect()).await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.extra_toml = r#"
[provider.reasoning]
model = "fake-model"
supported_levels = ["low", "high"]
mode = "fixed"
baseline = "low"

[acp]
model_choices = ["alternate"]
"#;
    let mut peer = Raw::spawn(&setup);
    peer.call(1, "initialize", json!({"protocolVersion":1}))
        .await;
    let result = peer
        .call(
            2,
            "session/new",
            json!({"cwd":setup.workspace(),"mcpServers":[]}),
        )
        .await;
    let sid = &result["result"]["sessionId"];
    let effort = option(&result["result"], "effort").unwrap();
    assert_eq!(effort["category"], "thought_level");
    assert_eq!(effort["currentValue"], "default");
    assert_eq!(effort["options"].as_array().unwrap().len(), 3);

    for (id, key, value, expected_effort, invalid) in [
        (3, "effort", "high", Some("high"), false),
        (5, "effort", "medium", None, true),
        (7, "model", "alternate", None, false),
        (9, "model", "fake-model", Some("default"), false),
    ] {
        let changed = peer
            .call(
                id,
                "session/set_config_option",
                json!({
                    "sessionId":sid,"configId":key,"value":value
                }),
            )
            .await;
        if invalid {
            assert_eq!(changed["error"]["code"], -32602);
        } else {
            assert!(changed["result"].is_object(), "{changed}");
            assert_eq!(
                option(&changed["result"], "effort").and_then(|e| e["currentValue"].as_str()),
                expected_effort
            );
        }
        let response = peer
            .call(
                id + 1,
                "session/prompt",
                json!({
                    "sessionId":sid,"prompt":[{"type":"text","text":"reply"}]
                }),
            )
            .await;
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    }
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for (request, expected) in requests.iter().zip([
        ("fake-model", Some("high")),
        ("fake-model", Some("high")),
        ("alternate", None),
        ("fake-model", Some("low")),
    ]) {
        let request: Value = serde_json::from_str(request).unwrap();
        assert_eq!(request["model"], expected.0);
        assert_eq!(request["reasoning_effort"].as_str(), expected.1);
    }
}
