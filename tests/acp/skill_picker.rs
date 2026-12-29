//! Exercise the built stdio agent. The official ACP client covers normal use.
//! A raw peer also checks exact option IDs, update ordering and failure cases.
use super::*;

const ID: &str = "local-skill-once";
const ENABLE: &str = "[acp]\nlocal_skill_picker=true\nmodel_choices=['backup']\n";
const SKILLS: &str = "[skills]\nroots=[{path='skills',format='openclaw'}]\n";
const MANUAL: &str = "---\nname: dispatch\ndescription: Receipt\ndisable-model-invocation: true\n---\nPRIVATE-RECEIPT\n";

fn packages(dir: &std::path::Path) {
    for (name, body) in [
        ("dispatch", MANUAL),
        (
            "hidden",
            "---\nname: hidden\ndescription: Internal\nuser-invocable: false\n---\nHidden\n",
        ),
    ] {
        let path = dir.join("skills").join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("SKILL.md"), body).unwrap();
    }
}

fn initialize() -> Value {
    json!({"protocolVersion":1, "clientCapabilities":{"session":{"configOptions":{}}}})
}

fn choice(options: &Value) -> &str {
    let picker = &options[1];
    assert_eq!(picker["id"], ID, "{options}");
    assert!(picker.get("category").is_none());
    assert_eq!(picker["currentValue"], "none");
    assert_eq!(picker["options"].as_array().unwrap().len(), 2);
    let item = &picker["options"][1];
    assert_eq!(item["name"], "dispatch");
    assert!(!picker.to_string().contains("PRIVATE-RECEIPT"));
    let id = item["value"].as_str().unwrap();
    assert_ne!(id, "dispatch");
    id
}

#[tokio::test]
async fn local_skill_picker_preserves_the_model_and_injects_once_in_one_session() {
    let dir = tempfile::tempdir().unwrap();
    packages(dir.path());
    let server = start((0..3).map(|_| ok(text_body("ok"))).collect()).await;
    let extra = format!("{SKILLS}{ENABLE}");
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.extra_toml = &extra;
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&setup), async |cx| {
            let request: s::InitializeRequest = serde_json::from_value(initialize()).unwrap();
            cx.send_request(request).block_task().await?;
            let first = cx
                .send_request(s::NewSessionRequest::new(setup.workspace()))
                .block_task()
                .await?;
            let options = serde_json::to_value(first.config_options).unwrap();
            let dispatch = choice(&options);
            let sid = first.session_id.0.to_string();
            let second = new_session(&cx, &setup.workspace()).await?;
            let set = |session: &str, key: &str, value: &str| {
                s::SetSessionConfigOptionRequest::new(session.to_owned(), key.to_owned(), value)
            };
            assert!(cx
                .send_request(set(&second, ID, dispatch))
                .block_task()
                .await
                .is_err());
            cx.send_request(set(&sid, ID, dispatch))
                .block_task()
                .await?;
            let changed = cx
                .send_request(set(&sid, "model", "backup"))
                .block_task()
                .await?;
            assert_eq!(
                serde_json::to_value(changed).unwrap()["configOptions"][1]["currentValue"],
                dispatch
            );
            prompt(&cx, &second, text("/skill dispatch ordinary text")).await?;
            prompt(&cx, &sid, text("first")).await?;
            prompt(&cx, &sid, text("second")).await?;
            let updates = rec.for_session(&sid);
            let mut turns = updates.iter().skip_while(|notice| {
                matches!(notice, s::SessionUpdate::AvailableCommandsUpdate(_))
            });
            let Some(s::SessionUpdate::ConfigOptionUpdate(reset)) = turns.next() else {
                panic!("expected a reset before output: {updates:?}");
            };
            let after = serde_json::to_value(&reset.config_options).unwrap();
            assert_eq!(after[0]["currentValue"], "backup");
            assert_eq!(choice(&after), dispatch);
            assert_eq!(
                updates
                    .iter()
                    .filter(|u| matches!(u, s::SessionUpdate::ConfigOptionUpdate(_)))
                    .count(),
                1
            );
            let saved = std::fs::read_to_string(setup.session_path(&sid)).unwrap();
            assert!(!saved.contains("PRIVATE-RECEIPT") && !saved.contains(dispatch));
            Ok(())
        })
        .await
        .unwrap();
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].contains("/skill dispatch ordinary text"));
    for (i, raw) in requests.iter().enumerate() {
        assert_eq!(raw.contains("PRIVATE-RECEIPT"), i == 1);
        assert_eq!(
            serde_json::from_str::<Value>(raw).unwrap()["model"],
            if i == 0 { "fake-model" } else { "backup" }
        );
    }
}

async fn attach(setup: &Setup<'_>, init: Value) -> (Raw, Value) {
    let mut peer = Raw::spawn(setup);
    let response = peer.call(1, "initialize", init).await;
    assert!(response["result"].is_object(), "{response}");
    let session = peer
        .call(
            2,
            "session/new",
            json!({"cwd":setup.workspace(),"mcpServers":[]}),
        )
        .await;
    assert!(session["result"]["sessionId"].is_string(), "{session}");
    (peer, session["result"].clone())
}

async fn select(peer: &mut Raw, sid: &Value, value: &str) -> Value {
    peer.call(
        3,
        "session/set_config_option",
        json!({"sessionId":sid,"configId":ID,"value":value}),
    )
    .await
}

#[tokio::test]
async fn local_skill_picker_requires_both_opt_ins_eligible_skills_and_effective_allow() {
    let dir = tempfile::tempdir().unwrap();
    packages(dir.path());
    let server = start(vec![]).await;
    for (config, init) in [
        (SKILLS.to_owned(), initialize()),
        (ENABLE.to_owned(), initialize()),
        (format!("{SKILLS}{ENABLE}"), json!({"protocolVersion":1})),
        (
            format!("{SKILLS}{ENABLE}"),
            json!({"protocolVersion":1,"clientCapabilities":{"session":{"configOptions":null}}}),
        ),
        (format!("{SKILLS}approval='ask'\n{ENABLE}"), initialize()),
        (format!("{SKILLS}approval='deny'\n{ENABLE}"), initialize()),
        (
            format!("{SKILLS}{ENABLE}[hooks.before_tool]\nread_only='ask'\n"),
            initialize(),
        ),
        (
            format!("{SKILLS}{ENABLE}[hooks.before_tool]\nread_only='deny'\n"),
            initialize(),
        ),
        (
            format!("{SKILLS}{ENABLE}{GOAL_WITHOUT_VIEWER}"),
            initialize(),
        ),
    ] {
        let mut setup = Setup::new(dir.path(), &server.url);
        setup.extra_toml = &config;
        let (mut peer, new) = attach(&setup, init).await;
        assert!(new["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|option| option["id"] != ID));
        assert!(!new.to_string().contains("dispatch"));
        assert_eq!(
            select(&mut peer, &new["sessionId"], "dispatch").await["error"]["code"],
            -32602
        );
    }
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn local_skill_picker_custom_sdk_transport_is_not_stdio() {
    let dir = tempfile::tempdir().unwrap();
    packages(dir.path());
    let server = start(vec![]).await;
    let extra = format!("{SKILLS}{ENABLE}");
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.extra_toml = &extra;
    let (agent, peer) = acp::Channel::duplex();
    let service = soulsteads_harness::acp::serve(setup.loaded(), setup.home(), agent);
    let rec = Rec::new(Perm::Allow);
    let check = client!(rec).connect_with(peer, async |cx| {
        let req: s::InitializeRequest = serde_json::from_value(initialize()).unwrap();
        cx.send_request(req).block_task().await?;
        let new = cx
            .send_request(s::NewSessionRequest::new(setup.workspace()))
            .block_task()
            .await?;
        assert!(new
            .config_options
            .unwrap()
            .iter()
            .all(|option| option.id.0.as_ref() != ID));
        Ok(())
    });
    let (stopped, checked) = tokio::join!(service, check);
    checked.unwrap();
    stopped.unwrap();
}

async fn arm(peer: &mut Raw, sid: &Value, dispatch: &str) {
    let response = select(peer, sid, dispatch).await;
    assert_eq!(
        response["result"]["configOptions"][1]["currentValue"], dispatch,
        "{response}"
    );
}

async fn submit(peer: &mut Raw, sid: &Value, content: Value) -> Value {
    peer.call(
        4,
        "session/prompt",
        json!({"sessionId":sid,"prompt":content}),
    )
    .await
}

fn task() -> Value {
    json!([{"type":"text","text":"next prompt"}])
}

#[tokio::test]
async fn local_skill_picker_clears_invalid_submissions_and_refuses_changed_pins() {
    let dir = tempfile::tempdir().unwrap();
    packages(dir.path());
    let server = start(vec![ok(text_body("ok"))]).await;
    let extra = format!("{SKILLS}{ENABLE}");
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.extra_toml = &extra;
    let (mut peer, new) = attach(&setup, initialize()).await;
    let sid = &new["sessionId"];
    let dispatch = choice(&new["configOptions"]);
    let pins = std::fs::read(setup.session_path(sid.as_str().unwrap())).unwrap();
    for clear in ["", "none"] {
        arm(&mut peer, sid, dispatch).await;
        let response = select(&mut peer, sid, clear).await;
        assert_eq!(choice(&response["result"]["configOptions"]), dispatch);
    }
    for block in [
        json!([]),
        json!([{"type":"text","text":"  "}]),
        json!([{"type":"text","text":"/retry"}]),
        json!([{"type":"text","text":"/usage"}]),
        json!([{"type":"text","text":"/compact"}]),
        json!([{"type":"text","text":"first"},{"type":"text","text":"second"}]),
        json!([{"type":"resource","resource":{"uri":"untitled:excerpt","text":"ordinary text"}}]),
    ] {
        arm(&mut peer, sid, dispatch).await;
        let refused = submit(&mut peer, sid, block).await;
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
        let changed = peer
            .call(
                5,
                "session/set_config_option",
                json!({"sessionId":sid,"configId":"model","value":"backup"}),
            )
            .await;
        assert_eq!(choice(&changed["result"]["configOptions"]), dispatch);
    }
    arm(&mut peer, sid, dispatch).await;
    assert_eq!(
        select(&mut peer, sid, "hidden").await["error"]["code"],
        -32602
    );

    let path = dir.path().join("skills/dispatch/SKILL.md");
    arm(&mut peer, sid, dispatch).await;
    std::fs::write(&path, format!("{MANUAL}reviewed revision")).unwrap();
    let stale = submit(&mut peer, sid, task()).await;
    assert_eq!(stale["error"]["data"]["code"], "grants_changed", "{stale}");
    assert!(!stale.to_string().contains("--allow-grants-change"));
    assert_eq!(
        std::fs::read(setup.session_path(sid.as_str().unwrap())).unwrap(),
        pins
    );
    assert!(server.requests.lock().unwrap().is_empty());
    std::fs::write(&path, MANUAL).unwrap();
    assert_eq!(
        submit(&mut peer, sid, task()).await["result"]["stopReason"],
        "end_turn"
    );
    assert!(!server.requests.lock().unwrap()[0].contains("PRIVATE-RECEIPT"));
}

#[tokio::test]
async fn local_skill_picker_cancel_disarms_idle_and_active_turns() {
    let dir = tempfile::tempdir().unwrap();
    packages(dir.path());
    let (server, received, release) = start_with_response_gate(
        vec![
            ok(text_body("idle cancelled")),
            ok(text_body("late")),
            ok(text_body("next")),
        ],
        1,
    )
    .await;
    let extra = format!("{SKILLS}{ENABLE}");
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.extra_toml = &extra;
    let (mut peer, new) = attach(&setup, initialize()).await;
    let sid = &new["sessionId"];
    let dispatch = choice(&new["configOptions"]);
    let cancel =
        json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}).to_string();
    arm(&mut peer, sid, dispatch).await;
    peer.send(&cancel).await;
    let reset = peer.recv().await;
    assert_eq!(reset["params"]["sessionId"], *sid);
    assert_eq!(
        choice(&reset["params"]["update"]["configOptions"]),
        dispatch
    );
    assert_eq!(
        submit(&mut peer, sid, task()).await["result"]["stopReason"],
        "end_turn"
    );
    arm(&mut peer, sid, dispatch).await;
    peer.send(&json!({"jsonrpc":"2.0","id":8,"method":"session/prompt","params":{"sessionId":sid,"prompt":task()}}).to_string()).await;
    tokio::time::timeout(std::time::Duration::from_secs(10), received)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        select(&mut peer, sid, dispatch).await["error"]["code"],
        -32602
    );
    assert_eq!(
        submit(&mut peer, sid, task()).await["error"]["code"],
        -32600
    );
    peer.send(&cancel).await;
    let cancelled = peer.recv().await;
    assert_eq!(cancelled["id"], 8);
    assert_eq!(cancelled["result"]["stopReason"], "cancelled");
    let _ = release.send(());
    assert_eq!(
        submit(&mut peer, sid, task()).await["result"]["stopReason"],
        "end_turn"
    );
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(request.contains("PRIVATE-RECEIPT"), index == 1);
    }
}

#[tokio::test]
async fn local_skill_picker_resets_on_fork_load_close_resume_and_process_restart() {
    let dir = tempfile::tempdir().unwrap();
    packages(dir.path());
    let server = start((0..3).map(|_| ok(text_body("ok"))).collect()).await;
    let extra = format!("{SKILLS}{ENABLE}");
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.extra_toml = &extra;
    let (mut peer, new) = attach(&setup, initialize()).await;
    let sid = &new["sessionId"];
    let dispatch = choice(&new["configOptions"]);
    assert_eq!(
        submit(&mut peer, sid, task()).await["result"]["stopReason"],
        "end_turn"
    );
    arm(&mut peer, sid, dispatch).await;
    let params = json!({"sessionId":sid,"cwd":setup.workspace(),"mcpServers":[]});
    let child = peer.call(5, "session/fork", params.clone()).await;
    assert_ne!(choice(&child["result"]["configOptions"]), dispatch);
    let child_id = &child["result"]["sessionId"];
    assert_eq!(
        submit(&mut peer, child_id, task()).await["result"]["stopReason"],
        "end_turn"
    );
    let loaded = peer.call(6, "session/load", params.clone()).await;
    let reloaded = choice(&loaded["result"]["configOptions"]);
    assert_ne!(dispatch, reloaded);
    assert_eq!(
        select(&mut peer, sid, dispatch).await["error"]["code"],
        -32602
    );
    arm(&mut peer, sid, reloaded).await;
    assert!(peer
        .call(7, "session/close", json!({"sessionId":sid}))
        .await["result"]
        .is_object());
    let resumed = peer.call(8, "session/resume", params.clone()).await;
    let picked = choice(&resumed["result"]["configOptions"]);
    assert_ne!(reloaded, picked);
    arm(&mut peer, sid, picked).await;
    drop(peer.stdin.take());
    assert!(peer.child.wait().await.unwrap().success());

    let mut peer = Raw::spawn(&setup);
    peer.call(1, "initialize", initialize()).await;
    let resumed = peer.call(2, "session/resume", params).await;
    assert_ne!(choice(&resumed["result"]["configOptions"]), picked);
    assert_eq!(
        submit(&mut peer, sid, task()).await["result"]["stopReason"],
        "end_turn"
    );
    assert!(server
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|r| !r.contains("PRIVATE-RECEIPT")));
}

#[tokio::test]
async fn local_skill_picker_immediate_cancel_returns_cancelled_during_admission() {
    immediate_cancel("").await;
}

#[tokio::test]
async fn local_skill_picker_cancellation_during_mcp_startup_is_not_a_connection_error() {
    // This server waits for input without replying to the MCP handshake.
    immediate_cancel(
        r#"
[[mcp_servers]]
name = "waiting"
transport = "stdio"
command = "/bin/sh"
args = ["-c", "while read -r line; do :; done"]
default_approval = "deny"
"#,
    )
    .await;
}

async fn immediate_cancel(mcp: &str) {
    let dir = tempfile::tempdir().unwrap();
    packages(dir.path());
    // Cancel in the same write. Hold any model reply if the reader wins the
    // race, so this never relies on wall-clock timing or a provider delay.
    let (server, _received, _release) =
        start_with_response_gate(vec![ok(text_body("late"))], 0).await;
    let extra = format!("{SKILLS}{ENABLE}{mcp}");
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.extra_toml = &extra;
    let (mut peer, new) = attach(&setup, initialize()).await;
    let sid = &new["sessionId"];
    let dispatch = choice(&new["configOptions"]);
    arm(&mut peer, sid, dispatch).await;
    let submit = json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":task()}});
    let cancel = json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}});
    peer.send(&format!("{submit}\n{cancel}")).await;
    let reset = peer.recv().await;
    assert_eq!(
        choice(&reset["params"]["update"]["configOptions"]),
        dispatch
    );
    let stop = peer.recv().await;
    assert_eq!(stop["id"], 4);
    assert_eq!(stop["result"]["stopReason"], "cancelled", "{stop}");
}
