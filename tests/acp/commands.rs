//! Session commands are protocol operations, never ordinary task prompts.
use super::*;

pub(super) fn assert_discovery(frame: &Value, sid: &str) {
    assert_eq!(frame["method"], "session/update");
    assert_eq!(frame["params"]["sessionId"], sid);
    let menu = &frame["params"]["update"];
    assert_eq!(menu["sessionUpdate"], "available_commands_update");
    let entries = menu["availableCommands"].as_array().unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["usage", "compact"]
    );
    assert!(entries.iter().all(|c| c.get("input").is_none()));
}

async fn create(setup: &Setup<'_>) -> (Raw, String) {
    let mut peer = Raw::spawn(setup);
    peer.call(1, "initialize", json!({"protocolVersion":1}))
        .await;
    let result = peer
        .call(
            2,
            "session/new",
            json!({"cwd":setup.workspace(),"mcpServers":[]}),
        )
        .await;
    let sid = result["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{result}"))
        .to_owned();
    assert_discovery(&peer.recv().await, &sid);
    (peer, sid)
}

fn input(sid: &str, text: &str) -> Value {
    json!({"sessionId":sid,"prompt":[{"type":"text","text":text}]})
}

async fn execute(peer: &mut Raw, id: u64, sid: &str, command: &str) -> (String, Value) {
    peer.send(
        &json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":input(sid,command)})
            .to_string(),
    )
    .await;
    let frame = peer.recv().await;
    assert_eq!(frame["method"], "session/update", "{frame}");
    assert_eq!(frame["params"]["sessionId"], sid);
    let update = &frame["params"]["update"];
    assert_eq!(update["sessionUpdate"], "agent_message_chunk");
    let answer = update["content"]["text"].as_str().unwrap();
    let done = peer.recv().await;
    assert_eq!(done["id"], id);
    assert_eq!(done["result"]["stopReason"], "end_turn");
    let meta = &done["result"]["_meta"]["soulsteads"];
    assert_eq!(meta["command"], &command[1..], "{done}");
    assert_eq!(meta["task_completed"], false);
    (answer.to_owned(), meta.clone())
}

#[tokio::test]
async fn usage_is_private_read_only_and_scoped_even_with_partial_reporting() {
    let mut unreported: Value = serde_json::from_str(&text_body("PRIVATE-ANSWER")).unwrap();
    unreported.as_object_mut().unwrap().remove("usage");
    let provider = start(vec![
        ok(text_body("first reply")),
        ok(unreported.to_string()),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &provider.url);
    let (mut peer, sid) = create(&setup).await;
    for (id, task) in [(3, "PRIVATE-QUESTION"), (4, "Explain /usage and /compact.")] {
        let result = peer.call(id, "session/prompt", input(&sid, task)).await;
        assert_eq!(result["result"]["stopReason"], "end_turn", "{result}");
    }
    let path = setup.session_path(&sid);
    let saved = std::fs::read(&path).unwrap();
    let (text, meta) = execute(&mut peer, 5, &sid, "/usage").await;
    assert!(
        text.contains("at least 2 tokens") && text.contains("partial usage: 1"),
        "{text}"
    );
    assert!(!text.contains("PRIVATE-") && !meta.to_string().contains("PRIVATE-"));
    assert_eq!(meta["unknown_requests"], 1);
    let mut params = json!({"cwd":setup.workspace(),"mcpServers":[]});
    let new = peer.call(6, "session/new", params.clone()).await;
    let other = new["result"]["sessionId"].as_str().unwrap();
    assert_discovery(&peer.recv().await, other);
    assert_eq!(
        execute(&mut peer, 7, other, "/usage").await.1["prompt_tokens"],
        0
    );
    params["sessionId"] = json!(sid);
    let fork = peer.call(8, "session/fork", params.clone()).await;
    let child = fork["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{fork}"));
    assert_discovery(&peer.recv().await, child);
    assert_eq!(std::fs::read(&path).unwrap(), saved);
    drop(peer);

    // Report the currently enforced ceiling without any provider request.
    setup.limits = "max_session_tokens = 5000";
    let mut peer = Raw::spawn(&setup);
    peer.call(1, "initialize", json!({"protocolVersion":1}))
        .await;
    for (id, method) in [(2, "session/load"), (4, "session/resume")] {
        let attached = peer.call(id, method, params.clone()).await;
        assert!(attached["result"].is_object(), "{attached}");
        assert_discovery(&peer.recv().await, &sid);
        let (text, meta) = execute(&mut peer, id + 1, &sid, "/usage").await;
        assert!(text.contains("Session limit: 5000 tokens"));
        assert_eq!(meta["max_session_tokens"], 5000);
        assert_eq!(meta["completion_tokens"], 1);
    }
    assert_eq!(std::fs::read(path).unwrap(), saved);
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn commands_reject_arguments_and_insufficient_history_without_connecting_integrations() {
    let provider = start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &provider.url);
    let marker = dir.path().join("must-not-start");
    let server = format!(
        r#"
[[mcp_servers]]
name = "sentinel"
transport = "stdio"
command = "/usr/bin/touch"
args = ["{}"]
default_approval = "ask"
"#,
        marker.display()
    );
    setup.extra_toml = &server;
    let (mut peer, sid) = create(&setup).await;
    let original = std::fs::read(setup.session_path(&sid)).unwrap();
    for (i, text) in [" /compact", "/usage now", "/compact please", "/usage\n"]
        .into_iter()
        .enumerate()
    {
        let r = peer
            .call(3 + i as u64, "session/prompt", input(&sid, text))
            .await;
        assert_eq!(r["error"]["code"], -32602, "{r}");
    }
    let mixed = json!({"sessionId":sid,"prompt":[{"type":"text","text":"/compact"},{"type":"text","text":"extra"}]});
    assert_eq!(
        peer.call(7, "session/prompt", mixed).await["error"]["code"],
        -32602
    );
    let r = peer
        .call(8, "session/prompt", input(&sid, "/compact"))
        .await;
    assert_eq!(r["error"]["data"]["code"], "compaction_unavailable", "{r}");
    assert_eq!(
        execute(&mut peer, 9, &sid, "/usage").await.1["unknown_requests"],
        0
    );
    assert!(!marker.exists());
    assert!(provider.requests.lock().unwrap().is_empty());
    assert_eq!(std::fs::read(setup.session_path(&sid)).unwrap(), original);
}

async fn history(peer: &mut Raw, sid: &str) {
    for (id, task) in [
        (3, "ORIGINAL-REQUIREMENT"),
        (4, "recent question"),
        (5, "newest question"),
    ] {
        let r = peer.call(id, "session/prompt", input(sid, task)).await;
        assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    }
}

#[tokio::test]
async fn compact_is_tool_free_keeps_the_original_and_uses_the_checkpoint_on_resume() {
    let large = format!("OLD-CONTEXT {}", "evidence ".repeat(420));
    let provider = start(
        [
            large.as_str(),
            "recent reply",
            "newest reply",
            "REDUCED-CONTEXT",
            "continued",
        ]
        .map(|s| ok(text_body(s)))
        .into(),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let setup = Setup::new(dir.path(), &provider.url);
    let (mut peer, sid) = create(&setup).await;
    history(&mut peer, &sid).await;
    let journal = setup.session_path(&sid);
    let original = std::fs::read(&journal).unwrap();
    let (text, meta) = execute(&mut peer, 6, &sid, "/compact").await;
    assert_eq!(meta["covered_messages"], 2);
    assert_eq!(meta["tail_messages"], 4);
    assert!(!text.contains("REDUCED-CONTEXT"));
    let after = std::fs::read(&journal).unwrap();
    assert!(after.starts_with(&original));
    assert_eq!(
        execute(&mut peer, 7, &sid, "/usage").await.1["prompt_tokens"],
        4
    );
    assert_eq!(std::fs::read(&journal).unwrap(), after);
    assert!(peer
        .call(8, "session/close", json!({"sessionId":sid}))
        .await["result"]
        .is_object());
    let attached = peer
        .call(
            9,
            "session/resume",
            json!({"sessionId":sid,"cwd":setup.workspace(),"mcpServers":[]}),
        )
        .await;
    assert!(attached["result"].is_object(), "{attached}");
    assert_discovery(&peer.recv().await, &sid);
    let done = peer
        .call(10, "session/prompt", input(&sid, "continue"))
        .await;
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    let req = provider.requests.lock().unwrap();
    assert_eq!(req.len(), 5);
    assert!(req[3].contains("OLD-CONTEXT") && !req[3].contains("recent question"));
    let summary: Value = serde_json::from_str(&req[3]).unwrap();
    assert!(summary.get("tools").is_none_or(|v| v == &json!([])));
    assert!(!req[4].contains("OLD-CONTEXT"));
    assert!(req[4].contains("ORIGINAL-REQUIREMENT"));
    assert!(req[4].contains("REDUCED-CONTEXT") && req[4].contains("newest reply"));
    assert!(!req
        .iter()
        .any(|r| r.contains("/compact") || r.contains("/usage")));
}

#[tokio::test]
async fn cancelled_and_non_reducing_compactions_never_claim_success_or_replay() {
    let provider = start(vec![
        ok(text_body("one")),
        ok(text_body("two")),
        ok(text_body("three")),
        ok(text_body(&"x".repeat(6000))),
        Step {
            delay_ms: 15000,
            ..ok(text_body("too late"))
        },
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let setup = Setup::new(dir.path(), &provider.url);
    let (mut peer, sid) = create(&setup).await;
    history(&mut peer, &sid).await;
    let refusal = peer
        .call(6, "session/prompt", input(&sid, "/compact"))
        .await;
    assert_eq!(
        refusal["error"]["data"]["code"], "compaction_unavailable",
        "{refusal}"
    );
    peer.send(
        &json!({"jsonrpc":"2.0","id":7,"method":"session/prompt","params":input(&sid,"/compact")})
            .to_string(),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while provider.requests.lock().unwrap().len() != 5 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let busy = peer.call(8, "session/prompt", input(&sid, "/usage")).await;
    assert_eq!(busy["error"]["code"], -32600, "{busy}");
    peer.send(
        &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}).to_string(),
    )
    .await;
    let cancelled = peer.recv().await;
    assert_eq!(cancelled["id"], 7);
    assert_eq!(cancelled["result"]["stopReason"], "cancelled");
    let journal = std::fs::read_to_string(setup.session_path(&sid)).unwrap();
    assert!(
        journal.contains("non_reducing")
            && journal.contains("cancelled")
            && !journal.contains("too late")
    );
    assert_eq!(
        execute(&mut peer, 9, &sid, "/usage").await.1["completion_tokens"],
        4
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 5);
}
