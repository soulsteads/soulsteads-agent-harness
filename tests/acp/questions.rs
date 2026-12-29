//! Exercise capability negotiation and the standard form wire through stdio.
use super::*;

const TOOL: &str = "ask_operator";
const CAPABILITY: &str = "soulsteads/operator-questions";
const ENABLED: &str = "[acp]\noperator_questions = true";
const ASK: &str = r#"{"question":"Which layout?","choices":["Compact","Detailed"]}"#;

fn setup<'a>(root: &'a std::path::Path, url: &'a str) -> Setup<'a> {
    let mut setup = Setup::new(root, url);
    setup.tools = &[TOOL, "write_file"];
    setup.grants_extra = "approval = {write_file = 'ask'}";
    setup.extra_toml = ENABLED;
    setup
}

async fn initialize(peer: &mut Raw, client_capabilities: Value) -> Value {
    let response = peer
        .call(
            101,
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":client_capabilities}),
        )
        .await;
    assert_eq!(response["result"]["protocolVersion"], 1, "{response}");
    response["result"]["agentCapabilities"].clone()
}

fn forms() -> Value {
    json!({"elicitation":{"form":{}}})
}

async fn new_session(peer: &mut Raw, setup: &Setup<'_>) -> String {
    let response = peer
        .call(
            102,
            "session/new",
            json!({"cwd":setup.workspace(),"mcpServers":[]}),
        )
        .await;
    response["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn begin(peer: &mut Raw, id: u64, session: &str) {
    peer.send(
        &json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
            "sessionId":session,"prompt":[{"type":"text","text":"Choose the fixture layout."}]
        }})
        .to_string(),
    )
    .await;
}

async fn receive_method(peer: &mut Raw, method: &str, prompt: u64) -> Value {
    loop {
        let frame = peer.recv().await;
        assert_ne!(frame["id"], prompt, "prompt ended before {method}: {frame}");
        if frame["method"] == method {
            return frame;
        }
    }
}

async fn finish(peer: &mut Raw, id: u64, stop: &str) {
    loop {
        let frame = peer.recv().await;
        assert_ne!(frame["method"], "elicitation/create", "{frame}");
        assert_ne!(frame["method"], "session/request_permission", "{frame}");
        if frame["id"] == id {
            assert_eq!(frame["result"]["stopReason"], stop, "{frame}");
            return;
        }
    }
}

async fn respond(peer: &mut Raw, request: &Value, result: Value) {
    peer.send(&json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string())
        .await;
}

fn offered(request: &str) -> Vec<String> {
    let body: Value = serde_json::from_str(request).unwrap();
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|tool| tool["function"]["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn negotiated_forms_work_in_plan_and_build_after_resume_without_approving_writes() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(calls_body(&[
            ("plan-question", TOOL, ASK),
            ("plan-write", "write_file", WRITE),
        ])),
        ok(text_body("Plan ready")),
        ok(calls_body(&[
            ("build-question", TOOL, ASK),
            ("build-write", "write_file", WRITE),
        ])),
        ok(text_body("Build stopped")),
        ok(text_body("continued without forms")),
    ])
    .await;
    let setup = setup(dir.path(), &server.url);
    let mut planner = Raw::spawn(&setup);
    assert_eq!(
        initialize(&mut planner, forms()).await["_meta"][CAPABILITY],
        json!({"version":1})
    );
    let sid = new_session(&mut planner, &setup).await;
    let plan = planner
        .call(
            103,
            "session/set_mode",
            json!({"sessionId":sid,"modeId":"plan"}),
        )
        .await;
    assert!(plan.get("result").is_some(), "{plan}");
    begin(&mut planner, 104, &sid).await;
    let form = receive_method(&mut planner, "elicitation/create", 104).await;
    let attempt = journal(&setup, &sid)
        .into_iter()
        .find(|record| record["kind"] == "tool_attempt" && record["name"] == TOOL)
        .unwrap();
    assert_eq!(
        form["params"],
        json!({
            "mode":"form","sessionId":sid,"toolCallId":attempt["attempt_id"],"message":"Which layout?",
            "requestedSchema":{
                "type":"object","required":["choice"],"properties":{"choice":{"type":"string","oneOf":[
                    {"const":"1","title":"1. Compact"},{"const":"2","title":"2. Detailed"}
                ]}}
            }
        })
    );
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    respond(
        &mut planner,
        &form,
        json!({"action":"accept","content":{"choice":"2"}}),
    )
    .await;
    finish(&mut planner, 104, "end_turn").await;
    assert!(!setup.workspace().join("a.txt").exists());
    drop(planner.stdin.take());
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), planner.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );

    let mut builder = Raw::spawn(&setup);
    assert_eq!(
        initialize(&mut builder, forms()).await["_meta"][CAPABILITY],
        json!({"version":1})
    );
    let resume = builder
        .call(
            102,
            "session/resume",
            json!({"sessionId":sid,"cwd":setup.workspace(),"mcpServers":[]}),
        )
        .await;
    assert!(resume.get("result").is_some(), "{resume}");
    begin(&mut builder, 103, &sid).await;
    let form = receive_method(&mut builder, "elicitation/create", 103).await;
    respond(
        &mut builder,
        &form,
        json!({"action":"accept","content":{"choice":"1"}}),
    )
    .await;
    let permission = receive_method(&mut builder, "session/request_permission", 103).await;
    assert_eq!(permission["params"]["sessionId"], sid);
    assert_eq!(
        permission["params"]["toolCall"]["title"],
        "write_file a.txt"
    );
    assert!(!setup.workspace().join("a.txt").exists());
    respond(
        &mut builder,
        &permission,
        json!({"outcome":{"outcome":"selected","optionId":"reject"}}),
    )
    .await;
    finish(&mut builder, 103, "end_turn").await;
    assert!(!setup.workspace().join("a.txt").exists());
    drop(builder.stdin.take());
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), builder.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );

    let mut plain = Raw::spawn(&setup);
    assert!(initialize(&mut plain, json!({})).await["_meta"]
        .get(CAPABILITY)
        .is_none());
    let resume = plain
        .call(
            102,
            "session/resume",
            json!({"sessionId":sid,"cwd":setup.workspace(),"mcpServers":[]}),
        )
        .await;
    assert!(resume.get("result").is_some(), "{resume}");
    begin(&mut plain, 103, &sid).await;
    finish(&mut plain, 103, "end_turn").await;
    let records = journal(&setup, &sid);
    assert!(!records
        .iter()
        .any(|record| record["kind"] == "grants_changed"));
    assert!(records
        .iter()
        .any(|record| record["kind"] == "approval_decision"
            && record["tool"] == "write_file"
            && record["decision"] == "deny"));
    let requests = server.requests.lock().unwrap();
    assert_eq!(offered(&requests[0]), [TOOL]);
    assert_eq!(offered(&requests[2]), [TOOL, "write_file"]);
    assert_eq!(offered(&requests[4]), ["write_file"]);
    assert!(requests[1].contains(r#"{\"choice\":2}"#));
    assert!(requests[3].contains(r#"{\"choice\":1}"#));
}

#[tokio::test]
async fn forms_require_both_opt_ins_and_a_granted_tool() {
    for (operator, granted, approval, client) in [
        (false, true, "allow", forms()),
        (true, true, "allow", json!({})),
        (true, true, "allow", json!({"elicitation":{"url":{}}})),
        (true, false, "allow", forms()),
        (true, true, "deny", forms()),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let server = start(vec![ok(text_body("done"))]).await;
        let mut setup = setup(dir.path(), &server.url);
        let grant = if granted {
            vec![TOOL, "write_file"]
        } else {
            vec!["write_file"]
        };
        let policy = if granted {
            format!("approval = {{ask_operator = '{approval}'}}")
        } else {
            String::new()
        };
        setup.tools = &grant;
        setup.grants_extra = &policy;
        if !operator {
            setup.extra_toml = "";
        }
        let mut peer = Raw::spawn(&setup);
        assert!(initialize(&mut peer, client).await["_meta"]
            .get(CAPABILITY)
            .is_none());
        let sid = new_session(&mut peer, &setup).await;
        begin(&mut peer, 103, &sid).await;
        finish(&mut peer, 103, "end_turn").await;
        assert!(!offered(&server.requests.lock().unwrap()[0]).contains(&TOOL.to_string()));
    }
}

#[tokio::test]
async fn invalid_or_declined_answers_never_deliver_content_and_questions_are_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(calls_body(&[
            ("bad-value", TOOL, ASK),
            ("extra-field", TOOL, ASK),
            ("declined", TOOL, ASK),
            ("accepted", TOOL, ASK),
            ("exhausted", TOOL, ASK),
        ])),
        ok(text_body("complete")),
    ])
    .await;
    let setup = setup(dir.path(), &server.url);
    let mut peer = Raw::spawn(&setup);
    initialize(&mut peer, forms()).await;
    let sid = new_session(&mut peer, &setup).await;
    begin(&mut peer, 103, &sid).await;
    for answer in [
        json!({"action":"accept","content":{"choice":"02"}}),
        json!({"action":"accept","content":{"choice":"2","unrequested":"PRIVATE-INVALID"}}),
        json!({"action":"decline"}),
        json!({"action":"accept","content":{"choice":"1"}}),
    ] {
        let request = receive_method(&mut peer, "elicitation/create", 103).await;
        respond(&mut peer, &request, answer).await;
    }
    finish(&mut peer, 103, "end_turn").await;
    let requests = server.requests.lock().unwrap();
    assert!(requests[1].contains(r#"{\"choice\":1}"#));
    assert!(!requests[1].contains(r#"{\"choice\":2}"#));
    assert!(!requests[1].contains("PRIVATE-INVALID"));
    let text = serde_json::to_string(&journal(&setup, &sid)).unwrap();
    assert!(!text.contains("PRIVATE-INVALID"));
    assert!(text.contains("operator question limit reached"));
}

#[tokio::test]
async fn session_cancel_invalidates_the_pending_form_and_rejects_a_late_choice() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(calls_body(&[
            ("cancelled-question", TOOL, ASK),
            ("queued-write", "write_file", WRITE),
        ])),
        ok(calls_body(&[("new-question", TOOL, ASK)])),
        ok(text_body("complete")),
    ])
    .await;
    let setup = setup(dir.path(), &server.url);
    let mut peer = Raw::spawn(&setup);
    initialize(&mut peer, forms()).await;
    let sid = new_session(&mut peer, &setup).await;
    begin(&mut peer, 103, &sid).await;
    let abandoned = receive_method(&mut peer, "elicitation/create", 103).await;
    peer.send(
        &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}).to_string(),
    )
    .await;
    let cancellation = receive_method(&mut peer, "$/cancel_request", 103).await;
    assert_eq!(cancellation["params"]["requestId"], abandoned["id"]);
    finish(&mut peer, 103, "cancelled").await;
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    assert!(!setup.workspace().join("a.txt").exists());
    respond(
        &mut peer,
        &abandoned,
        json!({"action":"accept","content":{"choice":"2"}}),
    )
    .await;
    begin(&mut peer, 104, &sid).await;
    let fresh = receive_method(&mut peer, "elicitation/create", 104).await;
    assert_ne!(fresh["id"], abandoned["id"]);
    assert_ne!(
        fresh["params"]["toolCallId"],
        abandoned["params"]["toolCallId"]
    );
    respond(
        &mut peer,
        &fresh,
        json!({"action":"accept","content":{"choice":"1"}}),
    )
    .await;
    finish(&mut peer, 104, "end_turn").await;
    assert!(server.requests.lock().unwrap()[2].contains(r#"{\"choice\":1}"#));
    assert!(!server.requests.lock().unwrap()[2].contains(r#"{\"choice\":2}"#));
    assert!(!setup.workspace().join("a.txt").exists());
}

#[tokio::test]
async fn cancelling_the_form_ends_the_turn_without_a_followup_or_write() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![ok(calls_body(&[
        ("question", TOOL, ASK),
        ("queued-write", "write_file", WRITE),
    ]))])
    .await;
    let setup = setup(dir.path(), &server.url);
    let mut peer = Raw::spawn(&setup);
    initialize(&mut peer, forms()).await;
    let sid = new_session(&mut peer, &setup).await;
    begin(&mut peer, 103, &sid).await;
    let form = receive_method(&mut peer, "elicitation/create", 103).await;
    respond(&mut peer, &form, json!({"action":"cancel"})).await;
    finish(&mut peer, 103, "cancelled").await;
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    assert!(!setup.workspace().join("a.txt").exists());
    assert!(journal(&setup, &sid)
        .iter()
        .any(|record| record["kind"] == "tool_result" && record["status"] == "cancelled"));
}
