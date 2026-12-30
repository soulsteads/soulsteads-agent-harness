//! Exercise both ACP APIs against the built stdio agent. The provider fixture
//! deliberately asks for tools absent from its schema to exercise enforcement.
use super::*;

const ENABLE: &str = "[acp]\nplanning_mode=true\n";
const SKILL: &str = "local-skill-once";

fn initialize() -> Value {
    json!({"protocolVersion":1, "clientCapabilities":{"session":{"configOptions":{}}}})
}

fn build_choice(options: &Value) -> &str {
    let mode = &options[1];
    assert_eq!(mode["id"], "mode", "{options}");
    assert!(mode.get("category").is_none());
    assert_eq!(mode["currentValue"], "plan", "{options}");
    assert_eq!(mode["options"][0]["value"], "plan");
    assert!(mode["options"][1]["name"]
        .as_str()
        .unwrap()
        .starts_with("Build"));
    let id = mode["options"][1]["value"].as_str().unwrap();
    assert!(!matches!(id, "build" | "plan" | ""));
    id
}

fn offered(request: &Value) -> Vec<&str> {
    request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn plan_limits_discovery_and_execution_then_build_still_requires_approval() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(calls_body(&[
            ("read", "read_file", r#"{"path":"brief"}"#),
            ("write", "write_file", WRITE),
            (
                "edit",
                "edit_file",
                r#"{"path":"brief","old_string":"original","new_string":"changed"}"#,
            ),
            ("cmd", "run_command", r#"{"argv":["touch","ran"]}"#),
            ("job", "job_start", r#"{"argv":["touch","job"]}"#),
            ("list", "task_list", r#"{"action":"add","title":"later"}"#),
            ("search", "search_files", r#"{"pattern":"original"}"#),
        ])),
        ok(text_body("plan")),
        ok(calls_body(&[("edit1", "write_file", WRITE)])),
        ok(text_body("rejected")),
        ok(calls_body(&[("edit2", "write_file", WRITE)])),
        ok(text_body("approved")),
        ok(calls_body(&[(
            "edit3",
            "write_file",
            r#"{"path":"a.txt","content":"other"}"#,
        )])),
        ok(text_body("still planning")),
    ])
    .await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.tools = &[
        "read_file",
        "write_file",
        "edit_file",
        "list_dir",
        "search_files",
        "task_list",
        "run_command",
        "job_start",
        "job_status",
        "job_wait",
        "job_cancel",
    ];
    setup.grants_extra =
        "approval={write_file='ask', search_files='deny', run_command='allow', job_start='allow'}";
    setup.extra_toml = r#"
[acp]
planning_mode=true
[hooks.before_tool]
read_only='ask'
[commands]
sandbox='none'
allow=[['touch']]
[commands.jobs]
enabled=true
allow=[['touch']]
"#;
    let ws = setup.workspace();
    std::fs::write(ws.join("brief"), "original").unwrap();
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&setup), async |cx| {
            let init: s::InitializeRequest = serde_json::from_value(initialize()).unwrap();
            cx.send_request(init).block_task().await?;
            let session = cx
                .send_request(s::NewSessionRequest::new(ws.clone()))
                .block_task()
                .await?;
            let sid = session.session_id.0.to_string();
            let options = serde_json::to_value(session.config_options).unwrap();
            let build = build_choice(&options);
            prompt(&cx, &sid, text("inspect")).await?;
            assert_eq!(
                std::fs::read_to_string(ws.join("brief")).unwrap(),
                "original"
            );
            assert_eq!(std::fs::read_dir(&ws).unwrap().count(), 1);
            let rows = journal(&setup, &sid);
            let attempts: Vec<_> = rows
                .iter()
                .filter(|r| r["kind"] == "tool_attempt")
                .collect();
            assert_eq!(attempts.len(), 1);
            assert_eq!(attempts[0]["name"], "read_file");
            assert_eq!(
                rows.iter()
                    .filter(|r| r["kind"] == "tool_result" && r["status"] == "denied")
                    .count(),
                6
            );
            assert_eq!(rec.perms.lock().unwrap().len(), 1);

            cx.send_request(s::SetSessionModeRequest::new(sid.clone(), build.to_owned()))
                .block_task()
                .await?;
            let updates = rec.for_session(&sid);
            use s::SessionUpdate::{ConfigOptionUpdate, CurrentModeUpdate};
            let [.., CurrentModeUpdate(changed), ConfigOptionUpdate(opts)] = &updates[..] else {
                panic!("mode and options must agree");
            };
            assert_eq!(&*changed.current_mode_id.0, build);
            assert_eq!(
                serde_json::to_value(&opts.config_options).unwrap()[1]["currentValue"],
                build
            );
            *rec.mode.lock().unwrap() = Perm::Reject;
            prompt(&cx, &sid, text("decline")).await?;
            assert!(!ws.join("a.txt").exists());
            *rec.mode.lock().unwrap() = Perm::Allow;
            prompt(&cx, &sid, text("approve")).await?;
            assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "hello");

            let response = cx
                .send_request(s::SetSessionConfigOptionRequest::new(
                    sid.clone(),
                    "mode",
                    "plan",
                ))
                .block_task()
                .await?;
            build_choice(&serde_json::to_value(response.config_options).unwrap());
            prompt(&cx, &sid, text("review")).await?;
            assert_eq!(rec.perms.lock().unwrap().len(), 3);
            assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "hello");
            assert!(journal(&setup, &sid)
                .iter()
                .all(|r| r["kind"] != "grants_changed" && r["kind"] != "instructions_changed"));
            Ok(())
        })
        .await
        .unwrap();
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 8);
    for (i, raw) in requests.iter().enumerate() {
        let request: Value = serde_json::from_str(raw).unwrap();
        let system = request["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("Be brief."));
        assert!(!system.contains("acp_planning:"));
        if (2..6).contains(&i) {
            assert!(!system.contains("Harness Plan mode"));
            assert!(offered(&request).contains(&"run_command"));
        } else {
            assert!(system.contains("Harness Plan mode"));
            assert_eq!(offered(&request), ["list_dir", "read_file"]);
        }
    }
}

async fn agent(setup: &Setup<'_>) -> Raw {
    let mut peer = Raw::spawn(setup);
    let r = peer.call(1, "initialize", initialize()).await;
    assert!(r["result"].is_object(), "{r}");
    peer
}

async fn new(peer: &mut Raw, setup: &Setup<'_>) -> Value {
    peer.call(
        2,
        "session/new",
        json!({"cwd":setup.workspace(),"mcpServers":[]}),
    )
    .await["result"]
        .clone()
}

async fn set(peer: &mut Raw, sid: &Value, id: &str, value: &str) -> Value {
    peer.call(
        3,
        "session/set_config_option",
        json!({"sessionId":sid,"configId":id,"value":value}),
    )
    .await
}

fn task(sid: &Value) -> Value {
    json!({"sessionId":sid,"prompt":[{"type":"text","text":"Continue"}]})
}

async fn submit(peer: &mut Raw, sid: &Value) {
    let r = peer.call(4, "session/prompt", task(sid)).await;
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
}

#[tokio::test]
async fn plan_disarms_manual_skills_hides_the_catalog_and_keeps_skill_pins() {
    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("skills/dispatch");
    std::fs::create_dir_all(&package).unwrap();
    let file = package.join("SKILL.md");
    let body = "---\nname: dispatch\ndescription: Nightly receipt\n---\nPRIVATE-RECEIPT\n";
    std::fs::write(&file, body).unwrap();
    let server = start(vec![
        ok(calls_body(&[
            ("activate", "skill_activate", r#"{"name":"dispatch"}"#),
            (
                "read",
                "skill_read",
                r#"{"name":"dispatch","path":"notes.txt"}"#,
            ),
        ])),
        ok(text_body("no tools")),
        ok(text_body("build without skill")),
        ok(text_body("selected")),
    ])
    .await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.extra_toml = r#"
[acp]
planning_mode=true
local_skill_picker=true
model_choices=['backup']
[skills]
roots=['skills']
"#;
    let mut peer = agent(&setup).await;
    let session = new(&mut peer, &setup).await;
    let sid = &session["sessionId"];
    let build = build_choice(&session["configOptions"]);
    let switched = set(&mut peer, sid, "mode", build).await;
    let picker = &switched["result"]["configOptions"][2];
    assert_eq!(picker["id"], SKILL);
    let id = picker["options"][1]["value"].as_str().unwrap();
    assert_eq!(
        set(&mut peer, sid, SKILL, id).await["result"]["configOptions"][2]["currentValue"],
        id
    );
    let plan = set(&mut peer, sid, "mode", "plan").await;
    assert_eq!(plan["result"]["configOptions"].as_array().unwrap().len(), 2);
    assert_eq!(
        set(&mut peer, sid, SKILL, id).await["error"]["code"],
        -32602
    );
    let switched = set(&mut peer, sid, "model", "backup").await;
    assert_eq!(build_choice(&switched["result"]["configOptions"]), build);

    let path = setup.session_path(sid.as_str().unwrap());
    let before = std::fs::read(&path).unwrap();
    std::fs::write(&file, format!("{body}reviewed")).unwrap();
    let stale = peer.call(5, "session/prompt", task(sid)).await;
    assert_eq!(stale["error"]["data"]["code"], "grants_changed");
    assert!(!stale.to_string().contains("--allow-grants-change"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(server.requests.lock().unwrap().is_empty());
    std::fs::write(&file, body).unwrap();
    submit(&mut peer, sid).await;
    assert_eq!(
        journal(&setup, sid.as_str().unwrap())
            .iter()
            .filter(|r| r["kind"] == "tool_result" && r["status"] == "denied")
            .count(),
        2
    );
    let switched = set(&mut peer, sid, "mode", build).await;
    assert_eq!(
        switched["result"]["configOptions"][2]["currentValue"],
        "none"
    );
    submit(&mut peer, sid).await;
    set(&mut peer, sid, SKILL, id).await;
    submit(&mut peer, sid).await;
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for (index, raw) in requests.iter().enumerate() {
        let req: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(req["model"], "backup");
        assert_eq!(offered(&req).contains(&"skill_activate"), index >= 2);
        assert_eq!(offered(&req).contains(&"skill_read"), index >= 2);
        assert_eq!(raw.contains("Nightly receipt"), index >= 2);
        assert_eq!(raw.contains("PRIVATE-RECEIPT"), index == 3);
    }
}

#[tokio::test]
async fn plan_starts_fresh_after_fork_load_resume_close_and_process_exit() {
    let dir = tempfile::tempdir().unwrap();
    let server = start((0..6).map(|_| ok(text_body("ok"))).collect()).await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.extra_toml = ENABLE;
    let mut peer = agent(&setup).await;
    let parent = new(&mut peer, &setup).await;
    let sid = &parent["sessionId"];
    let build = build_choice(&parent["configOptions"]);
    let params = json!({"cwd":setup.workspace(),"sessionId":sid,"mcpServers":[]});
    assert_eq!(
        set(&mut peer, sid, "mode", "build").await["error"]["code"],
        -32602
    );
    assert_eq!(
        set(&mut peer, sid, "mode", build).await["result"]["configOptions"][1]["currentValue"],
        build
    );
    submit(&mut peer, sid).await;
    let child = peer.call(5, "session/fork", params.clone()).await;
    assert_ne!(build_choice(&child["result"]["configOptions"]), build);
    let child_id = &child["result"]["sessionId"];
    let stale = peer
        .call(
            6,
            "session/set_mode",
            json!({"sessionId":child_id,"modeId":build}),
        )
        .await;
    assert_eq!(stale["error"]["code"], -32602);
    submit(&mut peer, child_id).await;
    submit(&mut peer, sid).await;
    let loaded = peer.call(7, "session/load", params.clone()).await;
    let after_load = build_choice(&loaded["result"]["configOptions"]);
    assert_ne!(after_load, build);
    assert_eq!(
        set(&mut peer, sid, "mode", build).await["error"]["code"],
        -32602
    );
    submit(&mut peer, sid).await;
    set(&mut peer, sid, "mode", after_load).await;
    peer.call(8, "session/close", json!({"sessionId":sid}))
        .await;
    assert_eq!(
        set(&mut peer, sid, "mode", after_load).await["error"]["code"],
        -32602
    );
    let resumed = peer.call(9, "session/resume", params.clone()).await;
    let after_resume = build_choice(&resumed["result"]["configOptions"]);
    assert_ne!(after_load, after_resume);
    set(&mut peer, sid, "mode", after_resume).await;
    drop(peer.stdin.take());
    assert!(peer.child.wait().await.unwrap().success());

    let mut peer = agent(&setup).await;
    let fork = peer.call(5, "session/fork", params.clone()).await;
    assert_ne!(build_choice(&fork["result"]["configOptions"]), after_resume);
    submit(&mut peer, &fork["result"]["sessionId"]).await;
    let restored = peer.call(6, "session/resume", params).await;
    assert_ne!(
        build_choice(&restored["result"]["configOptions"]),
        after_resume
    );
    assert_eq!(
        set(&mut peer, sid, "mode", after_resume).await["error"]["code"],
        -32602
    );
    submit(&mut peer, sid).await;
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 6);
    for (i, raw) in requests.iter().enumerate() {
        let req: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(offered(&req).contains(&"write_file"), matches!(i, 0 | 2));
    }
}

#[tokio::test]
async fn cancelled_plan_rejects_switches_until_idle_and_keeps_its_restriction() {
    let dir = tempfile::tempdir().unwrap();
    let (server, received, release) =
        start_with_response_gate(vec![ok(text_body("late")), ok(text_body("new"))], 0).await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.extra_toml = ENABLE;
    let mut peer = agent(&setup).await;
    let session = new(&mut peer, &setup).await;
    let sid = &session["sessionId"];
    let build = build_choice(&session["configOptions"]);
    peer.send(
        &json!({"jsonrpc":"2.0","id":8,"method":"session/prompt","params":task(sid)}).to_string(),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(10), received)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        set(&mut peer, sid, "mode", build).await["error"]["code"],
        -32602
    );
    assert_eq!(
        peer.call(
            6,
            "session/set_mode",
            json!({"sessionId":sid,"modeId":build})
        )
        .await["error"]["code"],
        -32602
    );
    let params = json!({"cwd":setup.workspace(),"sessionId":sid,"mcpServers":[]});
    for method in ["session/load", "session/resume", "session/fork"] {
        let rejected = peer.call(7, method, params.clone()).await;
        assert!(rejected["error"].is_object(), "{rejected}");
    }
    peer.send(
        &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}).to_string(),
    )
    .await;
    let cancelled = peer.recv().await;
    assert_eq!(
        cancelled["result"]["stopReason"], "cancelled",
        "{cancelled}"
    );
    let _ = release.send(());
    submit(&mut peer, sid).await;
    assert!(server
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|raw| !raw.contains("write_file")));
}

#[tokio::test]
async fn planning_profiles_refuse_cross_policy_restores_and_keep_existing_sessions_usable() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("legacy")), ok(text_body("planning"))]).await;
    let mut setup = setup_ask(dir.path(), &server.url);
    let mut legacy = agent(&setup).await;
    let old = new(&mut legacy, &setup).await;
    // #260 ordinary profiles retain their selectable mode and first Build.
    // The strict pin and attachment safeguards below apply only to the
    // protected opt-in profile, not to this existing default behavior.
    assert_eq!(old["modes"]["currentModeId"], "build");
    let old_id = &old["sessionId"];
    let ordinary = legacy
        .call(
            5,
            "session/set_mode",
            json!({"sessionId":old_id,"modeId":"plan"}),
        )
        .await;
    assert!(ordinary["result"].is_object());
    assert_eq!(
        set(&mut legacy, old_id, "mode", "build").await["result"]["configOptions"][1]
            ["currentValue"],
        "build"
    );
    submit(&mut legacy, old_id).await;

    setup.extra_toml = ENABLE;
    let mut planning = agent(&setup).await;
    let session = new(&mut planning, &setup).await;
    let sid = &session["sessionId"];
    submit(&mut planning, sid).await;
    let params = |sid: &Value| json!({"cwd":setup.workspace(),"sessionId":sid,"mcpServers":[]});
    let path = setup.session_path(sid.as_str().unwrap());
    let before = std::fs::read(&path).unwrap();
    for command in ["/usage", "/compact"] {
        let refused = planning
            .call(
                4,
                "session/prompt",
                json!({"sessionId":sid,
            "prompt":[{"type":"text","text":command}]}),
            )
            .await;
        assert_eq!(refused["error"]["code"], -32602);
        assert!(refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ordinary prompts"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
    let pins = journal(&setup, sid.as_str().unwrap())[0]["tools"].clone();
    assert!(pins.as_array().unwrap().contains(&json!("write_file")));
    assert!(pins.to_string().contains("acp_planning:v1:"));
    assert!(!pins
        .to_string()
        .contains(build_choice(&session["configOptions"])));
    let mut changed = Setup::new(dir.path(), &server.url);
    changed.extra_toml = ENABLE;
    let mut widened = agent(&changed).await;
    for (peer, target) in [
        (&mut legacy, sid),
        (&mut planning, old_id),
        (&mut widened, sid),
    ] {
        for method in ["session/load", "session/resume", "session/fork"] {
            let refused = peer.call(6, method, params(target)).await;
            assert_eq!(
                refused["error"]["data"]["code"], "grants_changed",
                "{refused}"
            );
            let message = refused["error"]["message"].as_str().unwrap();
            assert!(message.contains("original profile"), "{message}");
            assert_eq!(refused["error"]["data"]["detail"], message);
            assert!(!refused.to_string().contains("--allow-grants-change"));
        }
    }
    let accepted = legacy.call(7, "session/resume", params(old_id)).await;
    assert_eq!(accepted["result"]["configOptions"], old["configOptions"]);
    let mut modified = setup_ask(dir.path(), &server.url);
    modified.extra_toml = ENABLE;
    modified.instructions = "Different instructions";
    let mut peer = agent(&modified).await;
    let restored = peer.call(2, "session/resume", params(sid)).await;
    build_choice(&restored["result"]["configOptions"]);
    let refused = peer.call(3, "session/prompt", task(sid)).await;
    assert_eq!(
        refused["error"]["data"]["code"], "instructions_changed",
        "{refused}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn planning_admission_requires_opted_in_stdio_and_no_implicit_effects() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![]).await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.extra_toml = ENABLE;
    let params = json!({"cwd":setup.workspace(),"mcpServers":[]});
    let mut peer = Raw::spawn(&setup);
    peer.call(1, "initialize", json!({"protocolVersion":1}))
        .await;
    peer.call(2, "initialize", initialize()).await;
    let result = peer.call(3, "session/new", params.clone()).await;
    assert_eq!(result["error"]["code"], -32602, "{result}");
    let marker = dir.path().join("started");
    let children = dir.path().join("children");
    std::fs::create_dir(&children).unwrap();
    for config in [
        format!("{ENABLE}{GOAL_WITHOUT_VIEWER}"),
        format!("{ENABLE}[hooks.before_stop]\nenabled=true\nprompt='Check results'"),
        format!(
            r#"{ENABLE}
[[mcp_servers]]
name='test'
transport='stdio'
command='/usr/bin/touch'
args=[{marker:?}]
"#
        ),
        format!(
            r#"{ENABLE}
[delegation]
enabled=true
children_root={children:?}
instructions='Review'
tools=['read_file']
max_requests=2
max_tool_calls=3
max_output_tokens=100
deadline_secs=30
"#
        ),
    ] {
        let mut s = Setup::new(dir.path(), &server.url);
        if config.contains("[delegation]") {
            s.tools = &["delegate", "read_file"];
        }
        s.extra_toml = &config;
        let mut peer = agent(&s).await;
        let result = peer.call(2, "session/new", params.clone()).await;
        assert_eq!(result["error"]["code"], -32602, "{result}");
        assert!(
            result["error"]["message"]
                .as_str()
                .unwrap()
                .contains("planning_mode"),
            "{result}"
        );
    }
    setup.extra_toml = "[acp]\nplanning_mode=true\nclient_mcp_servers='allow'";
    let mut peer = agent(&setup).await;
    let server_request = json!({
        "cwd":setup.workspace(),
        "mcpServers":[{"name":"test","command":"/usr/bin/touch","args":[marker],"env":[]}]
    });
    let result = peer.call(3, "session/new", server_request).await;
    assert_eq!(result["error"]["code"], -32602, "{result}");
    assert!(!marker.exists());
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn planning_custom_transport_cannot_advertise_its_way_into_build() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![]).await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.extra_toml = ENABLE;
    let (agent, peer) = acp::Channel::duplex();
    let service = soulsteads_harness::acp::serve(setup.loaded(), setup.home(), agent);
    let rec = Rec::new(Perm::Allow);
    let check = client!(rec).connect_with(peer, async |cx| {
        let req: s::InitializeRequest = serde_json::from_value(initialize()).unwrap();
        cx.send_request(req).block_task().await?;
        assert_eq!(
            code(&new_session(&cx, &setup.workspace()).await.unwrap_err()),
            -32602
        );
        Ok(())
    });
    let (stopped, checked) = tokio::join!(service, check);
    checked.unwrap();
    stopped.unwrap();
}

#[tokio::test]
async fn plan_and_build_never_add_missing_tools_or_widen_read_approval() {
    for floor in ["", "[hooks.before_tool]\nread_only='deny'"] {
        let dir = tempfile::tempdir().unwrap();
        let server = start(vec![ok(text_body("plan")), ok(text_body("build"))]).await;
        let mut setup = Setup::new(dir.path(), &server.url);
        setup.tools = &["search_files"];
        let config = format!("{ENABLE}{floor}");
        setup.extra_toml = &config;
        let mut peer = agent(&setup).await;
        let session = new(&mut peer, &setup).await;
        let sid = &session["sessionId"];
        submit(&mut peer, sid).await;
        set(
            &mut peer,
            sid,
            "mode",
            build_choice(&session["configOptions"]),
        )
        .await;
        submit(&mut peer, sid).await;
        let calls = server.requests.lock().unwrap();
        let plan: Value = serde_json::from_str(&calls[0]).unwrap();
        let build: Value = serde_json::from_str(&calls[1]).unwrap();
        assert_eq!(
            offered(&plan),
            if floor.is_empty() {
                vec!["search_files"]
            } else {
                vec![]
            }
        );
        assert_eq!(offered(&build), ["search_files"]);
    }
}

#[tokio::test]
async fn protected_plan_does_not_inherit_ordinary_plan_additions() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("plan")), ok(text_body("build"))]).await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.tools = &["read_file", "read_batch", "ask_operator"];
    setup.extra_toml = "[acp]\nplanning_mode=true\noperator_questions=true";
    let mut peer = Raw::spawn(&setup);
    let initialized = peer
        .call(
            1,
            "initialize",
            json!({"protocolVersion":1,
        "clientCapabilities":{"session":{"configOptions":{}},"elicitation":{"form":{}}}}),
        )
        .await;
    assert_eq!(
        initialized["result"]["agentCapabilities"]["_meta"]["soulsteads/operator-questions"],
        json!({"version":1})
    );
    let session = new(&mut peer, &setup).await;
    assert!(session.get("modes").is_none());
    let sid = &session["sessionId"];
    submit(&mut peer, sid).await;
    set(
        &mut peer,
        sid,
        "mode",
        build_choice(&session["configOptions"]),
    )
    .await;
    submit(&mut peer, sid).await;
    let calls = server.requests.lock().unwrap();
    assert_eq!(calls.len(), 2);
    let plan: Value = serde_json::from_str(&calls[0]).unwrap();
    let build: Value = serde_json::from_str(&calls[1]).unwrap();
    assert_eq!(offered(&plan), ["read_file"]);
    assert_eq!(offered(&build), ["ask_operator", "read_batch", "read_file"]);
}
