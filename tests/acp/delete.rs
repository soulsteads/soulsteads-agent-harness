use super::*;
use soulsteads_harness::journal::SessionStore;
use std::fs;

#[tokio::test]
async fn delete_archives_an_idle_attachment_and_keeps_recoverable_history() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("answer"))]).await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.limits = "max_acp_sessions = 1";
    setup.tools = &[];
    let rec = Rec::new(Perm::Allow);
    let transport = transport(&setup);
    // The same operator must be able to recover a project identified only
    // by ACP cwd without having to enable any workspace permissions.
    let config = setup.config_path();
    let text_config = setup
        .toml()
        .lines()
        .filter(|line| !line.starts_with("workspace ="))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&config, text_config).unwrap();
    let manage = async |args: &[&str], workspace: &std::path::Path| {
        tokio::process::Command::new(BIN)
            .arg("--config")
            .arg(&config)
            .arg("--home")
            .arg(setup.home())
            .arg("sessions")
            .args(args)
            .arg("--workspace")
            .arg(workspace)
            .output()
            .await
            .unwrap()
    };
    client!(rec)
        .connect_with(transport, async |cx| {
            let capabilities = init(&cx).await.agent_capabilities;
            assert!(capabilities.session_capabilities.delete.is_some());
            let sid = new_session(&cx, &setup.workspace()).await?;
            prompt(&cx, &sid, text("saved question")).await?;
            cx.send_request(s::SetSessionTitleRequest::new(
                sid.clone(),
                "Retain my title",
            ))
            .block_task()
            .await?;
            let journal = setup.session_path(&sid);
            let before = fs::read(&journal).unwrap();
            let archive = journal.with_extension("archive");
            let store = SessionStore::new(&setup.home(), setup.agent);
            let held = store.lock(&sid).unwrap();
            assert!(cx
                .send_request(s::DeleteSessionRequest::new(sid.clone()))
                .block_task()
                .await
                .is_err());
            assert!(!archive.exists());
            drop(held);
            let visible = cx
                .send_request(s::ListSessionsRequest::new())
                .block_task()
                .await?;
            assert_eq!(visible.sessions.len(), 1);
            cx.send_request(s::DeleteSessionRequest::new(sid.clone()))
                .block_task()
                .await?;
            assert_eq!(fs::read_to_string(&archive).unwrap(), "archived");
            assert_eq!(fs::read(&journal).unwrap(), before);
            assert!(prompt(&cx, &sid, text("no detached prompts"))
                .await
                .is_err());
            assert!(cx
                .send_request(s::DeleteSessionRequest::new(sid.clone()))
                .block_task()
                .await
                .is_err());
            assert!(cx
                .send_request(s::ListSessionsRequest::new())
                .block_task()
                .await?
                .sessions
                .is_empty());
            let second = new_session(&cx, &setup.workspace()).await?;
            assert_ne!(second, sid);
            let entries = manage(&["list", "--archived"], &setup.workspace()).await;
            assert!(entries.status.success(), "{entries:?}");
            let entries: serde_json::Value = serde_json::from_slice(&entries.stdout).unwrap();
            assert_eq!(entries["sessions"][0]["session_id"], sid);
            let bad = manage(&["restore", &sid], dir.path()).await;
            assert!(!bad.status.success());
            assert_eq!(fs::read_to_string(&archive).unwrap(), "archived");
            let restored = manage(&["restore", &sid], &setup.workspace()).await;
            assert!(restored.status.success(), "{restored:?}");
            let restored = cx
                .send_request(s::ListSessionsRequest::new())
                .block_task()
                .await?;
            assert!(restored
                .sessions
                .iter()
                .any(|s| s.session_id.0.as_ref() == sid
                    && s.title.as_deref() == Some("Retain my title")));
            assert_eq!(fs::read(&journal).unwrap(), before);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn delete_does_not_cancel_a_review_or_touch_an_unattached_session() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(calls_body(&[("id", "write_file", WRITE)])),
        ok(text_body("done")),
    ])
    .await;
    let setup = setup_ask(dir.path(), &server.url);
    let mut peer = Raw::spawn(&setup);
    let init = json!({"protocolVersion":1,"clientCapabilities":{}});
    peer.call(1, "initialize", init.clone()).await;
    let session = peer
        .call(
            2,
            "session/new",
            json!({"cwd":setup.workspace(),"mcpServers":[]}),
        )
        .await;
    let sid = session["result"]["sessionId"].as_str().unwrap();
    let delete = json!({"sessionId":sid});
    let mut other = Raw::spawn(&setup);
    other.call(1, "initialize", init).await;
    assert_eq!(
        other.call(2, "session/delete", delete.clone()).await["error"]["code"],
        -32602
    );
    peer.send(&json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"write"}]}}).to_string()).await;
    let request = loop {
        let frame = peer.recv().await;
        if frame["method"] == "session/request_permission" {
            break frame;
        }
        assert_ne!(frame["id"], 3);
    };
    assert_eq!(
        peer.call(4, "session/delete", delete.clone()).await["error"]["code"],
        -32602
    );
    let archive = setup.session_path(sid).with_extension("archive");
    assert!(!archive.exists());
    let option = request["params"]["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["kind"] == "reject_once")
        .unwrap();
    peer.send(&json!({"jsonrpc":"2.0","id":request["id"],"result":{"outcome":{"outcome":"selected","optionId":option["optionId"]}}}).to_string()).await;
    loop {
        let frame = peer.recv().await;
        if frame["id"] == 3 {
            assert_eq!(frame["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert!(!setup.workspace().join("a.txt").exists());
    assert_eq!(
        peer.call(5, "session/delete", delete).await["result"],
        json!({})
    );
    assert_eq!(fs::read_to_string(archive).unwrap(), "archived");
}

#[tokio::test]
async fn delete_is_unavailable_for_configured_goal_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![]).await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.extra_toml = GOAL_WITHOUT_VIEWER;
    let mut peer = Raw::spawn(&setup);
    let init = peer
        .call(1, "initialize", json!({"protocolVersion":1}))
        .await;
    assert!(init["result"]["agentCapabilities"]["sessionCapabilities"]
        .get("delete")
        .is_none());
    let reply = peer
        .call(2, "session/delete", json!({"sessionId":"unknown"}))
        .await;
    assert_eq!(reply["error"]["code"], -32601);
    assert!(server.requests.lock().unwrap().is_empty());
}
