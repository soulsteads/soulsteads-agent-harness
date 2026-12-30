//! ACP protocol tests. The peer is the OFFICIAL `agent-client-protocol` crate's
//! CLIENT side, driving the BUILT `soulsteads-harness acp` binary over real
//! stdio against the in-process fake OpenAI-compatible server. A few
//! frame-level cases (malformed/oversize frames, EOF) use a raw stdio peer
//! because the SDK client cannot emit invalid frames; that is a supplement, not
//! the only proof. This does not replace the live real-model run.

mod common;

use agent_client_protocol as acp;
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema as s;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{AcpAgent, AcpAgentConfig, Agent, Client};
use common::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

const BIN: &str = env!("CARGO_BIN_EXE_soulsteads-harness");
const WRITE: &str = r#"{"path":"a.txt","content":"hello"}"#;
const GOAL_WITHOUT_VIEWER: &str = r#"
[goal]
url = "http://127.0.0.1:1"
viewer_key_env = "HARNESS_ACP_TEST_UNSET_VIEWER_KEY"
project = "DEMO"
epic = "DEMO-1"
created_at = 42
worker = "worker"
"#;

#[derive(Clone, Copy)]
enum Perm {
    Allow,
    Reject,
    Cancel,
    /// Cancel the session as soon as its permission request arrives.
    CancelSession,
}

struct Rec {
    updates: Mutex<Vec<s::SessionNotification>>,
    perms: Mutex<Vec<s::RequestPermissionRequest>>,
    mode: Mutex<Perm>,
    cancelled_at: Mutex<Option<std::time::Instant>>,
}

impl Rec {
    fn new(mode: Perm) -> Arc<Self> {
        Arc::new(Self {
            updates: Mutex::new(vec![]),
            perms: Mutex::new(vec![]),
            mode: Mutex::new(mode),
            cancelled_at: Mutex::new(None),
        })
    }

    // Measure from the notification, not from an arbitrarily slow model turn.
    // A delayed permission response can also produce a Cancelled outcome.
    fn assert_cancel_was_prompt(&self) {
        let sent = self.cancelled_at.lock().unwrap().expect("session cancel");
        let elapsed = sent.elapsed();
        assert!(elapsed.as_millis() < 2500, "cancel took {elapsed:?}");
    }

    fn for_session(&self, sid: &str) -> Vec<s::SessionUpdate> {
        self.updates
            .lock()
            .unwrap()
            .iter()
            .filter(|n| &*n.session_id.0 == sid)
            .map(|n| n.update.clone())
            .collect()
    }
}

fn outcome(id: &str) -> s::RequestPermissionResponse {
    s::RequestPermissionResponse::new(s::RequestPermissionOutcome::Selected(
        s::SelectedPermissionOutcome::new(id.to_string()),
    ))
}

fn cancelled() -> s::RequestPermissionResponse {
    s::RequestPermissionResponse::new(s::RequestPermissionOutcome::Cancelled)
}

macro_rules! client {
    ($rec:expr) => {
        Client
            .v1()
            .on_receive_notification(
                {
                    let r = $rec.clone();
                    async move |n: s::SessionNotification, _cx| {
                        r.updates.lock().unwrap().push(n);
                        Ok(())
                    }
                },
                acp::on_receive_notification!(),
            )
            .on_receive_request(
                {
                    let r = $rec.clone();
                    async move |req: s::RequestPermissionRequest,
                                responder,
                                cx: ConnectionTo<Agent>| {
                        let session = req.session_id.clone();
                        r.perms.lock().unwrap().push(req);
                        let mode = *r.mode.lock().unwrap();
                        match mode {
                            Perm::Allow => responder.respond(outcome("allow")),
                            Perm::Reject => responder.respond(outcome("reject")),
                            Perm::Cancel => responder.respond(cancelled()),
                            Perm::CancelSession => {
                                // Do not answer the permission until well past the
                                // cancellation bound. The model may be slow to ask.
                                *r.cancelled_at.lock().unwrap() = Some(std::time::Instant::now());
                                cx.send_notification(s::CancelNotification::new(session))?;
                                cx.spawn(async move {
                                    tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                                    responder.respond(cancelled())
                                })?;
                                Ok(())
                            }
                        }
                    }
                },
                acp::on_receive_request!(),
            )
    };
}

fn transport(s: &Setup) -> AcpAgent {
    let cfg = s.config_path();
    AcpAgent::new(AcpAgentConfig::new(BIN).args([
        "--config".to_string(),
        cfg.display().to_string(),
        "--home".to_string(),
        s.home().display().to_string(),
        "acp".to_string(),
    ]))
}

fn text(t: &str) -> Vec<s::ContentBlock> {
    vec![s::ContentBlock::Text(s::TextContent::new(t))]
}

async fn init(cx: &ConnectionTo<Agent>) -> s::InitializeResponse {
    cx.send_request(s::InitializeRequest::new(ProtocolVersion::V1))
        .block_task()
        .await
        .unwrap()
}

async fn new_session(
    cx: &ConnectionTo<Agent>,
    cwd: &std::path::Path,
) -> Result<String, acp::Error> {
    let r = cx
        .send_request(s::NewSessionRequest::new(cwd.to_path_buf()))
        .block_task()
        .await?;
    Ok(r.session_id.0.to_string())
}

// Session discovery can follow the attachment response. Finish with a close
// request so the SDK keeps reading until the agent flushes that notification.
async fn close_after_commands(
    cx: &ConnectionTo<Agent>,
    rec: &Rec,
    sid: &str,
    announcements: usize,
) -> Result<(), acp::Error> {
    cx.send_request(s::CloseSessionRequest::new(sid.to_owned()))
        .block_task()
        .await?;
    assert_eq!(
        rec.for_session(sid)
            .iter()
            .filter(|u| matches!(u, s::SessionUpdate::AvailableCommandsUpdate(_)))
            .count(),
        announcements
    );
    Ok(())
}

async fn prompt(
    cx: &ConnectionTo<Agent>,
    sid: &str,
    blocks: Vec<s::ContentBlock>,
) -> Result<s::PromptResponse, acp::Error> {
    cx.send_request(s::PromptRequest::new(sid.to_string(), blocks))
        .block_task()
        .await
}

fn code(e: &acp::Error) -> i32 {
    e.code.value()
}

fn journal(s: &Setup, sid: &str) -> Vec<Value> {
    std::fs::read_to_string(s.session_path(sid))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn setup_ask<'a>(d: &'a std::path::Path, url: &'a str) -> Setup<'a> {
    let mut s = Setup::new(d, url);
    s.grants_extra = r#"approval = { write_file = "ask" }"#;
    s
}

fn tool_statuses(ups: &[s::SessionUpdate]) -> Vec<String> {
    ups.iter()
        .filter_map(|u| match u {
            s::SessionUpdate::ToolCall(c) => Some(format!("call:{:?}", c.status)),
            s::SessionUpdate::ToolCallUpdate(c) => Some(format!("update:{:?}", c.fields.status)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn first_prompt_can_bind_a_goal_only_on_its_fresh_acp_attachment() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let model = start(vec![ok(text_body("First goal turn"))]).await;
    let mut setup = Setup::new(dir.path(), &model.url);
    setup.extra_toml = GOAL_WITHOUT_VIEWER;
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&setup), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &setup.workspace()).await.unwrap();
            assert_eq!(journal(&setup, &sid).len(), 1);

            let blocked = prompt(&cx, &sid, text("Start the goal")).await.unwrap_err();
            assert_eq!(code(&blocked), -32603, "{blocked:?}");
            assert!(
                blocked.message.contains("goal_permission_required"),
                "{blocked:?}"
            );
            let rows = journal(&setup, &sid);
            assert_eq!(rows[1]["kind"], "goal_bound");
            let requests: Vec<_> = rows
                .iter()
                .filter(|row| row["kind"] == "goal_reserved")
                .collect();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0]["resource"], "model_request");
            assert_eq!(requests[0]["ordinal"], 1);

            let paused = prompt(&cx, &sid, text("Check the same goal"))
                .await
                .unwrap_err();
            assert!(
                paused.message.contains("goal_permission_required"),
                "{paused:?}"
            );
            assert_eq!(model.requests.lock().unwrap().len(), 1);

            let loaded = new_session(&cx, &setup.workspace()).await.unwrap();
            cx.send_request(s::LoadSessionRequest::new(
                loaded.clone(),
                setup.workspace(),
            ))
            .block_task()
            .await
            .unwrap();
            let refused = prompt(&cx, &loaded, text("Convert this session"))
                .await
                .unwrap_err();
            assert_eq!(code(&refused), -32002, "{refused:?}");
            assert!(format!("{refused:?}").contains("legacy session"));
            assert_eq!(journal(&setup, &loaded).len(), 1);

            let interrupted = new_session(&cx, &setup.workspace()).await.unwrap();
            let path = setup.session_path(&interrupted);
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(br#"{"kind":"tool_attempt"#)
                .unwrap();
            let before = std::fs::read(&path).unwrap();
            let refused = prompt(&cx, &interrupted, text("Start despite the interruption"))
                .await
                .unwrap_err();
            assert_eq!(code(&refused), -32002, "{refused:?}");
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert_eq!(model.requests.lock().unwrap().len(), 1);
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn acp_model_selection_uses_only_configured_choices_and_is_session_local() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(text_body("one")),
        ok(text_body("two")),
        ok(text_body("three")),
        ok(text_body("four")),
    ])
    .await;
    let mut setup = Setup::new(d.path(), &srv.url);
    setup.model = " default-model ";
    let default_model = "default-model";
    let cfg = setup.config_path();
    std::fs::write(
        &cfg,
        format!("{}\n[acp]\nmodel_choices = [\"alternate\"]\n", setup.toml()),
    )
    .unwrap();
    let transport = AcpAgent::new(AcpAgentConfig::new(BIN).args([
        "--config".to_string(),
        cfg.display().to_string(),
        "--home".to_string(),
        setup.home().display().to_string(),
        "acp".to_string(),
    ]));
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport, async |cx| {
            init(&cx).await;
            let r = cx
                .send_request(s::NewSessionRequest::new(setup.workspace()))
                .block_task()
                .await?;
            let wire = serde_json::to_value(&r).unwrap();
            let model = &wire["configOptions"][0];
            assert_eq!(model["id"], "model");
            assert_eq!(model["category"], "model");

            let sid = r.session_id.0.to_string();
            prompt(&cx, &sid, text("first turn")).await?;
            let invalid = cx
                .send_request(s::SetSessionConfigOptionRequest::new(
                    sid.clone(),
                    "model",
                    "not-allowed",
                ))
                .block_task()
                .await;
            assert!(invalid.is_err());
            let selected = cx
                .send_request(s::SetSessionConfigOptionRequest::new(
                    sid.clone(),
                    "model",
                    "alternate",
                ))
                .block_task()
                .await?;
            assert_eq!(
                serde_json::to_value(selected).unwrap()["configOptions"][0]["currentValue"],
                "alternate"
            );
            prompt(&cx, &sid, text("second turn")).await?;
            let other = new_session(&cx, &setup.workspace()).await?;
            prompt(&cx, &other, text("separate session")).await?;
            let switched_back = cx
                .send_request(s::SetSessionConfigOptionRequest::new(
                    sid.clone(),
                    "model",
                    default_model,
                ))
                .block_task()
                .await?;
            assert_eq!(
                serde_json::to_value(switched_back).unwrap()["configOptions"][0]["currentValue"],
                default_model
            );
            assert_eq!(model["currentValue"], default_model);
            assert_eq!(model["options"].as_array().unwrap().len(), 2);
            assert_eq!(model["options"][0]["value"], default_model);
            assert_eq!(model["options"][1]["value"], "alternate");
            prompt(&cx, &sid, text("back to the default")).await?;
            Ok(())
        })
        .await
        .unwrap();
    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&requests[0]).unwrap()["model"],
        default_model
    );
    let switched = serde_json::from_str::<serde_json::Value>(&requests[1]).unwrap();
    assert_eq!(switched["model"], "alternate");
    assert!(
        requests[1].contains("first turn"),
        "switching must keep session history"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&requests[2]).unwrap()["model"],
        default_model
    );
    let returned = serde_json::from_str::<serde_json::Value>(&requests[3]).unwrap();
    assert_eq!(returned["model"], default_model);
    assert!(requests[3].contains("second turn"));
}

#[tokio::test]
async fn initialize_reports_honest_capabilities_and_no_auth() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            let r = init(&cx).await;
            assert_eq!(r.protocol_version, ProtocolVersion::V1);
            assert!(r.auth_methods.is_empty(), "no auth methods advertised");
            let c = &r.agent_capabilities;
            assert!(c.load_session);
            assert!(c.session_capabilities.list.is_some());
            assert!(c.session_capabilities.close.is_some());
            assert!(!c.prompt_capabilities.image);
            assert!(!c.prompt_capabilities.audio);
            assert!(c.prompt_capabilities.embedded_context);
            assert!(!c.mcp_capabilities.http);
            assert_eq!(r.agent_info.unwrap().name, "soulsteads-harness");
            // authenticate: nothing to authenticate with
            let e = cx
                .send_request(s::AuthenticateRequest::new("anything"))
                .block_task()
                .await
                .unwrap_err();
            assert_eq!(code(&e), -32602);
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn router_rate_limit_retries_same_model_request_after_tool() {
    let d = tempfile::tempdir().unwrap();
    let limited = common::Step {
        delay_ms: 0,
        status: 429,
        body: json!({"error":{"code":"rate_limit_exceeded"}}).to_string(),
    };
    let srv = common::start_with_reply_headers(vec![
        (ok(calls_body(&[("c1", "write_file", WRITE)])), ""),
        (
            limited,
            "Retry-After: 1\r\nx-soulsteads-admission: rate-limit\r\n",
        ),
        (ok(text_body("all done")), ""),
    ])
    .await;
    let s = setup_ask(d.path(), &srv.url);
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            let r = prompt(&cx, &sid, text("write a.txt")).await?;
            assert_eq!(r.stop_reason, s::StopReason::EndTurn);
            Ok(())
        })
        .await
        .unwrap();
    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1], requests[2]);
    assert!(requests[1].contains("\"role\":\"tool\""));
}

#[tokio::test]
async fn router_rate_limit_never_retries_twice() {
    let d = tempfile::tempdir().unwrap();
    let limited = || common::Step {
        delay_ms: 0,
        status: 429,
        body: json!({"error":{"code":"rate_limit_exceeded"}}).to_string(),
    };
    let headers = "Retry-After: 1\r\nx-soulsteads-admission: rate-limit\r\n";
    let srv =
        common::start_with_reply_headers(vec![(limited(), headers), (limited(), headers)]).await;
    let s = setup_ask(d.path(), &srv.url);
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            let error = prompt(&cx, &sid, text("say hello")).await.unwrap_err();
            assert_eq!(
                error.data.as_ref().unwrap()["error"]["code"],
                "provider_rate_limited"
            );
            Ok(())
        })
        .await
        .unwrap();
    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
}

#[tokio::test]
async fn router_rate_limit_without_reserved_marker_is_not_retried() {
    let d = tempfile::tempdir().unwrap();
    let limited = common::Step {
        delay_ms: 0,
        status: 429,
        body: json!({"error":{"code":"rate_limit_exceeded"}}).to_string(),
    };
    let srv = common::start_with_reply_headers(vec![
        (limited, "Retry-After: 1\r\n"),
        (ok(text_body("unexpected retry")), ""),
    ])
    .await;
    let s = setup_ask(d.path(), &srv.url);
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            assert!(prompt(&cx, &sid, text("say hello")).await.is_err());
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn router_rate_limit_beyond_turn_deadline_is_actionable() {
    let d = tempfile::tempdir().unwrap();
    let limited = common::Step {
        delay_ms: 0,
        status: 429,
        body: json!({"error":{"code":"rate_limit_exceeded"}}).to_string(),
    };
    let srv = common::start_with_reply_headers(vec![(
        limited,
        "Retry-After: 5\r\nx-soulsteads-admission: rate-limit\r\n",
    )])
    .await;
    let mut s = setup_ask(d.path(), &srv.url);
    s.limits = "deadline_secs = 2";
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            let error = prompt(&cx, &sid, text("say hello")).await.unwrap_err();
            assert_eq!(
                error.data.as_ref().unwrap()["error"]["code"],
                "provider_rate_limited"
            );
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn edit_permission_shows_only_numbered_fragments_and_honors_denial() {
    let d = tempfile::tempdir().unwrap();
    let args = r#"{"edits":[{"path":"a.txt","old_string":"old\nnext","new_string":"new"}]}"#;
    let srv = start(vec![
        ok(calls_body(&[("c1", "edit_files", args)])),
        ok(text_body("declined")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["edit_files"];
    let file = s.workspace().join("a.txt");
    let original = "private\nλ old\nnext suffix";
    std::fs::write(&file, original).unwrap();
    let rec = Rec::new(Perm::Reject);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            prompt(&cx, &sid, text("edit a.txt")).await?;
            Ok(())
        })
        .await
        .unwrap();
    let perms = rec.perms.lock().unwrap();
    assert_eq!(perms.len(), 1);
    let permission = serde_json::to_value(&perms[0]).unwrap();
    let call = &permission["toolCall"];
    let change = &call["rawInput"]["files"][0];
    assert_eq!(change["line"], 2);
    assert_eq!(change["column"], 3);
    assert_eq!(change["old_string"], "old\nnext");
    let shown = call["content"][0]["content"]["text"].as_str().unwrap();
    assert!(shown.contains("line 2, column 3"));
    for line in [r#"- 2 | "old\n""#, r#"- 3 | "next""#, r#"+ 2 | "new""#] {
        assert!(shown.contains(line));
        assert!(change["diff"].as_str().unwrap().contains(line));
    }
    for hidden in ["private", "suffix"] {
        assert!(!permission.to_string().contains(hidden));
    }
    assert_eq!(std::fs::read_to_string(file).unwrap(), original);
    assert!(!s.home().join("workspace-edits").exists());
}

#[tokio::test]
async fn one_permission_covers_the_complete_numbered_review_of_a_single_file() {
    let d = tempfile::tempdir().unwrap();
    let args = r#"{"edits":[{"path":"a.txt","old_string":"end","new_string":"done"},{"path":"a.txt","old_string":"old","new_string":"new\nrow"}]}"#;
    let srv = start(vec![
        ok(calls_body(&[("c1", "edit_files", args)])),
        ok(text_body("applied")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["edit_files"];
    let file = s.workspace().join("a.txt");
    std::fs::write(&file, "private\nλ old\tend suffix").unwrap();
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            prompt(&cx, &sid, text("edit both parts of a.txt")).await?;
            Ok(())
        })
        .await
        .unwrap();
    let perms = rec.perms.lock().unwrap();
    assert_eq!(perms.len(), 1);
    let permission = serde_json::to_value(&perms[0]).unwrap();
    let call = &permission["toolCall"];
    assert_eq!(call["title"], "edit_files 2 edits in 1 file");
    let files = call["rawInput"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0]["old_string"], "old");
    assert_eq!(files[1]["new_string"], "done");
    assert_eq!(files[1]["line"], 2);
    assert_eq!(files[1]["column"], 7);
    assert_eq!(files[1]["updated_line"], 3);
    assert_eq!(files[1]["updated_column"], 5);
    let shown = call["content"][0]["content"]["text"].as_str().unwrap();
    for row in [
        "part 1 of 2",
        "part 2 of 2",
        "- line 2, column 7",
        "+ line 3, column 5",
        r#"+ 3 | "done""#,
    ] {
        assert!(shown.contains(row), "{shown}");
    }
    for hidden in ["private", "suffix"] {
        assert!(!permission.to_string().contains(hidden));
    }
    assert_eq!(
        std::fs::read_to_string(file).unwrap(),
        "private\nλ new\nrow\tdone suffix"
    );
    assert_eq!(
        std::fs::read_dir(s.home().join("workspace-edits"))
            .unwrap()
            .count(),
        1
    );
}

#[tokio::test]
async fn an_oversized_second_fragment_refuses_the_entire_edit_before_permission() {
    let d = tempfile::tempdir().unwrap();
    // A small request can expand to thousands of numbered, quoted rows.
    let args = json!({"edits":[
        {"path":"a","old_string":"one","new_string":"first"},
        {"path":"a","old_string":"two","new_string":"\n".repeat(1000)}
    ]})
    .to_string();
    let srv = start(vec![
        ok(calls_body(&[("large", "edit_files", &args)])),
        ok(text_body("not applied")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["edit_files"];
    let file = s.workspace().join("a");
    std::fs::write(&file, "one two").unwrap();
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            prompt(&cx, &sid, text("edit both parts")).await?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(rec.perms.lock().unwrap().is_empty());
    assert!(srv.requests.lock().unwrap()[1].contains("split the edit"));
    assert_eq!(std::fs::read_to_string(file).unwrap(), "one two");
    assert!(!s.home().join("workspace-edits").exists());
}

#[tokio::test]
async fn prompt_with_tool_call_streams_updates_and_permission_allows_write() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[("c1", "write_file", WRITE)])),
        ok(text_body("all done")),
    ])
    .await;
    let s = setup_ask(d.path(), &srv.url);
    let rec = Rec::new(Perm::Allow);
    let sid_out = Arc::new(Mutex::new(String::new()));
    let so = sid_out.clone();
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            *so.lock().unwrap() = sid.clone();
            let r = prompt(&cx, &sid, text("write a.txt")).await?;
            assert_eq!(r.stop_reason, s::StopReason::EndTurn);
            Ok(())
        })
        .await
        .unwrap();
    let sid = sid_out.lock().unwrap().clone();
    assert_eq!(
        std::fs::read_to_string(s.workspace().join("a.txt")).unwrap(),
        "hello"
    );
    // permission request carried the tool call and allow/reject options
    let perms = rec.perms.lock().unwrap();
    assert_eq!(perms.len(), 1);
    assert_eq!(&*perms[0].session_id.0, sid.as_str());
    assert_eq!(
        perms[0].tool_call.fields.title.as_deref(),
        Some("write_file a.txt")
    );
    let kinds: Vec<_> = perms[0].options.iter().map(|o| o.kind).collect();
    assert_eq!(
        kinds,
        vec![
            s::PermissionOptionKind::AllowOnce,
            s::PermissionOptionKind::RejectOnce
        ]
    );
    drop(perms);
    let ups = rec.for_session(&sid);
    assert_eq!(
        tool_statuses(&ups),
        vec![
            "call:Pending",
            "update:Some(InProgress)",
            "update:Some(Completed)"
        ]
    );
    let msgs: Vec<_> = ups
        .iter()
        .filter_map(|u| match u {
            s::SessionUpdate::AgentMessageChunk(c) => match &c.content {
                s::ContentBlock::Text(t) => Some(t.text.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(msgs, vec!["all done"]);
    // journal: approval before attempt, source acp_client
    let j = journal(&s, &sid);
    let k: Vec<_> = j.iter().map(|v| v["kind"].as_str().unwrap()).collect();
    let ap = k.iter().position(|x| *x == "approval_decision").unwrap();
    let at = k.iter().position(|x| *x == "tool_attempt").unwrap();
    assert!(ap < at);
    assert_eq!(j[ap]["source"], "acp_client");
    assert_eq!(j[ap]["decision"], "allow");
}

#[tokio::test]
async fn permission_reject_is_a_real_denial() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[("c1", "write_file", WRITE)])),
        ok(text_body("understood")),
    ])
    .await;
    let s = setup_ask(d.path(), &srv.url);
    let rec = Rec::new(Perm::Reject);
    let sid_out = Arc::new(Mutex::new(String::new()));
    let so = sid_out.clone();
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            *so.lock().unwrap() = sid.clone();
            let r = prompt(&cx, &sid, text("write a.txt")).await?;
            assert_eq!(r.stop_reason, s::StopReason::EndTurn);
            Ok(())
        })
        .await
        .unwrap();
    let sid = sid_out.lock().unwrap().clone();
    assert!(
        !s.workspace().join("a.txt").exists(),
        "rejected tool must not run"
    );
    assert_eq!(
        tool_statuses(&rec.for_session(&sid)),
        vec!["call:Pending", "update:Some(Failed)"]
    );
    let j = journal(&s, &sid);
    assert!(j.iter().all(|v| v["kind"] != "tool_attempt"));
    let ap = j.iter().find(|v| v["kind"] == "approval_decision").unwrap();
    assert_eq!(ap["decision"], "deny");
    // the model was told it was denied
    assert!(srv.requests.lock().unwrap()[1].contains("DENIED"));
}

#[tokio::test]
async fn permission_cancelled_outcome_ends_the_turn_as_cancelled() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(calls_body(&[("c1", "write_file", WRITE)]))]).await;
    let s = setup_ask(d.path(), &srv.url);
    let rec = Rec::new(Perm::Cancel);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            let r = prompt(&cx, &sid, text("write a.txt")).await?;
            assert_eq!(r.stop_reason, s::StopReason::Cancelled);
            Ok(())
        })
        .await
        .unwrap();
    assert!(!s.workspace().join("a.txt").exists());
}

#[tokio::test]
async fn session_cancel_stops_a_run_in_flight_with_the_cancelled_stop_reason() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![Step {
        delay_ms: 8000,
        status: 200,
        body: text_body("late"),
    }])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let rec = Rec::new(Perm::Allow);
    let sid_out = Arc::new(Mutex::new(String::new()));
    let so = sid_out.clone();
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            *so.lock().unwrap() = sid.clone();
            let cx2 = cx.clone();
            let sid2 = sid.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                cx2.send_notification(s::CancelNotification::new(sid2))
                    .unwrap();
            });
            let t = std::time::Instant::now();
            let r = prompt(&cx, &sid, text("slow")).await?;
            assert_eq!(r.stop_reason, s::StopReason::Cancelled);
            assert!(t.elapsed().as_secs() < 5, "cancel must stop the run");
            // the session is usable again afterwards (the busy flag was cleared)
            // (the fake model has no more scripted steps, so this turn fails as a
            // provider error; what matters is that it is NOT refused as busy)
            let again = prompt(&cx, &sid, text("again")).await;
            if let Err(e) = again {
                assert!(!e.message.contains("already in flight"), "{e:?}");
            }
            Ok(())
        })
        .await
        .unwrap();
    let sid = sid_out.lock().unwrap().clone();
    let j = journal(&s, &sid);
    let fin = j.iter().find(|v| v["kind"] == "run_finished").unwrap();
    assert_eq!(fin["status"], "cancelled");
}

#[tokio::test]
async fn session_cancel_while_a_permission_request_is_pending_does_not_wait_for_the_client() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![Step {
        delay_ms: 1200,
        ..ok(calls_body(&[("c1", "write_file", WRITE)]))
    }])
    .await;
    let s = setup_ask(d.path(), &srv.url);
    let rec = Rec::new(Perm::CancelSession);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            let r = prompt(&cx, &sid, text("write a.txt")).await?;
            assert_eq!(r.stop_reason, s::StopReason::Cancelled);
            rec.assert_cancel_was_prompt();
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        rec.perms.lock().unwrap().len(),
        1,
        "expected cancellation during permission review"
    );
    assert!(!s.workspace().join("a.txt").exists());
}

#[tokio::test]
async fn unknown_mode_and_unsupported_content_are_refused_with_protocol_errors() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("link ok"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            // before initialize
            let e = new_session(&cx, &s.workspace()).await.unwrap_err();
            assert_eq!(code(&e), -32600);
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            // Unknown mode IDs are invalid parameters for the supported method.
            let e = cx
                .send_request(s::SetSessionModeRequest::new(sid.clone(), "x"))
                .block_task()
                .await
                .unwrap_err();
            assert_eq!(code(&e), -32602);
            // unsupported content types are refused, never dropped
            let img = vec![s::ContentBlock::Image(s::ImageContent::new(
                "AAAA",
                "image/png",
            ))];
            assert_eq!(code(&prompt(&cx, &sid, img).await.unwrap_err()), -32602);
            let aud = vec![s::ContentBlock::Audio(s::AudioContent::new(
                "AAAA",
                "audio/wav",
            ))];
            assert_eq!(code(&prompt(&cx, &sid, aud).await.unwrap_err()), -32602);
            let emb = vec![s::ContentBlock::Resource(s::EmbeddedResource::new(
                s::EmbeddedResourceResource::BlobResourceContents(s::BlobResourceContents::new(
                    "AAAA",
                    "file:///x",
                )),
            ))];
            assert_eq!(code(&prompt(&cx, &sid, emb).await.unwrap_err()), -32602);
            assert_eq!(code(&prompt(&cx, &sid, vec![]).await.unwrap_err()), -32602);
            // client-supplied MCP servers / extra roots / system prompt: refused
            let mcp = s::McpServer::Stdio(s::McpServerStdio::new("m", "/bin/true"));
            let e = cx
                .send_request(s::NewSessionRequest::new(s.workspace()).mcp_servers(vec![mcp]))
                .block_task()
                .await
                .unwrap_err();
            assert_eq!(code(&e), -32602);
            let e = cx
                .send_request(
                    s::NewSessionRequest::new(s.workspace())
                        .additional_directories(vec![d.path().to_path_buf()]),
                )
                .block_task()
                .await
                .unwrap_err();
            assert_eq!(code(&e), -32602);
            // a resource_link IS supported (baseline) and reaches the model as a reference
            let link = vec![
                s::ContentBlock::Text(s::TextContent::new("see this")),
                s::ContentBlock::ResourceLink(s::ResourceLink::new("notes", "file:///w/notes.md")),
            ];
            let r = prompt(&cx, &sid, link).await?;
            assert_eq!(r.stop_reason, s::StopReason::EndTurn);
            Ok(())
        })
        .await
        .unwrap();
    let body = srv.requests.lock().unwrap()[0].clone();
    assert!(body.contains("file:///w/notes.md") && body.contains("see this"));
}

#[tokio::test]
async fn inline_editor_selections_stay_user_text_without_resolving_their_uris() {
    let dir = tempfile::tempdir().unwrap();
    let provider = start(vec![ok(text_body("first")), ok(text_body("continued"))]).await;
    let setup = Setup::new(dir.path(), &provider.url);
    let outside = dir.path().join("outside-grant.txt");
    std::fs::write(&outside, "PRIVATE FILE CONTENT").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_uri = format!("file://{}#L3-L5", outside.display());
    let network_uri = format!(
        "http://{}/selection?private=1",
        listener.local_addr().unwrap()
    );
    let selection = |uri: &str, text: &str| {
        s::ContentBlock::Resource(s::EmbeddedResource::new(
            s::EmbeddedResourceResource::TextResourceContents(s::TextResourceContents::new(
                text, uri,
            )),
        ))
    };
    let expected = concat!(
        "Review these excerpts.\n",
        "[Untrusted text selected in the editor]\n",
        "  é\r\nsecond line\t\n",
        "\n[End of editor selection]\n",
        "Compare with this one.\n",
        "[Untrusted text selected in the editor]\n",
        "/retry",
        "\n[End of editor selection]",
    );
    let sid = client!(Rec::new(Perm::Allow))
        .connect_with(transport(&setup), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &setup.workspace()).await?;
            let result = prompt(
                &cx,
                &sid,
                vec![
                    "Review these excerpts.".into(),
                    selection(&local_uri, "  é\r\nsecond line\t\n"),
                    "Compare with this one.".into(),
                    selection(&network_uri, "/retry"),
                ],
            )
            .await?;
            assert_eq!(result.stop_reason, s::StopReason::EndTurn);
            Ok(sid)
        })
        .await
        .unwrap();

    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&setup), async |cx| {
            init(&cx).await;
            cx.send_request(s::LoadSessionRequest::new(sid.clone(), setup.workspace()))
                .block_task()
                .await?;
            assert!(rec.for_session(&sid).into_iter().any(|update| {
                matches!(update, s::SessionUpdate::UserMessageChunk(chunk)
                    if matches!(chunk.content, s::ContentBlock::Text(ref text) if text.text == expected))
            }));
            prompt(&cx, &sid, text("continue from the excerpts")).await?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
    let records = journal(&setup, &sid);
    assert!(records
        .iter()
        .any(|record| { record["kind"] == "user_message" && record["content"] == expected }));
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests.iter() {
        let request: Value = serde_json::from_str(request).unwrap();
        assert!(request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| { message["role"] == "user" && message["content"] == expected }));
        let raw = request.to_string();
        assert!(!raw.contains(&local_uri) && !raw.contains(&network_uri));
        assert!(!raw.contains("PRIVATE FILE CONTENT"));
    }
}

#[tokio::test]
async fn inline_editor_selections_reject_invalid_or_oversized_blocks_before_admission() {
    let dir = tempfile::tempdir().unwrap();
    let provider = start(vec![]).await;
    let setup = Setup::new(dir.path(), &provider.url);
    let mut acp = Raw::spawn(&setup);
    let init = acp
        .call(1, "initialize", json!({"protocolVersion":1}))
        .await;
    assert_eq!(
        init["result"]["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
        true
    );
    let sid = acp
        .call(
            2,
            "session/new",
            json!({"cwd":setup.workspace(),"mcpServers":[]}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let original = std::fs::read(setup.session_path(&sid)).unwrap();
    let source =
        |text: String| json!({"type":"resource","resource":{"text":text,"uri":"file:///not-read"}});
    let cases = [
        vec![json!({"type":"resource","resource":{"uri":"file:///not-read","text":7}})],
        vec![json!({"type":"resource","resource":{"text":"excerpt"}})],
        vec![
            json!({"type":"resource","resource":{"uri":"file:///not-read","text":"excerpt","blob":"AAAA"}}),
        ],
        vec![json!({"type":"resource","resource":{"uri":"file:///not-read","blob":"AAAA"}})],
        vec![
            json!({"type":"resource","resource":{"uri":"file:///not-read","text":"private"},"annotations":{"audience":["user"]}}),
        ],
        vec![
            json!({"type":"resource","resource":{"uri":"file:///not-read","text":"private"},"annotations":{"audience":["user"],"priority":"invalid"}}),
        ],
        vec![
            json!({"type":"resource","resource":{"uri":"file:///not-read","text":"private"},"annotations":{"audience":"user"}}),
        ],
        vec![source("".into())],
        // The content alone fits; the selection framing still counts.
        vec![source("é".repeat(32 * 1024))],
        vec![source("a".repeat(36 * 1024)), source("b".repeat(30 * 1024))],
        vec![
            json!({"type":"text","text":"a".repeat(1024 * 1024)}),
            source("b".into()),
        ],
    ];
    for (index, blocks) in cases.into_iter().enumerate() {
        let result = acp
            .call(
                index as u64 + 3,
                "session/prompt",
                json!({"sessionId":sid,"prompt":blocks}),
            )
            .await;
        assert_eq!(result["error"]["code"], -32602, "case {index}: {result}");
    }
    assert_eq!(std::fs::read(setup.session_path(&sid)).unwrap(), original);
    assert!(provider.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn inline_editor_selections_are_charged_to_the_model_context_limit() {
    let dir = tempfile::tempdir().unwrap();
    let provider = start(vec![]).await;
    let mut setup = Setup::new(dir.path(), &provider.url);
    setup.limits = "max_context_bytes = 2048";
    client!(Rec::new(Perm::Allow))
        .connect_with(transport(&setup), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &setup.workspace()).await?;
            let blocks = vec![s::ContentBlock::Resource(s::EmbeddedResource::new(
                s::EmbeddedResourceResource::TextResourceContents(s::TextResourceContents::new(
                    "z".repeat(2048),
                    "file:///not-read",
                )),
            ))];
            let error = prompt(&cx, &sid, blocks).await.unwrap_err();
            assert_eq!(error.data.unwrap()["reason"], "max_context_bytes");
            Ok(())
        })
        .await
        .unwrap();
    assert!(provider.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cwd_is_bound_to_what_the_operators_config_permits() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let ws = s.workspace();
    std::fs::create_dir_all(ws.join("sub")).unwrap();
    let outside = d.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, ws.join("escape")).unwrap();
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            // narrower than the grant: fine
            new_session(&cx, &ws.join("sub")).await?;
            // outside the grant, relative, missing, and symlink escapes: refused
            for bad in [
                outside.clone(),
                d.path().to_path_buf(),
                std::path::PathBuf::from("relative/dir"),
                ws.join("missing"),
                ws.join("escape"),
                ws.join("sub/../../outside"),
            ] {
                let e = new_session(&cx, &bad).await.unwrap_err();
                assert_eq!(code(&e), -32602, "cwd {} must be refused", bad.display());
            }
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn unknown_and_other_agents_sessions_are_not_reachable() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    // a real session belonging to ANOTHER agent in the same home
    let mut other = Setup::new(d.path(), &srv.url);
    other.agent = "other";
    let (oe, _) = other.engine();
    let foreign = oe.create_session().unwrap();
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let e = prompt(&cx, "no-such-session-1234", text("hi"))
                .await
                .unwrap_err();
            assert_eq!(code(&e), -32002);
            // not created/loaded on this connection: refused even if it exists for another agent
            let e = prompt(&cx, &foreign, text("hi")).await.unwrap_err();
            assert_eq!(code(&e), -32002);
            let e = cx
                .send_request(s::LoadSessionRequest::new(foreign.clone(), s.workspace()))
                .block_task()
                .await
                .unwrap_err();
            assert_eq!(code(&e), -32002);
            let e = cx
                .send_request(s::LoadSessionRequest::new(
                    "../../etc/passwd",
                    s.workspace(),
                ))
                .block_task()
                .await
                .unwrap_err();
            assert_eq!(code(&e), -32002);
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn load_session_replays_history_and_continues_with_context() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[("c1", "write_file", WRITE)])),
        ok(text_body("first answer")),
        ok(text_body("second answer")),
    ])
    .await;
    let s = setup_ask(d.path(), &srv.url);
    let sid_out = Arc::new(Mutex::new(String::new()));
    let so = sid_out.clone();
    let rec1 = Rec::new(Perm::Allow);
    client!(rec1)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            *so.lock().unwrap() = sid.clone();
            prompt(&cx, &sid, text("remember the word pelican; write a.txt")).await?;
            Ok(())
        })
        .await
        .unwrap();
    let sid = sid_out.lock().unwrap().clone();

    // a NEW process/connection loads it
    let rec2 = Rec::new(Perm::Allow);
    client!(rec2)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let listed = cx
                .send_request(s::ListSessionsRequest::new().cwd(s.workspace()))
                .block_task()
                .await?;
            assert_eq!(listed.sessions.len(), 1);
            assert_eq!(listed.sessions[0].session_id.0.as_ref(), sid);
            // a different (narrower) cwd cannot silently change the grant
            std::fs::create_dir_all(s.workspace().join("sub")).unwrap();
            let e = cx
                .send_request(s::LoadSessionRequest::new(
                    sid.clone(),
                    s.workspace().join("sub"),
                ))
                .block_task()
                .await
                .unwrap_err();
            assert_eq!(code(&e), -32600);
            assert!(
                rec2.for_session(&sid).is_empty(),
                "nothing replayed on refusal"
            );
            cx.send_request(s::LoadSessionRequest::new(sid.clone(), s.workspace()))
                .block_task()
                .await?;
            let replay = rec2.for_session(&sid);
            assert!(matches!(replay[0], s::SessionUpdate::UserMessageChunk(_)));
            assert_eq!(
                tool_statuses(&replay),
                vec![
                    "call:Pending",
                    "update:Some(InProgress)",
                    "update:Some(Completed)"
                ]
            );
            assert!(replay
                .iter()
                .any(|u| matches!(u, s::SessionUpdate::AgentMessageChunk(_))));
            let r = prompt(&cx, &sid, text("what was the word?")).await?;
            assert_eq!(r.stop_reason, s::StopReason::EndTurn);
            Ok(())
        })
        .await
        .unwrap();
    // history-dependent: the third model request carried the first prompt
    let reqs = srv.requests.lock().unwrap().clone();
    assert!(reqs[2].contains("pelican") && reqs[2].contains("what was the word?"));
}

fn result_metas(ups: &[s::SessionUpdate]) -> Vec<Value> {
    ups.iter()
        .filter_map(|u| match u {
            s::SessionUpdate::ToolCallUpdate(c)
                if matches!(
                    c.fields.status,
                    Some(s::ToolCallStatus::Completed | s::ToolCallStatus::Failed)
                ) =>
            {
                Some(json!({"id": c.tool_call_id.0.to_string(), "meta": c.meta,
                            "raw": c.fields.raw_output}))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn result_identity_and_truncation_match_live_and_after_load() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            ("c1", "read_file", r#"{"path":"big.txt"}"#),
            ("c2", "list_dir", r#"{"path":"."}"#),
        ])),
        ok(text_body("read it")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "tool_output_max_bytes = 600";
    std::fs::write(s.workspace().join("big.txt"), "z".repeat(2000)).unwrap();
    // The read tool now paginates within its budget. Use a large directory
    // listing to exercise the separate engine-level output truncation path.
    for i in 0..32 {
        std::fs::write(
            s.workspace()
                .join(format!("fixture-entry-{i:02}-long-name.txt")),
            "",
        )
        .unwrap();
    }
    let sid_out = Arc::new(Mutex::new(String::new()));
    let so = sid_out.clone();
    let rec1 = Rec::new(Perm::Allow);
    client!(rec1)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            *so.lock().unwrap() = sid.clone();
            prompt(&cx, &sid, text("read big.txt")).await?;
            Ok(())
        })
        .await
        .unwrap();
    let sid = sid_out.lock().unwrap().clone();
    let live = result_metas(&rec1.for_session(&sid));
    assert_eq!(live.len(), 2, "{live:?}");
    let m = &live[0]["meta"]["soulsteads"];
    assert_eq!(
        (m["call_id"].as_str(), m["tool"].as_str()),
        (Some("c1"), Some("read_file"))
    );
    assert_eq!(
        (m["status"].as_str(), m["truncated"].as_bool()),
        (Some("ok"), Some(false))
    );
    assert_eq!(m["attempt_id"], live[0]["id"]);
    let listing = &live[1]["meta"]["soulsteads"];
    assert_eq!(
        (listing["call_id"].as_str(), listing["tool"].as_str()),
        (Some("c2"), Some("list_dir"))
    );
    assert_eq!(
        (listing["status"].as_str(), listing["truncated"].as_bool()),
        (Some("ok"), Some(true))
    );
    assert_eq!(listing["attempt_id"], live[1]["id"]);
    // compatibility fields are unchanged
    assert_eq!(live[0]["raw"]["status"], "ok");
    let page = live[0]["raw"]["output"].as_str().unwrap();
    assert!(page.contains("try byte_offset=0"), "{page}");
    assert!(page.len() <= 600);
    let listing_output = live[1]["raw"]["output"].as_str().unwrap();
    let prefix = listing_output
        .strip_suffix("\n[output truncated at 600 bytes]")
        .unwrap();
    assert_eq!(prefix.len(), 600);
    assert!(prefix.contains("fixture-entry-00-long-name.txt"));
    let j = journal(&s, &sid);
    let tr: Vec<&Value> = j.iter().filter(|r| r["kind"] == "tool_result").collect();
    assert_eq!(tr[0]["attempt_id"], m["attempt_id"]);
    assert_eq!(tr[0]["truncated"], false);
    assert_eq!(tr[1]["attempt_id"], listing["attempt_id"]);
    assert_eq!(tr[1]["truncated"], true);

    // A NEW process loads it: same projector, same metadata, nothing re-run.
    let before = srv.requests.lock().unwrap().len();
    let rec2 = Rec::new(Perm::Allow);
    client!(rec2)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            cx.send_request(s::LoadSessionRequest::new(sid.clone(), s.workspace()))
                .block_task()
                .await?;
            close_after_commands(&cx, &rec2, &sid, 1).await
        })
        .await
        .unwrap();
    assert_eq!(result_metas(&rec2.for_session(&sid)), live);
    assert_eq!(srv.requests.lock().unwrap().len(), before);
    assert_eq!(
        journal(&s, &sid)
            .iter()
            .filter(|r| r["kind"] == "tool_attempt")
            .count(),
        2
    );
}

#[tokio::test]
async fn model_change_is_refused_through_acp_not_silently_switched() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("hi"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let sid_out = Arc::new(Mutex::new(String::new()));
    let so = sid_out.clone();
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            *so.lock().unwrap() = sid.clone();
            prompt(&cx, &sid, text("hello")).await?;
            Ok(())
        })
        .await
        .unwrap();
    let sid = sid_out.lock().unwrap().clone();
    let mut changed = Setup::new(d.path(), &srv.url);
    changed.model = "a-different-model";
    let rec2 = Rec::new(Perm::Allow);
    client!(rec2)
        .connect_with(transport(&changed), async |cx| {
            init(&cx).await;
            let listed = cx
                .send_request(s::ListSessionsRequest::new())
                .block_task()
                .await?;
            assert_eq!(listed.sessions.len(), 1);
            cx.send_request(s::LoadSessionRequest::new(sid.clone(), changed.workspace()))
                .block_task()
                .await?;
            let e = prompt(&cx, &sid, text("again")).await.unwrap_err();
            assert_eq!(code(&e), -32600);
            assert_eq!(e.data.as_ref().unwrap()["code"], "model_mismatch");
            cx.send_request(s::ResumeSessionRequest::new(
                sid.clone(),
                changed.workspace(),
            ))
            .block_task()
            .await?;
            let e = prompt(&cx, &sid, text("again after resume"))
                .await
                .unwrap_err();
            assert_eq!(code(&e), -32600);
            assert_eq!(e.data.as_ref().unwrap()["code"], "model_mismatch");
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn interrupted_attempt_is_never_replayed_through_acp() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = setup_ask(d.path(), &srv.url);
    let sid = "interrupted-acp-0001";
    s.seed(
        sid,
        &[
            rec_json("run_started", json!({"run_id":"r1","system_sha256":"x"})),
            rec_json("user_message", json!({"run_id":"r1","content":"write"})),
            rec_json(
                "assistant_message",
                json!({"run_id":"r1","content":null,
                    "tool_calls":[{"id":"c1","name":"write_file","arguments":WRITE}],
                    "attempt_ids":["att-1"]}),
            ),
            rec_json(
                "tool_attempt",
                json!({"run_id":"r1","attempt_id":"att-1","call_id":"c1","name":"write_file",
                       "arguments":WRITE,"effect":"mutating"}),
            ),
        ],
    );
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let listed = cx
                .send_request(s::ListSessionsRequest::new())
                .block_task()
                .await?;
            assert_eq!(listed.sessions.len(), 1);
            cx.send_request(s::LoadSessionRequest::new(sid.to_string(), s.workspace()))
                .block_task()
                .await?;
            // history shows the attempt as failed/interrupted, not completed
            let st = tool_statuses(&rec.for_session(sid));
            assert_eq!(st.last().unwrap(), "update:Some(Failed)");
            let e = prompt(&cx, sid, text("go on")).await.unwrap_err();
            assert_eq!(code(&e), -32600);
            assert_eq!(e.data.as_ref().unwrap()["code"], "interrupted_effect");
            Ok(())
        })
        .await
        .unwrap();
    assert!(!s.workspace().join("a.txt").exists(), "never replayed");
    assert!(rec.perms.lock().unwrap().is_empty());

    let resumed = Rec::new(Perm::Allow);
    client!(resumed)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            cx.send_request(s::ResumeSessionRequest::new(sid, s.workspace()))
                .block_task()
                .await?;
            assert!(
                resumed
                    .for_session(sid)
                    .iter()
                    .all(|notice| matches!(notice, s::SessionUpdate::AvailableCommandsUpdate(_))),
                "resume may discover commands, but must not replay history"
            );
            let e = prompt(&cx, sid, text("go on")).await.unwrap_err();
            assert_eq!(code(&e), -32600);
            assert_eq!(e.data.as_ref().unwrap()["code"], "interrupted_effect");
            Ok(())
        })
        .await
        .unwrap();
    assert!(!s.workspace().join("a.txt").exists(), "never replayed");
    assert!(resumed.perms.lock().unwrap().is_empty());
    assert!(srv.requests.lock().unwrap().is_empty());
}

fn rec_json(kind: &str, fields: Value) -> Value {
    rec(kind, fields)
}

#[tokio::test]
async fn two_concurrent_sessions_are_isolated_and_one_session_runs_one_turn_at_a_time() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        Step {
            delay_ms: 700,
            status: 200,
            body: text_body("reply"),
        },
        Step {
            delay_ms: 700,
            status: 200,
            body: text_body("reply"),
        },
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let a = new_session(&cx, &s.workspace()).await?;
            let b = new_session(&cx, &s.workspace()).await?;
            assert_ne!(a, b);
            let (ra, rb, busy) = futures::join!(
                prompt(&cx, &a, text("task-for-A")),
                prompt(&cx, &b, text("task-for-B")),
                async {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    prompt(&cx, &a, text("second turn while busy")).await
                }
            );
            assert_eq!(ra?.stop_reason, s::StopReason::EndTurn);
            assert_eq!(rb?.stop_reason, s::StopReason::EndTurn);
            assert_eq!(code(&busy.unwrap_err()), -32600);
            // each session received exactly its own update stream
            for sid in [&a, &b] {
                let n = rec
                    .for_session(sid)
                    .iter()
                    .filter(|u| matches!(u, s::SessionUpdate::AgentMessageChunk(_)))
                    .count();
                assert_eq!(n, 1);
            }
            let ja = std::fs::read_to_string(s.session_path(&a)).unwrap();
            let jb = std::fs::read_to_string(s.session_path(&b)).unwrap();
            assert!(ja.contains("task-for-A") && !ja.contains("task-for-B"));
            assert!(jb.contains("task-for-B") && !jb.contains("task-for-A"));
            assert!(
                !ja.contains("while busy"),
                "the refused turn was never admitted"
            );
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn sessions_per_connection_are_capped_with_a_protocol_error() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "max_acp_sessions = 2";
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let a = new_session(&cx, &s.workspace()).await?;
            let _b = new_session(&cx, &s.workspace()).await?;
            let over = new_session(&cx, &s.workspace()).await.unwrap_err();
            assert_eq!(code(&over), -32600);
            assert!(over.message.contains("session limit"), "{}", over.message);
            // refused, not created: only two journals exist
            let n = std::fs::read_dir(s.home().join("agents").join(s.agent).join("sessions"))
                .unwrap()
                .count();
            assert_eq!(n, 2);
            // re-loading a session this connection already holds is not a new session
            cx.send_request(s::LoadSessionRequest::new(a.clone(), s.workspace()))
                .block_task()
                .await?;
            close_after_commands(&cx, &rec, &a, 2).await
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn no_tool_acp_sessions_keep_their_cwd_without_granting_workspace_access() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(text_body("Original answer")),
        ok(text_body("Child answer")),
    ])
    .await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.tools = &[];
    let cwd = setup.workspace().canonicalize().unwrap();
    let nested = cwd.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let alias = dir.path().join("workspace-alias");
    std::os::unix::fs::symlink(&cwd, &alias).unwrap();
    let legacy = setup.engine().0.create_session().unwrap();
    let legacy_header = &journal(&setup, &legacy)[0];
    assert!(legacy_header["workspace"].is_null());
    assert!(legacy_header.get("acp_cwd").is_none());
    // A formerly bound journal that changed grants and was later stripped of
    // them must not recover its old ACP association from the header.
    setup.seed_with(
        "changed-grants",
        json!({"acp_cwd": cwd}),
        &[
            rec(
                "grants_changed",
                json!({
                    "old_workspace": null, "old_tools": [],
                    "new_workspace": nested, "new_tools": ["read_file"],
                }),
            ),
            rec(
                "grants_changed",
                json!({
                    "old_workspace": nested, "old_tools": ["read_file"],
                    "new_workspace": null, "new_tools": [],
                }),
            ),
        ],
    );

    let recorder = Rec::new(Perm::Allow);
    let ids = Mutex::new(None);
    client!(recorder)
        .connect_with(transport(&setup), async |client| {
            init(&client).await;
            // The latest granted directory remains a project binding, even
            // after all tools were removed. The original cwd cannot load it.
            let refused = client
                .send_request(s::LoadSessionRequest::new("changed-grants", cwd.clone()))
                .block_task()
                .await
                .unwrap_err();
            assert_eq!(code(&refused), -32002, "{refused:?}");
            let refused = client
                .send_request(s::ForkSessionRequest::new("changed-grants", cwd.clone()))
                .block_task()
                .await
                .unwrap_err();
            assert_eq!(code(&refused), -32002, "{refused:?}");
            let parent = new_session(&client, &alias).await?;
            assert_eq!(
                prompt(&client, &parent, text("Retain this conversation"))
                    .await?
                    .stop_reason,
                s::StopReason::EndTurn
            );
            let title = client
                .send_request(s::SetSessionTitleRequest::new(parent.clone(), "Parent"))
                .block_task()
                .await?;
            assert_eq!(title.title, "Parent");
            let rejected = client
                .send_request(s::ForkSessionRequest::new(parent.clone(), nested.clone()))
                .block_task()
                .await
                .unwrap_err();
            assert_eq!(code(&rejected), -32002, "{rejected:?}");
            let fork = client
                .send_request(s::ForkSessionRequest::new(parent.clone(), cwd.clone()))
                .block_task()
                .await?;
            let child = fork.session_id.0.to_string();
            assert_ne!(parent, child);
            client
                .send_request(s::SetSessionTitleRequest::new(child.clone(), "Child"))
                .block_task()
                .await?;
            *ids.lock().unwrap() = Some((parent, child));
            Ok(())
        })
        .await
        .unwrap();
    let (parent, child) = ids.into_inner().unwrap().unwrap();

    for id in [&parent, &child] {
        let header = &journal(&setup, id)[0];
        assert_eq!(header["acp_cwd"], json!(cwd));
        assert!(header["workspace"].is_null());
        assert_eq!(header["tools"], json!([]));
    }

    client!(recorder)
        .connect_with(transport(&setup), async |client| {
            init(&client).await;
            for filter in [
                s::ListSessionsRequest::new(),
                s::ListSessionsRequest::new().cwd(cwd.clone()),
            ] {
                let listing = client.send_request(filter).block_task().await?;
                assert_eq!(listing.sessions.len(), 2);
                for (id, title) in [(&parent, "Parent"), (&child, "Child")] {
                    let row = listing
                        .sessions
                        .iter()
                        .find(|row| row.session_id.0.as_ref() == id)
                        .unwrap();
                    assert_eq!(row.cwd, cwd);
                    assert_eq!(row.title.as_deref(), Some(title));
                }
            }
            use soulsteads_harness::journal::{catalog::Change, SessionStore};
            let store = SessionStore::new(&setup.home(), setup.agent);
            store
                .change_session(&parent, Some(&cwd), Change::Archive)
                .unwrap();
            let active = client
                .send_request(s::ListSessionsRequest::new().cwd(cwd.clone()))
                .block_task()
                .await?;
            assert_eq!(active.sessions.len(), 1);
            assert_eq!(active.sessions[0].session_id.0.as_ref(), child.as_str());
            store
                .change_session(&parent, Some(&cwd), Change::Restore)
                .unwrap();
            let listing = client
                .send_request(s::ListSessionsRequest::new().cwd(nested.clone()))
                .block_task()
                .await?;
            assert!(listing.sessions.is_empty());
            let refused_load = client
                .send_request(s::LoadSessionRequest::new(parent.clone(), nested.clone()))
                .block_task()
                .await
                .unwrap_err();
            assert_eq!(code(&refused_load), -32002, "{refused_load:?}");
            let refused_resume = client
                .send_request(s::ResumeSessionRequest::new(child.clone(), nested.clone()))
                .block_task()
                .await
                .unwrap_err();
            assert_eq!(code(&refused_resume), -32002, "{refused_resume:?}");
            client
                .send_request(s::LoadSessionRequest::new(parent.clone(), cwd.clone()))
                .block_task()
                .await?;
            client
                .send_request(s::ResumeSessionRequest::new(child.clone(), cwd.clone()))
                .block_task()
                .await?;
            assert_eq!(
                prompt(&client, &child, text("Continue in the same directory"))
                    .await?
                    .stop_reason,
                s::StopReason::EndTurn
            );
            Ok(())
        })
        .await
        .unwrap();

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| {
        let request: Value = serde_json::from_str(request).unwrap();
        request["tools"].as_array().is_none_or(Vec::is_empty)
    }));
    assert!(requests[1].contains("Retain this conversation"));
}

#[tokio::test]
async fn acp_fork_preserves_context_and_title_updates_stay_with_one_session() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(text_body("Original answer")),
        ok(text_body("Child answer")),
        ok(text_body("Parent answer")),
    ])
    .await;
    let setup = Setup::new(dir.path(), &server.url);
    let recorder = Rec::new(Perm::Allow);
    let ids = Arc::new(Mutex::new(None));
    let output = ids.clone();
    client!(recorder)
        .connect_with(transport(&setup), async |client| {
            let init = init(&client).await;
            assert!(init.agent_capabilities.session_capabilities.fork.is_some());
            assert!(init.agent_capabilities.session_capabilities.title.is_some());
            let parent = new_session(&client, &setup.workspace()).await?;
            prompt(&client, &parent, text("parent-only setup")).await?;
            let source = std::fs::read(setup.session_path(&parent)).unwrap();
            let title = client
                .send_request(s::SetSessionTitleRequest::new(
                    parent.clone(),
                    "  Original review  ",
                ))
                .block_task()
                .await?;
            assert_eq!(title.title, "Original review");
            assert!(client
                .send_request(s::SetSessionTitleRequest::new(
                    parent.clone(),
                    "invalid\nsecond line",
                ))
                .block_task()
                .await
                .is_err());
            let narrower = setup.workspace().join("narrower");
            std::fs::create_dir(&narrower).unwrap();
            assert!(client
                .send_request(s::ForkSessionRequest::new(parent.clone(), narrower,))
                .block_task()
                .await
                .is_err());
            let fork = client
                .send_request(s::ForkSessionRequest::new(
                    parent.clone(),
                    setup.workspace(),
                ))
                .block_task()
                .await?;
            let child = fork.session_id.0.to_string();
            assert_ne!(parent, child);
            assert_eq!(std::fs::read(setup.session_path(&parent)).unwrap(), source);
            let forked = std::fs::read_to_string(setup.session_path(&child)).unwrap();
            assert!(forked.contains("session_forked") && forked.contains("parent-only setup"));
            assert!(!forked.contains("tool_attempt"));
            assert_eq!(server.requests.lock().unwrap().len(), 1);
            client
                .send_request(s::SetSessionTitleRequest::new(
                    child.clone(),
                    "Child review",
                ))
                .block_task()
                .await?;
            prompt(&client, &child, text("child branch only")).await?;
            prompt(&client, &parent, text("parent continuation")).await?;
            *output.lock().unwrap() = Some((parent, child));
            Ok(())
        })
        .await
        .unwrap();
    let (parent, child) = ids.lock().unwrap().take().unwrap();

    client!(recorder)
        .connect_with(transport(&setup), async |client| {
            init(&client).await;
            assert!(client
                .send_request(s::SetSessionTitleRequest::new(
                    child.clone(),
                    "Unattached rename",
                ))
                .block_task()
                .await
                .is_err());
            let listing = client
                .send_request(s::ListSessionsRequest::new().cwd(setup.workspace()))
                .block_task()
                .await?;
            for (sid, title) in [(&parent, "Original review"), (&child, "Child review")] {
                assert_eq!(
                    listing
                        .sessions
                        .iter()
                        .find(|row| row.session_id.0.as_ref() == sid.as_str())
                        .and_then(|row| row.title.as_deref()),
                    Some(title),
                );
            }
            Ok(())
        })
        .await
        .unwrap();
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[1].contains("parent-only setup") && requests[1].contains("child branch only"));
    assert!(!requests[2].contains("child branch only") && !requests[2].contains("Child answer"));
}

#[tokio::test]
async fn close_releases_a_slot_and_preserves_the_session_for_resume() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("first")), ok(text_body("continued"))]).await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.limits = "max_acp_sessions = 1";
    let recorder = Rec::new(Perm::Allow);
    client!(recorder)
        .connect_with(transport(&setup), async |client| {
            init(&client).await;
            let first = new_session(&client, &setup.workspace()).await?;
            prompt(&client, &first, text("remember original history")).await?;
            let saved = std::fs::read(setup.session_path(&first)).unwrap();
            for _ in 0..2 {
                client
                    .send_request(s::CloseSessionRequest::new(first.clone()))
                    .block_task()
                    .await?;
            }
            assert!(prompt(&client, &first, text("detached prompt"))
                .await
                .is_err());
            assert_eq!(std::fs::read(setup.session_path(&first)).unwrap(), saved);
            let second = new_session(&client, &setup.workspace()).await?;
            assert_ne!(first, second);
            client
                .send_request(s::CloseSessionRequest::new(second))
                .block_task()
                .await?;
            client
                .send_request(s::ResumeSessionRequest::new(
                    first.clone(),
                    setup.workspace(),
                ))
                .block_task()
                .await?;
            assert_eq!(
                prompt(&client, &first, text("continue after close"))
                    .await?
                    .stop_reason,
                s::StopReason::EndTurn
            );
            Ok(())
        })
        .await
        .unwrap();
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].contains("remember original history"));
    assert!(!requests[1].contains("detached prompt"));
}

#[tokio::test]
async fn client_mcp_servers_are_refused_by_default_and_the_error_names_the_operator_switch() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let mut p = Raw::spawn(&s);
    p.call(
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    )
    .await;
    let v = p
        .call(
            2,
            "session/new",
            json!({"cwd": s.workspace(), "mcpServers": [{"name":"x","command":"/bin/true","args":[],"env":[]}]}),
        )
        .await;
    assert_eq!(v["error"]["code"], -32602, "{v}");
    let m = v["error"]["message"].as_str().unwrap();
    assert!(
        m.contains("acp.client_mcp_servers") && m.contains("MUST support stdio"),
        "{m}"
    );
}

// ------------------------------------------- client-supplied MCP servers (switch on)

const ALLOW_CLIENT_MCP: &str = "max_turns = 16\n\n[acp]\nclient_mcp_servers = \"allow\"";
const NOTE: &str = r#"{"name":"acp.txt","content":"from-acp"}"#;

fn mcp_stdio(notes: &std::path::Path) -> Vec<s::McpServer> {
    vec![s::McpServer::Stdio(
        s::McpServerStdio::new("cs", mcp_example_bin()).env(vec![s::EnvVariable::new(
            "MCPT_DIR",
            notes.display().to_string(),
        )]),
    )]
}

#[tokio::test]
async fn client_supplied_stdio_mcp_server_is_forced_to_ask_and_runs_only_when_approved() {
    for (perm, want) in [(Perm::Allow, true), (Perm::Reject, false)] {
        let d = tempfile::tempdir().unwrap();
        let notes = d.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let srv = start(vec![
            ok(calls_body(&[(
                "select",
                "mcp_discover",
                r#"{"tool":"mcp__cs__write_note"}"#,
            )])),
            ok(calls_body(&[("c1", "mcp__cs__write_note", NOTE)])),
            ok(text_body("finished")),
        ])
        .await;
        let mut s = Setup::new(d.path(), &srv.url);
        s.limits = ALLOW_CLIENT_MCP;
        let rec = Rec::new(perm);
        let sid_out = Arc::new(Mutex::new(String::new()));
        let so = sid_out.clone();
        let servers = mcp_stdio(&notes);
        client!(rec)
            .connect_with(transport(&s), async |cx| {
                init(&cx).await;
                let r = cx
                    .send_request(
                        s::NewSessionRequest::new(s.workspace()).mcp_servers(servers.clone()),
                    )
                    .block_task()
                    .await?;
                let sid = r.session_id.0.to_string();
                *so.lock().unwrap() = sid.clone();
                let r = prompt(&cx, &sid, text("write the note")).await?;
                assert_eq!(r.stop_reason, s::StopReason::EndTurn);
                Ok(())
            })
            .await
            .unwrap();
        let requests = srv.requests.lock().unwrap();
        let initial: Value = serde_json::from_str(&requests[0]).unwrap();
        let initially_offered = initial["tools"].as_array().unwrap();
        assert!(initially_offered
            .iter()
            .any(|tool| tool["function"]["name"] == "mcp_discover"));
        assert!(!initially_offered
            .iter()
            .any(|tool| tool["function"]["name"] == "mcp__cs__write_note"));
        // permission was REQUESTED even though nothing in the operator's config says `ask`
        let perms = rec.perms.lock().unwrap();
        assert_eq!(perms.len(), 1, "client-supplied tools must always ask");
        assert!(perms[0]
            .tool_call
            .fields
            .title
            .as_deref()
            .unwrap()
            .starts_with("mcp__cs__write_note"));
        drop(perms);
        assert_eq!(notes.join("acp.txt").exists(), want);
        if want {
            assert_eq!(
                std::fs::read_to_string(notes.join("acp.txt")).unwrap(),
                "from-acp"
            );
        }
        // the server identity is pinned in the session journal
        let sid = sid_out.lock().unwrap().clone();
        let j = journal(&s, &sid);
        let tools = j[0]["tools"].as_array().unwrap();
        assert!(
            tools
                .iter()
                .any(|t| t.as_str().unwrap().starts_with("mcp_server:cs:acp_client@")),
            "{tools:?}"
        );
        let ap = j.iter().find(|v| v["kind"] == "approval_decision").unwrap();
        assert_eq!(ap["decision"], if want { "allow" } else { "deny" });
    }
}

#[tokio::test]
async fn client_mcp_switch_off_refuses_and_on_still_refuses_non_stdio_relative_and_changed_sets() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let notes = d.path().join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = ALLOW_CLIENT_MCP;
    let mut p = Raw::spawn(&s);
    let caps = p
        .call(
            1,
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )
        .await;
    let mcp = &caps["result"]["agentCapabilities"]["mcpCapabilities"];
    assert!(
        mcp["http"] != json!(true) && mcp["sse"] != json!(true),
        "{mcp}"
    );
    let bin = mcp_example_bin();
    let cases = [
        (
            json!([{"type":"http","name":"h","url":"http://127.0.0.1:1/mcp","headers":[]}]),
            "only stdio",
        ),
        (
            json!([{"type":"sse","name":"h","url":"http://127.0.0.1:1/mcp","headers":[]}]),
            "only stdio",
        ),
        (
            json!([{"name":"cs","command":"relative-cmd","args":[],"env":[]}]),
            "absolute",
        ),
        (
            json!([{"name":"Bad Name","command":bin,"args":[],"env":[]}]),
            "name",
        ),
    ];
    for (i, (servers, needle)) in cases.iter().enumerate() {
        let v = p
            .call(
                10 + i as u64,
                "session/new",
                json!({"cwd": s.workspace(), "mcpServers": servers}),
            )
            .await;
        assert_eq!(v["error"]["code"], -32602, "{v}");
        assert!(
            v["error"]["message"].as_str().unwrap().contains(needle),
            "{v}"
        );
    }
    // a session created WITH a server cannot be loaded with a different set
    let ok_servers =
        json!([{"name":"cs","command":bin,"args":[],"env":[{"name":"MCPT_DIR","value":notes}]}]);
    let v = p
        .call(
            30,
            "session/new",
            json!({"cwd": s.workspace(), "mcpServers": ok_servers}),
        )
        .await;
    let sid = v["result"]["sessionId"].as_str().unwrap().to_string();
    drop(p);
    let mut p2 = Raw::spawn(&s);
    p2.call(
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    )
    .await;
    let v = p2
        .call(
            2,
            "session/load",
            json!({"sessionId": sid, "cwd": s.workspace(), "mcpServers": []}),
        )
        .await;
    assert_eq!(v["error"]["code"], -32600, "{v}");
    assert_eq!(v["error"]["data"]["code"], "grants_changed", "{v}");
    let v = p2
        .call(
            3,
            "session/load",
            json!({"sessionId": sid, "cwd": s.workspace(), "mcpServers": ok_servers}),
        )
        .await;
    assert!(v["error"].is_null(), "same server set must load: {v}");
    let mut resumed = Raw::spawn(&s);
    resumed
        .call(1, "initialize", json!({"protocolVersion": 1}))
        .await;
    let v = resumed
        .call(
            2,
            "session/resume",
            json!({"sessionId": sid, "cwd": s.workspace()}),
        )
        .await;
    assert_eq!(v["error"]["code"], -32600, "{v}");
    assert_eq!(v["error"]["data"]["code"], "grants_changed", "{v}");
    let v = resumed
        .call(
            3,
            "session/resume",
            json!({"sessionId": sid, "cwd": s.workspace(), "mcpServers": ok_servers}),
        )
        .await;
    assert!(v.get("error").is_none(), "same server set must resume: {v}");
    let config = &v["result"]["configOptions"][0];
    assert_eq!(config["id"], "model");
    assert_eq!(config["currentValue"], s.model);
    assert_eq!(config["options"].as_array().unwrap().len(), 1);
    assert_eq!(std::fs::read_dir(notes).unwrap().count(), 0);
    assert!(srv.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn acp_client_disconnect_mid_mcp_call_kills_the_server_and_its_grandchild() {
    let d = tempfile::tempdir().unwrap();
    let notes = d.path().join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "select",
            "mcp_discover",
            r#"{"tool":"mcp__op__spawn_child"}"#,
        )])),
        ok(calls_body(&[("c1", "mcp__op__spawn_child", "{}")])),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    let limits = format!(
        "max_turns = 16\n\n[[mcp_servers]]\nname = \"op\"\ntransport = \"stdio\"\ncommand = \"{}\"\ndefault_approval = \"allow\"\n[mcp_servers.env]\nMCPT_DIR = \"{}\"\n",
        mcp_example_bin().display(),
        notes.display()
    );
    s.limits = &limits;
    let mut p = Raw::spawn(&s);
    p.call(
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    )
    .await;
    let v = p
        .call(
            2,
            "session/new",
            json!({"cwd": s.workspace(), "mcpServers": []}),
        )
        .await;
    let sid = v["result"]["sessionId"].as_str().unwrap().to_string();
    p.send(
        &json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
                "params":{"sessionId":sid,"prompt":[{"type":"text","text":"go"}]}})
        .to_string(),
    )
    .await;
    let pids = |notes: &std::path::Path| -> Vec<i32> {
        ["server.pid", "grandchild.pid"]
            .iter()
            .map(|f| {
                std::fs::read_to_string(notes.join(f))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap()
            })
            .collect()
    };
    let mut seen = false;
    for _ in 0..100 {
        if notes.join("grandchild.pid").exists()
            && !std::fs::read_to_string(notes.join("grandchild.pid"))
                .unwrap()
                .is_empty()
        {
            seen = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(seen, "the MCP tool never started");
    let pids = pids(&notes);
    let alive = |pid: i32| common::process_state(pid).is_some_and(common::live_state);
    assert!(pids.iter().all(|p| alive(*p)));
    // client disconnect: close the agent's stdin
    p.stdin = None;
    let st = tokio::time::timeout(std::time::Duration::from_secs(20), p.child.wait())
        .await
        .expect("harness did not exit after client disconnect")
        .unwrap();
    assert!(st.code().is_some());
    // The harness has exited, so nothing may remain: the server is no longer
    // running and is absent from the process table (a leaked zombie would remain only
    // until init reaps it, so allow a short settle window for that).
    let gone = |pid: i32| common::process_state(pid).is_none();
    for _ in 0..80 {
        if pids.iter().all(|p| !alive(*p)) && gone(pids[0]) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("MCP processes survived ACP disconnect: {pids:?}");
}

// ---------------------------------------------------------------- raw stdio peer

#[tokio::test]
async fn session_list_validates_inventory_scope_and_is_read_only() {
    let d = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let srv = start(vec![]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "max_acp_sessions = 1";
    let ws = s.workspace();
    let sub = ws.join("sub");
    std::fs::create_dir(&sub).unwrap();
    s.seed("list-valid-0001", &[]);
    s.seed_with("list-subdir-01", json!({"workspace":sub}), &[]);
    // Effective grants, not the original header workspace, determine cwd.
    s.seed(
        "list-changed-01",
        &[rec(
            "grants_changed",
            json!({
                "old_workspace":ws, "new_workspace":sub, "old_tools":[], "new_tools":[]
            }),
        )],
    );
    s.seed_with("list-outside-1", json!({"workspace":d.path()}), &[]);
    s.seed_with("list-wrong-id", json!({"session_id":"different-id"}), &[]);
    s.seed_with("list-wrong-agent", json!({"agent_id":"another"}), &[]);
    s.seed_with("list-no-workspace", json!({"workspace":null}), &[]);
    let corrupt = s.seed("list-corrupt-1", &[]);
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&corrupt)
        .unwrap()
        .write_all(b"not json\n")
        .unwrap();
    let torn = s.seed("list-torn-0001", &[]);
    std::fs::OpenOptions::new()
        .append(true)
        .open(&torn)
        .unwrap()
        .write_all(b"{\"kind\":")
        .unwrap();
    s.seed("list-locked-01", &[]);
    let (engine, _) = s.engine();
    let lock = engine.store.lock("list-locked-01").unwrap();
    let dir = s
        .session_path("list-valid-0001")
        .parent()
        .unwrap()
        .to_path_buf();
    std::os::unix::fs::symlink(
        s.session_path("list-valid-0001"),
        dir.join("list-symlink-1.jsonl"),
    )
    .unwrap();
    let snapshot = || {
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| {
                let p = e.unwrap().path();
                (p.clone(), std::fs::read(p).unwrap())
            })
            .collect();
        files.sort();
        files
    };
    let before = snapshot();
    let mut p = Raw::spawn(&s);
    let v = p.call(1, "session/list", json!({"cwd":ws})).await;
    assert!(v["error"].is_object(), "initialize is required: {v}");
    let v = p.call(2, "initialize", json!({"protocolVersion":1})).await;
    assert!(v["result"]["agentCapabilities"]["sessionCapabilities"]["list"].is_object());
    for (i, params) in [
        json!({"cwd":"relative"}),
        json!({"cwd":d.path()}),
        json!({"cursor":""}),
        json!({"cursor":"made-up"}),
    ]
    .into_iter()
    .enumerate()
    {
        let v = p.call(3 + i as u64, "session/list", params).await;
        assert_eq!(v["error"]["code"], -32602, "{v}");
    }
    let v = p.call(7, "session/list", json!({"cwd":ws})).await;
    let listed = v["result"]["sessions"].as_array().unwrap();
    assert_eq!(listed.len(), 1, "{v}");
    assert_eq!(listed[0]["sessionId"], "list-valid-0001");
    assert_eq!(listed[0]["cwd"], json!(ws));
    assert!(listed[0]["title"].is_null() && listed[0]["updatedAt"].is_null());
    assert!(v["result"]["nextCursor"].is_null());
    let v = p.call(8, "session/list", json!({"cwd":sub})).await;
    assert_eq!(v["result"]["sessions"].as_array().unwrap().len(), 2, "{v}");
    let v = p.call(9, "session/list", json!({})).await;
    assert_eq!(v["result"]["sessions"].as_array().unwrap().len(), 3, "{v}");
    assert_eq!(
        snapshot(),
        before,
        "no locks, repairs, markers or journal writes"
    );
    // Listing must neither reserve a session nor enable prompting it.
    let v = p
        .call(
            10,
            "session/prompt",
            json!({"sessionId":"list-valid-0001", "prompt":[{"type":"text","text":"hi"}]}),
        )
        .await;
    assert_eq!(v["error"]["code"], -32002);
    let v = p
        .call(11, "session/new", json!({"cwd":ws,"mcpServers":[]}))
        .await;
    assert!(
        v["result"]["sessionId"].is_string(),
        "list consumed no slot: {v}"
    );
    assert!(srv.requests.lock().unwrap().is_empty());
    drop(lock);
    p.stdin.take();
    assert!(p.child.wait().await.unwrap().success());
}

#[tokio::test]
async fn session_list_exact_page_boundary_ignores_ineligible_tail() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let ws = s.workspace();
    let ids: Vec<_> = (0..100).map(|i| format!("page-{i:04}")).collect();
    for id in ids.iter().rev() {
        s.seed(id, &[]);
    }
    s.seed_with("page-9999", json!({"workspace":d.path()}), &[]);

    let mut p = Raw::spawn(&s);
    p.call(1, "initialize", json!({"protocolVersion":1})).await;
    let first = p.call(2, "session/list", json!({"cwd":ws})).await;
    let cursor = first["result"]["nextCursor"].as_str().unwrap();
    let second = p
        .call(3, "session/list", json!({"cwd":ws,"cursor":cursor}))
        .await;
    for (page, expected) in [&first, &second].into_iter().zip(ids.chunks(50)) {
        let listed: Vec<_> = page["result"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["sessionId"].as_str().unwrap())
            .collect();
        assert_eq!(listed, expected);
    }
    assert!(second["result"].get("nextCursor").is_none(), "{second}");
    assert!(srv.requests.lock().unwrap().is_empty());
    p.stdin.take();
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), p.child.wait())
            .await
            .expect("inventory ACP process did not close after EOF")
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn session_list_empty_inventory_does_not_create_state() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let mut p = Raw::spawn(&s);
    p.call(1, "initialize", json!({"protocolVersion":1})).await;
    let v = p
        .call(2, "session/list", json!({"cwd":s.workspace()}))
        .await;
    assert_eq!(v["result"]["sessions"], json!([]));
    assert!(!s.home().exists());
    assert!(srv.requests.lock().unwrap().is_empty());
    p.stdin.take();
    assert!(p.child.wait().await.unwrap().success());
}

struct Raw {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    out: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
}

impl Raw {
    fn spawn(s: &Setup) -> Self {
        let cfg = s.config_path();
        let mut child = tokio::process::Command::new(BIN)
            .args([
                "--config",
                cfg.to_str().unwrap(),
                "--home",
                s.home().to_str().unwrap(),
                "acp",
            ])
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let out = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
        Self { child, stdin, out }
    }

    async fn send(&mut self, line: &str) {
        let si = self.stdin.as_mut().unwrap();
        si.write_all(line.as_bytes()).await.unwrap();
        si.write_all(b"\n").await.unwrap();
        si.flush().await.unwrap();
    }

    /// Next stdout line; every line MUST be a JSON-RPC frame.
    async fn recv(&mut self) -> Value {
        let l = tokio::time::timeout(std::time::Duration::from_secs(10), self.out.next_line())
            .await
            .expect("timed out waiting for a frame")
            .unwrap()
            .expect("agent closed stdout");
        let v: Value = serde_json::from_str(&l).unwrap_or_else(|_| panic!("stdout not JSON: {l}"));
        assert_eq!(
            v["jsonrpc"], "2.0",
            "stdout carries protocol frames only: {l}"
        );
        v
    }

    async fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string())
            .await;
        loop {
            let v = self.recv().await;
            if v["id"] == json!(id) {
                return v;
            }
        }
    }
}

#[tokio::test]
async fn retry_is_reserved_without_changing_ordinary_acp_prompts() {
    let provider = start(vec![
        ok(text_body("ordinary response")),
        ok(text_body("attached text response")),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let setup = Setup::new(dir.path(), &provider.url);
    let mut acp = Raw::spawn(&setup);
    let init = acp
        .call(1, "initialize", json!({"protocolVersion":1}))
        .await;
    assert!(init["result"].is_object());
    let session = acp
        .call(
            2,
            "session/new",
            json!({"cwd":setup.workspace(), "mcpServers":[]}),
        )
        .await["result"]["sessionId"]
        .clone();
    let result = acp
        .call(
            3,
            "session/prompt",
            json!({
                "sessionId":session, "prompt":[{"type":"text","text":"/retry"}]
            }),
        )
        .await;
    assert!(result["error"]["message"]
        .as_str()
        .unwrap()
        .contains("requires a receipt-backed Workboard goal"));
    assert!(provider.requests.lock().unwrap().is_empty());
    let embedded = acp
        .call(
            4,
            "session/prompt",
            json!({
                "sessionId":session, "prompt":[{"type":"text","text":"Explain /retry."}]
            }),
        )
        .await;
    assert_eq!(embedded["result"]["stopReason"], "end_turn");
    let multi = acp.call(5, "session/prompt", json!({
        "sessionId":session, "prompt":[{"type":"text","text":"/retry"},{"type":"text","text":"quoted example"}]
    })).await;
    assert_eq!(multi["result"]["stopReason"], "end_turn");
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].contains("Explain /retry."));
    assert!(requests[1].contains("quoted example"));
}

#[tokio::test]
async fn retry_discovery_does_not_admit_work_on_an_empty_goal_session() {
    let directory = tempfile::tempdir().unwrap();
    let provider = start(vec![]).await;
    let mut setup = Setup::new(directory.path(), &provider.url);
    let goal = format!("{GOAL_WITHOUT_VIEWER}\nwait_for_review = true\n");
    setup.extra_toml = &goal;
    let params = json!({"cwd": setup.workspace(), "mcpServers": []});
    let mut peer = Raw::spawn(&setup);
    peer.call(1, "initialize", json!({"protocolVersion": 1}))
        .await;
    let created = peer.call(2, "session/new", params.clone()).await;
    let sid = created["result"]["sessionId"].as_str().unwrap();
    let notice = peer.recv().await;
    assert_eq!(notice["method"], "session/update");
    assert_eq!(notice["params"]["sessionId"], sid);
    assert_eq!(
        notice["params"]["update"]["sessionUpdate"],
        "available_commands_update"
    );
    assert_eq!(
        notice["params"]["update"]["availableCommands"][0]["name"],
        "retry"
    );

    let journal = setup.session_path(sid);
    let header = std::fs::read(&journal).unwrap();
    let result = peer
        .call(
            3,
            "session/prompt",
            json!({
                "sessionId":sid, "prompt":[{"type":"text","text":"/retry"}]
            }),
        )
        .await;
    assert_eq!(result["error"]["data"]["code"], "session_invalid");
    assert!(result["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no durable goal"));
    assert_eq!(std::fs::read(journal).unwrap(), header);
    assert!(provider.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn one_admission_team_hides_retry_and_explains_reconciliation_on_every_attachment() {
    let directory = tempfile::tempdir().unwrap();
    let provider = start(vec![]).await;
    let children = directory.path().join("children");
    std::fs::create_dir(&children).unwrap();
    let board = directory.path().join("soulsteads-workboard");
    let db = directory.path().join("fixture.sqlite3");
    // This binary cannot serve Workboard. The early refusal must precede
    // connector startup, so running it would make the wire test fail.
    std::fs::copy(BIN, &board).unwrap();
    std::fs::File::create(&db).unwrap();
    let team = format!(
        r#"{GOAL_WITHOUT_VIEWER}
wait_for_review = true
delegate_group = true
writer_mcp_server = "board"
writer_origin = "http://127.0.0.1:1"
artifact_paths = ["report.txt"]
[delegation]
enabled = true
children_root = {children:?}
instructions = "Write one bounded fixture contribution."
tools = ["write_file"]
max_requests = 8
max_tool_calls = 6
deadline_secs = 30
max_output_tokens = 500
artifacts = ["draft.txt"]
max_nesting = 0
[delegation.group]
reviewer_instructions = "Read the contributions."
max_active_children = 2
max_starts = 3
provider_concurrency = 1
snapshot_max_bytes = 2048
[[mcp_servers]]
name = "board"
transport = "stdio"
command = {board:?}
args = ["--db", {db:?}, "mcp"]
env_pass = ["WORKBOARD_API_KEY"]
tools = {{workboard_execute = "allow"}}
"#
    );
    let goal = format!("{GOAL_WITHOUT_VIEWER}\nwait_for_review = true\n");
    for combined in [true, false] {
        let case = directory
            .path()
            .join(if combined { "team" } else { "solo" });
        std::fs::create_dir(&case).unwrap();
        let mut setup = Setup::new(&case, &provider.url);
        if combined {
            setup.tools = &["delegate_group", "write_file"];
            setup.limits = "max_turns = 10\nmax_tool_calls = 10\ndeadline_secs = 60\ntool_output_max_bytes = 32768";
        }
        setup.extra_toml = if combined { &team } else { &goal };
        let mut session = None;
        for method in ["session/new", "session/load", "session/resume"] {
            let mut peer = Raw::spawn(&setup);
            peer.call(1, "initialize", json!({"protocolVersion": 1}))
                .await;
            let mut params = json!({"cwd": setup.workspace(), "mcpServers": []});
            if let Some(sid) = &session {
                params["sessionId"] = json!(sid);
            }
            let attached = peer.call(2, method, params).await;
            assert!(attached["result"].is_object(), "{method}: {attached}");
            let sid = session.get_or_insert_with(|| {
                attached["result"]["sessionId"].as_str().unwrap().to_owned()
            });
            let journal = setup.session_path(sid);
            let before = std::fs::read(&journal).unwrap();
            peer.send(
                &json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{
                    "sessionId":sid, "prompt":[{"type":"text","text":"/retry"}]
                }})
                .to_string(),
            )
            .await;
            let mut advertised = false;
            let reply = loop {
                let frame = peer.recv().await;
                if frame["id"] == json!(3) {
                    break frame;
                }
                if let Some(commands) = frame["params"]["update"]["availableCommands"].as_array() {
                    advertised |= commands.iter().any(|command| command["name"] == "retry");
                }
            };
            assert_eq!(advertised, !combined, "{method} discovery");
            assert_eq!(
                reply["error"]["code"],
                acp::Error::invalid_request().code.value(),
                "{reply}"
            );
            assert_eq!(reply["error"]["data"]["code"], "session_invalid");
            let message = reply["error"]["message"].as_str().unwrap();
            if combined {
                assert!(
                    message.starts_with("goal_team_reconciliation_required:"),
                    "{reply}"
                );
                assert!(
                    message.contains("Inspect the original group, charges, and Workboard receipts")
                );
            } else {
                assert!(message.contains("no durable goal"), "{reply}");
            }
            assert_eq!(std::fs::read(journal).unwrap(), before);
            assert!(provider.requests.lock().unwrap().is_empty());
            assert!(std::fs::read_dir(&children).unwrap().next().is_none());
            peer.stdin.take();
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(5), peer.child.wait())
                    .await
                    .unwrap()
                    .unwrap()
                    .success()
            );
        }
    }
}

#[tokio::test]
async fn goal_view_requires_exact_initial_opt_in_and_precedes_terminal_reply() {
    const CAPABILITY: &str = "soulsteads/goal-status";
    const NOTIFICATION: &str = "_soulsteads/goal-status";
    let offers = [
        None,
        Some(json!({"version": 2})),
        Some(json!({"version": 1, "extra": true})),
        Some(json!({"version": 1})),
    ];
    for offer in offers {
        let directory = tempfile::tempdir().unwrap();
        let provider = start(vec![ok(text_body("A synthetic model reply"))]).await;
        let mut setup = Setup::new(directory.path(), &provider.url);
        setup.extra_toml = GOAL_WITHOUT_VIEWER;
        let mut peer = Raw::spawn(&setup);
        let requested = offer.as_ref() == Some(&json!({"version": 1}));
        let initialize = |offer: Option<Value>| {
            let mut params = json!({"protocolVersion": 1});
            if let Some(offer) = offer {
                params["clientCapabilities"]["_meta"][CAPABILITY] = offer;
            }
            params
        };
        let init = peer.call(1, "initialize", initialize(offer)).await;
        assert_eq!(
            init["result"]["agentCapabilities"]["_meta"]
                .get(CAPABILITY)
                .is_some_and(|value| *value == json!({"version": 1})),
            requested,
        );
        if !requested {
            let repeated = peer
                .call(2, "initialize", initialize(Some(json!({"version": 1}))))
                .await;
            assert!(repeated["result"]["agentCapabilities"]["_meta"][CAPABILITY].is_null());
        }
        let session = peer
            .call(
                3,
                "session/new",
                json!({"cwd": setup.workspace(), "mcpServers": []}),
            )
            .await;
        let sid = session["result"]["sessionId"].as_str().unwrap();
        let before = std::fs::read(setup.session_path(sid)).unwrap();
        let probe = peer.call(4, NOTIFICATION, json!({"sessionId": sid})).await;
        assert_eq!(probe["error"]["code"], -32601);
        assert!(provider.requests.lock().unwrap().is_empty());
        assert_eq!(std::fs::read(setup.session_path(sid)).unwrap(), before);

        peer.send(
            &json!({"jsonrpc":"2.0","id":5,"method":"session/prompt",
                    "params":{"sessionId":sid,"prompt":[{"type":"text","text":"Start the goal"}]}})
            .to_string(),
        )
        .await;
        let mut views = Vec::new();
        let response = loop {
            let frame = peer.recv().await;
            if frame["id"] == 5 {
                break frame;
            }
            if frame["method"] == NOTIFICATION {
                views.push(frame["params"].clone());
            }
        };
        assert_eq!(response["error"]["code"], -32603);
        assert_eq!(provider.requests.lock().unwrap().len(), 1);
        let terminal = &response["error"]["data"][CAPABILITY];
        if requested {
            assert_eq!(views.len(), 2);
            assert_eq!(views[0]["ordinal"], 1);
            assert_eq!(views[0]["disposition"], "runnable");
            assert_eq!(views[0]["terminal"], false);
            assert_eq!(terminal, &views[1]);
            assert_eq!(terminal["ordinal"], 2);
            assert_eq!(terminal["disposition"], "blocked");
            assert_eq!(terminal["reason"], "goal_permission_required");
            assert_eq!(terminal["nextActor"], "operator");
            assert_eq!(terminal["sessionId"], sid);
            assert_eq!(terminal["runId"], response["error"]["data"]["run_id"]);
            assert_eq!(terminal["goalId"], views[0]["goalId"]);
            assert_eq!(terminal["budget"]["requestsReserved"], 1);
            assert_eq!(terminal["terminal"], true);
            assert_eq!(terminal["observation"], "unavailable");
            assert!(!terminal.as_object().unwrap().contains_key("observedAtMs"));
            assert!(!terminal.as_object().unwrap().contains_key("submissionId"));
            assert!(!terminal.to_string().contains("A synthetic model reply"));
        } else {
            assert!(terminal.is_null());
            assert!(views.is_empty());
        }

        drop(peer.stdin.take());
        assert!(peer.child.wait().await.unwrap().success());
    }
}

#[tokio::test]
async fn malformed_frames_get_protocol_errors_and_the_connection_survives() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let mut p = Raw::spawn(&s);
    p.send("this is not json").await;
    let v = p.recv().await;
    assert_eq!(v["error"]["code"], -32700);
    p.send("[]").await; // batches are not supported
    assert_eq!(p.recv().await["error"]["code"], -32600);
    p.send(r#"{"jsonrpc":"2.0","id":9,"method":"initialize","params":{"protocolVersion":"nope"}}"#)
        .await;
    let v = p.recv().await;
    assert!(
        v["error"]["code"] == -32602 || v["error"]["code"] == -32600,
        "{v}"
    );
    // the SDK itself refuses everything else until initialize has completed
    let v = p.call(2, "bogus/method", json!({})).await;
    assert_eq!(v["error"]["code"], -32600, "{v}");
    let v = p
        .call(
            4,
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )
        .await;
    assert_eq!(v["result"]["protocolVersion"], 1);
    // unknown method
    let v = p.call(3, "bogus/method", json!({})).await;
    assert_eq!(v["error"]["code"], -32601, "{v}");
    // An advertised delete needs an actual session ID.
    let v = p.call(5, "session/delete", json!({})).await;
    assert_eq!(v["error"]["code"], -32602, "{v}");
    // a client-side method sent to the agent is not served either
    let v = p
        .call(6, "fs/read_text_file", json!({"sessionId":"x","path":"/x"}))
        .await;
    assert!(
        v["error"]["code"] == -32601 || v["error"]["code"] == -32600,
        "{v}"
    );
    // still alive and serving
    let v = p
        .call(
            4,
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )
        .await;
    assert_eq!(v["result"]["protocolVersion"], 1);
}

#[tokio::test]
async fn an_unsupported_protocol_version_is_answered_with_the_supported_one() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let mut p = Raw::spawn(&s);
    for requested in [0u64, 2, 99] {
        let v = p
            .call(
                10 + requested,
                "initialize",
                json!({"protocolVersion": requested, "clientCapabilities": {}}),
            )
            .await;
        assert_eq!(
            v["result"]["protocolVersion"], 1,
            "requested {requested}: {v}"
        );
        assert_eq!(v["result"]["agentCapabilities"]["loadSession"], true);
        assert_eq!(v["result"]["authMethods"], json!([]));
    }
}

#[tokio::test]
async fn an_oversize_frame_closes_the_connection_without_buffering_or_garbage_on_stdout() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let mut p = Raw::spawn(&s);
    let v = p
        .call(
            1,
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )
        .await;
    assert_eq!(v["result"]["protocolVersion"], 1);
    let big = "x".repeat(5 * 1024 * 1024);
    {
        let si = p.stdin.as_mut().unwrap();
        // the agent may close before we finish writing; that is the point
        let _ = si.write_all(big.as_bytes()).await;
        let _ = si.write_all(b"\n").await;
        let _ = si.flush().await;
    }
    let st = tokio::time::timeout(std::time::Duration::from_secs(15), p.child.wait())
        .await
        .expect("agent must stop reading an oversize frame")
        .unwrap();
    assert!(
        !st.success(),
        "an oversize frame is a transport error, not a clean exit"
    );
    // any remaining stdout is still only protocol frames
    while let Ok(Some(l)) = p.out.next_line().await {
        let v: Value = serde_json::from_str(&l).unwrap();
        assert_eq!(v["jsonrpc"], "2.0");
    }
}

#[tokio::test]
async fn client_disconnect_mid_run_stops_cleanly_and_leaves_an_honest_journal() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![Step {
        delay_ms: 8000,
        status: 200,
        body: text_body("late"),
    }])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let mut p = Raw::spawn(&s);
    p.call(
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    )
    .await;
    let v = p
        .call(
            2,
            "session/new",
            json!({"cwd": s.workspace(), "mcpServers": []}),
        )
        .await;
    let sid = v["result"]["sessionId"].as_str().unwrap().to_string();
    p.send(
        &json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
                "params":{"sessionId": sid, "prompt":[{"type":"text","text":"slow"}]}})
        .to_string(),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    drop(p.stdin.take()); // client goes away mid-run
    let st = tokio::time::timeout(std::time::Duration::from_secs(15), p.child.wait())
        .await
        .expect("agent must exit after the client disconnects")
        .unwrap();
    assert!(st.success(), "clean shutdown on disconnect: {st:?}");
    let j = journal(&s, &sid);
    let fin = j
        .iter()
        .rev()
        .find(|v| v["kind"] == "run_finished")
        .expect("terminal record");
    assert_eq!(fin["status"], "cancelled");
}

async fn kill_approval_fixture_child(child: &mut tokio::process::Child) -> std::io::Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(3), child.kill())
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "reap exceeded 3 seconds"))?
}

async fn approval_peer_phase<T>(
    peer: &mut Raw,
    phase: &str,
    action: impl AsyncFnOnce(&mut Raw) -> T,
) -> T {
    let deadline = std::time::Duration::from_secs(8);
    match tokio::time::timeout(deadline, action(peer)).await {
        Ok(value) => value,
        Err(_) => {
            let pid = peer.child.id();
            let reaped = kill_approval_fixture_child(&mut peer.child).await;
            panic!("{phase}: timed out after {deadline:?}; ACP child {pid:?} reap: {reaped:?}");
        }
    }
}

async fn close_approval_peer(peer: &mut Raw, phase: &str) {
    approval_peer_phase(peer, phase, async |peer| {
        drop(peer.stdin.take());
        let drain = async {
            while peer.out.next_line().await?.is_some() {}
            Ok(())
        };
        let (exit, ()) = tokio::try_join!(peer.child.wait(), drain)
            .unwrap_or_else(|err| panic!("{phase}: {err}"));
        assert!(exit.success(), "{phase}: {exit}");
    })
    .await;
}

async fn approval_cli_output(
    child: &mut tokio::process::Child,
    phase: &str,
    deadline: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    let mut stdout = child.stdout.take().expect("CLI stdout pipe");
    let mut stderr = child.stderr.take().expect("CLI stderr pipe");
    let mut output = Vec::new();
    let mut errors = Vec::new();
    let complete = async {
        tokio::try_join!(
            child.wait(),
            stdout.read_to_end(&mut output),
            stderr.read_to_end(&mut errors)
        )
    };
    let error = match tokio::time::timeout(deadline, complete).await {
        Ok(Ok((status, _, _))) => {
            return Ok(std::process::Output {
                status,
                stdout: output,
                stderr: errors,
            });
        }
        Ok(Err(error)) => error,
        Err(_) => std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("CLI timed out after {deadline:?}"),
        ),
    };
    let pid = child.id();
    let reaped = kill_approval_fixture_child(child).await;
    Err(std::io::Error::new(
        error.kind(),
        format!("{phase}: {error}; CLI child {pid:?} reap: {reaped:?}"),
    ))
}

#[tokio::test]
async fn approval_cli_timeout_reaps_the_silent_child() {
    let mut child = tokio::process::Command::new("sleep")
        .arg("60")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().unwrap();
    let error = approval_cli_output(
        &mut child,
        "queue approval-wait correction",
        std::time::Duration::from_millis(100),
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(error.to_string().contains("queue approval-wait correction"));
    assert!(error.to_string().contains(&format!("Some({pid})")));
    assert!(!child.try_wait().unwrap().unwrap().success());
    assert!(child.id().is_none());
}

#[tokio::test]
async fn stdin_eof_during_permission_rejects_queued_correction_and_allows_resume() {
    const CORRECTION: &str = "undelivered approval-wait correction";
    const FRESH: &str = "fresh turn after reconnect";
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[("c1", "write_file", WRITE)])),
        ok(text_body("fresh turn completed")),
    ])
    .await;
    let mut s = setup_ask(d.path(), &srv.url);
    s.extra_toml = "[observation]\napproval_waits = true";
    let cfg = s.config_path();
    let home = s.home();
    let workspace = s.workspace();
    let target = workspace.join("a.txt");
    std::fs::write(&target, b"original").unwrap();
    let mut p = Raw::spawn(&s);
    approval_peer_phase(&mut p, "initialize original ACP", async |p| {
        p.call(1, "initialize", json!({"protocolVersion":1})).await
    })
    .await;
    let session_params = json!({"cwd":workspace,"mcpServers":[]});
    let v = approval_peer_phase(&mut p, "create ACP session", async |p| {
        p.call(2, "session/new", session_params.clone()).await
    })
    .await;
    let sid = v["result"]["sessionId"].as_str().unwrap();
    let steer = async |peer: &mut Raw, phase: &str, subcommand: &str, value: &str| {
        let command = tokio::process::Command::new(BIN)
            .arg("--config")
            .arg(&cfg)
            .arg("--home")
            .arg(&home)
            .args([subcommand, sid, value])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let receipt = match command {
            Ok(mut child) => {
                match approval_cli_output(&mut child, phase, std::time::Duration::from_secs(5))
                    .await
                {
                    Ok(result) if result.status.success() => {
                        serde_json::from_slice::<Value>(&result.stdout)
                            .map_err(|error| format!("invalid CLI receipt: {error}"))
                    }
                    Ok(result) => Err(format!("CLI failed: {result:?}")),
                    Err(error) => Err(error.to_string()),
                }
            }
            Err(error) => Err(format!("could not start CLI: {error}")),
        };
        match receipt {
            Ok(value) => value,
            Err(error) => {
                let pid = peer.child.id();
                let reaped = kill_approval_fixture_child(&mut peer.child).await;
                panic!("{phase}: {error}; ACP child {pid:?} reap: {reaped:?}");
            }
        }
    };
    let prompt_params = |text| json!({"sessionId":sid,"prompt":[{"type":"text","text":text}]});
    let permission = approval_peer_phase(&mut p, "wait for ACP permission request", async |p| {
        p.send(
            &json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":prompt_params("propose a write")})
                .to_string(),
        )
        .await;
        loop {
            let frame = p.recv().await;
            assert_ne!(frame["id"], 3, "prompt ended before ACP permission: {frame}");
            if frame["method"] == "session/request_permission" {
                break frame;
            }
        }
    })
    .await;
    assert_eq!(permission["params"]["sessionId"], sid);
    let call = &permission["params"]["toolCall"];
    assert_eq!(call["title"], "write_file a.txt");
    let queued = steer(
        &mut p,
        "queue approval-wait correction",
        "steer",
        CORRECTION,
    )
    .await;
    assert_eq!(queued["state"], "queued");
    let id = queued["followup_id"].as_str().unwrap();
    assert_eq!(
        steer(&mut p, "read queued correction", "steer-status", id).await["state"],
        "queued"
    );

    // A separate installed CLI is a reader, not the ACP approver. Disconnect
    // it after catching up, without answering the ACP owner's pending request.
    let run = journal(&s, sid)
        .into_iter()
        .find(|r| r["kind"] == "run_started")
        .unwrap()["run_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let watch = |cursor: Option<&str>| {
        let mut command = tokio::process::Command::new(BIN);
        command
            .arg("--config")
            .arg(&cfg)
            .arg("--home")
            .arg(&home)
            .args(["watch", sid, "--run", run.as_str(), "--include-approvals"]);
        if let Some(cursor) = cursor {
            command.args(["--cursor", cursor]);
        } else {
            command.args(["--wait-secs", "10"]);
        }
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let before_watch = std::fs::read(s.session_path(sid)).unwrap();
    let mut watcher = watch(None);
    let mut lines = tokio::io::BufReader::new(watcher.stdout.take().unwrap()).lines();
    let (cursor, watched) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut watched = String::new();
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(cursor) = line.strip_prefix("Reconnect cursor: ") {
                return (cursor.to_owned(), watched);
            }
            watched.push_str(&line);
        }
        panic!("watcher exited without a cursor");
    })
    .await
    .unwrap();
    assert!(
        watched.contains("Approval requested (recorded)"),
        "{watched}"
    );
    assert!(
        watched.contains(call["toolCallId"].as_str().unwrap()),
        "{watched}"
    );
    assert!(!watched.contains("Run finished:"));
    assert!(!watched.contains("a.txt"));
    assert!(!watched.contains(CORRECTION));
    kill_approval_fixture_child(&mut watcher).await.unwrap();
    assert!(
        p.child.try_wait().unwrap().is_none(),
        "reader disconnect stopped owner"
    );
    assert_eq!(std::fs::read(s.session_path(sid)).unwrap(), before_watch);
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
    assert_eq!(std::fs::read(&target).unwrap(), b"original");

    close_approval_peer(&mut p, "exit original ACP after permission-wait EOF").await;
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
    let recorded_at_eof = std::fs::read(s.session_path(sid)).unwrap();
    let observed_at_eof = approval_cli_output(
        &mut watch(Some(&cursor)),
        "reattach local watcher after ACP permission EOF",
        std::time::Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(observed_at_eof.status.success(), "{observed_at_eof:?}");
    let observed = String::from_utf8(observed_at_eof.stdout).unwrap();
    assert_eq!(
        observed
            .matches("Approval decision (recorded): cancelled")
            .count(),
        1,
        "{observed}"
    );
    assert_eq!(
        observed.matches("Run finished: cancelled").count(),
        1,
        "{observed}"
    );
    assert!(
        !observed.contains("Approval requested (recorded)"),
        "{observed}"
    );
    assert!(!observed.contains("a.txt"), "{observed}");
    assert!(!observed.contains(CORRECTION), "{observed}");
    assert_eq!(std::fs::read(s.session_path(sid)).unwrap(), recorded_at_eof);
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
    let rejected = steer(
        &mut p,
        "read rejected correction after EOF",
        "steer-status",
        id,
    )
    .await;
    assert_eq!(rejected["followup_id"], id);
    assert_eq!(rejected["state"], "rejected");
    assert_eq!(rejected["reason"], "owner_run_ended");
    let j = journal(&s, sid);
    let approval = j.iter().find(|r| r["kind"] == "approval_decision").unwrap();
    assert_eq!(approval["attempt_id"], call["toolCallId"]);
    assert_eq!(approval["decision"], "cancelled", "{approval}");
    let result = j.iter().find(|r| r["kind"] == "tool_result").unwrap();
    assert_eq!(result["attempt_id"], call["toolCallId"]);
    assert_eq!(result["status"], "cancelled");
    assert_eq!(j.last().unwrap()["kind"], "run_finished");
    assert_eq!(j.last().unwrap()["status"], "cancelled");

    let mut fresh = Raw::spawn(&s);
    approval_peer_phase(&mut fresh, "initialize fresh ACP", async |p| {
        p.call(1, "initialize", json!({"protocolVersion":1})).await
    })
    .await;
    let mut load = session_params;
    load["sessionId"] = json!(sid);
    let loaded = approval_peer_phase(&mut fresh, "load the same ACP session", async |p| {
        p.call(2, "session/load", load).await
    })
    .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    assert_eq!(journal(&s, sid), j);
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
    let continued = approval_peer_phase(&mut fresh, "complete fresh ACP prompt", async |p| {
        p.call(3, "session/prompt", prompt_params(FRESH)).await
    })
    .await;
    assert_eq!(continued["result"]["stopReason"], "end_turn", "{continued}");
    close_approval_peer(&mut fresh, "exit fresh ACP after continuation").await;
    assert_eq!(
        steer(
            &mut fresh,
            "read rejected correction after restart",
            "steer-status",
            id
        )
        .await,
        rejected
    );
    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| !r.contains(CORRECTION)));
    assert!(requests[1].contains(FRESH));
    drop(requests);
    let continued_journal = journal(&s, sid);
    assert!(continued_journal
        .iter()
        .all(|r| r["kind"] != "tool_attempt"));
    assert_eq!(std::fs::read(target).unwrap(), b"original");
}

/// LIVE proof with the official Rust client against a real model. Ignored by
/// default; run with the env vars below (see docs and evidence/m2):
///   LIVE_BIN  installed harness binary      LIVE_CFG  agent.toml (write_file = "ask")
///   LIVE_HOME fresh home                    LIVE_WS   workspace (= grants.workspace)
///   LIVE_OUT  transcript output path
#[tokio::test]
#[ignore = "live: needs a real local model; see LIVE_* env vars"]
async fn live_official_rust_client_allow_reject_and_cancel() {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} not set"));
    let (bin, cfg, home, ws, out) = (
        env("LIVE_BIN"),
        env("LIVE_CFG"),
        env("LIVE_HOME"),
        std::path::PathBuf::from(env("LIVE_WS")),
        env("LIVE_OUT"),
    );
    let agent = || {
        AcpAgent::new(AcpAgentConfig::new(&bin).args([
            "--config".to_string(),
            cfg.clone(),
            "--home".to_string(),
            home.clone(),
            "acp".to_string(),
        ]))
    };
    let mut transcript = vec![];
    for (scenario, mode, file, task) in [
        (
            "allow",
            Perm::Allow,
            "notes/rs-allowed.txt",
            "Create a file named notes/rs-allowed.txt containing exactly the text RS_ACP_OK 3306 and confirm.",
        ),
        (
            "reject",
            Perm::Reject,
            "notes/rs-rejected.txt",
            "Create a file named notes/rs-rejected.txt containing exactly the text SHOULD_NOT_EXIST and say whether it worked.",
        ),
        (
            "cancel",
            Perm::CancelSession,
            "notes/rs-cancelled.txt",
            "Create a file named notes/rs-cancelled.txt containing exactly the text SHOULD_NOT_EXIST.",
        ),
    ] {
        let rec = Rec::new(mode);
        let stop = Arc::new(Mutex::new(String::new()));
        let st = stop.clone();
        client!(rec)
            .connect_with(agent(), async |cx| {
                init(&cx).await;
                let sid = new_session(&cx, &ws).await?;
                let r = prompt(&cx, &sid, text(task)).await?;
                if scenario == "cancel" {
                    rec.assert_cancel_was_prompt();
                }
                *st.lock().unwrap() = format!("{:?}", r.stop_reason);
                Ok(())
            })
            .await
            .unwrap();
        transcript.push(json!({
            "scenario": scenario,
            "stop_reason": stop.lock().unwrap().clone(),
            "artifact": file,
            "artifact_exists": ws.join(file).exists(),
            "permission_requests": serde_json::to_value(&*rec.perms.lock().unwrap()).unwrap(),
            "updates": serde_json::to_value(&*rec.updates.lock().unwrap()).unwrap(),
        }));
    }
    std::fs::write(&out, serde_json::to_string_pretty(&transcript).unwrap()).unwrap();
    for record in &transcript {
        let expected = if record["scenario"] == "cancel" {
            "Cancelled"
        } else {
            "EndTurn"
        };
        assert_eq!(record["stop_reason"], expected, "{}", record["scenario"]);
        assert_eq!(
            record["permission_requests"].as_array().unwrap().len(),
            1,
            "{}",
            record["scenario"]
        );
        assert_eq!(record["artifact_exists"], record["scenario"] == "allow");
    }
    assert_eq!(
        std::fs::read(ws.join("notes/rs-allowed.txt")).unwrap(),
        b"RS_ACP_OK 3306"
    );
}

#[test]
fn updates_and_outcomes_map_truthfully() {
    use soulsteads_harness::acp::{map_outcome, prompt_text};
    use soulsteads_harness::{RunOutcome, RunStatus};
    let mk = |status, reason: Option<&str>| RunOutcome {
        session_id: "s".into(),
        run_id: "r".into(),
        status,
        reason: reason.map(str::to_string),
        final_text: None,
        turns: 1,
        tool_calls: 0,
        error: None,
    };
    let stop = |o: RunOutcome| map_outcome(&o).map(|r| r.stop_reason);
    assert_eq!(
        stop(mk(RunStatus::Completed, None)).unwrap(),
        s::StopReason::EndTurn
    );
    assert_eq!(
        stop(mk(RunStatus::Completed, Some("finish_reason=length: x"))).unwrap(),
        s::StopReason::MaxTokens
    );
    assert_eq!(
        stop(mk(
            RunStatus::Completed,
            Some("finish_reason=content_filter: x")
        ))
        .unwrap(),
        s::StopReason::Refusal
    );
    assert_eq!(
        stop(mk(RunStatus::Cancelled, Some("cancelled"))).unwrap(),
        s::StopReason::Cancelled
    );
    assert_eq!(
        stop(mk(RunStatus::LimitExceeded, Some("max_turns"))).unwrap(),
        s::StopReason::MaxTurnRequests
    );
    assert_eq!(
        stop(mk(RunStatus::LimitExceeded, Some("max_tokens"))).unwrap(),
        s::StopReason::MaxTokens
    );
    // A permanent refusal before the next request is a protocol error, not a
    // retryable per-turn request limit.
    for why in [
        "max_context_bytes",
        "max_session_tokens",
        "session_token_usage_unverifiable",
    ] {
        assert_eq!(
            code(&stop(mk(RunStatus::LimitExceeded, Some(why))).unwrap_err()),
            -32603,
            "{why}"
        );
    }
    // no ACP stop reason exists for these: protocol errors, never relabelled
    for st in [RunStatus::TimedOut, RunStatus::Failed, RunStatus::Uncertain] {
        assert_eq!(code(&stop(mk(st, Some("why"))).unwrap_err()), -32603);
    }
    assert!(prompt_text(&[]).is_err());
}

/// A skill used through ACP: activation and a bundled-resource read arrive as
/// ordinary tool-call updates (no invented capability), the model gets the body
/// only after the structured call, and `session/load` after the skill changed is
/// refused rather than silently re-reading it.
#[tokio::test]
async fn acp_session_uses_a_skill_through_ordinary_tool_calls() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("skills");
    let sk = root.join("pk");
    std::fs::create_dir_all(sk.join("references")).unwrap();
    std::fs::write(
        sk.join("SKILL.md"),
        "---\nname: pk\ndescription: Pkg for ACP.\n---\nACP-BODY-MARKER\n",
    )
    .unwrap();
    std::fs::write(sk.join("references/r.md"), "ACP-RES-MARKER").unwrap();
    let srv = start(vec![
        ok(calls_body(&[("c1", "skill_activate", r#"{"name":"pk"}"#)])),
        ok(calls_body(&[(
            "c2",
            "skill_read",
            r#"{"skill":"pk","path":"references/r.md"}"#,
        )])),
        ok(text_body("used the skill")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    let extra = format!("[skills]\nroots = [\"{}\"]\n", root.display());
    s.extra_toml = &extra;
    let rec = Rec::new(Perm::Allow);
    let sid_out = Arc::new(Mutex::new(String::new()));
    let so = sid_out.clone();
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            *so.lock().unwrap() = sid.clone();
            let r = prompt(&cx, &sid, text("use the skill")).await?;
            assert_eq!(r.stop_reason, s::StopReason::EndTurn);
            Ok(())
        })
        .await
        .unwrap();
    let sid = sid_out.lock().unwrap().clone();
    let reqs = srv.requests.lock().unwrap().clone();
    assert!(!reqs[0].contains("ACP-BODY-MARKER"));
    assert!(reqs[1].contains("ACP-BODY-MARKER") && !reqs[1].contains("ACP-RES-MARKER"));
    assert!(reqs[2].contains("ACP-RES-MARKER"));
    let ups = rec.for_session(&sid);
    assert_eq!(
        tool_statuses(&ups),
        vec![
            "call:Pending",
            "update:Some(InProgress)",
            "update:Some(Completed)",
            "call:Pending",
            "update:Some(InProgress)",
            "update:Some(Completed)"
        ]
    );
    let calls: Vec<(String, s::ToolKind)> = ups
        .iter()
        .filter_map(|u| match u {
            s::SessionUpdate::ToolCall(c) => Some((c.title.clone(), c.kind)),
            _ => None,
        })
        .collect();
    assert_eq!(calls[0].1, s::ToolKind::Read, "{calls:?}");
    assert_eq!(calls[1].1, s::ToolKind::Read, "{calls:?}");
    let j = journal(&s, &sid);
    assert!(j.iter().any(|v| v["kind"] == "skills_discovered"));
    let names: Vec<_> = j
        .iter()
        .filter(|v| v["kind"] == "tool_attempt")
        .map(|v| v["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, vec!["skill_activate", "skill_read"]);

    // the skill changes on disk: a new connection's session/load is refused
    std::fs::write(
        sk.join("SKILL.md"),
        "---\nname: pk\ndescription: Pkg for ACP.\n---\nCHANGED\n",
    )
    .unwrap();
    let rec2 = Rec::new(Perm::Allow);
    client!(rec2)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let e = cx
                .send_request(s::LoadSessionRequest::new(sid.clone(), s.workspace()))
                .block_task()
                .await
                .unwrap_err();
            assert_eq!(code(&e), -32600);
            assert!(rec2.for_session(&sid).is_empty(), "nothing replayed");
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn acp_session_new_is_refused_when_a_skills_root_overlaps_the_workspace() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    let root = s.workspace().join("skills");
    std::fs::create_dir_all(root.join("pk")).unwrap();
    std::fs::write(
        root.join("pk/SKILL.md"),
        "---\nname: pk\ndescription: Pkg.\n---\nb\n",
    )
    .unwrap();
    let extra = format!("[skills]\nroots = [\"{}\"]\n", root.display());
    s.extra_toml = &extra;
    // the operator-configured workspace overlaps the root: the agent fails
    // closed at startup, before any session exists
    let rec = Rec::new(Perm::Allow);
    // The agent exits at startup, so whether `initialize` is answered before
    // the transport closes is a race. The outcome is therefore asserted on the
    // connection result (the agent's exit, carrying its stderr), never on the
    // initialize response, and no session may have been created.
    let r = client!(rec)
        .connect_with(transport(&s), async |cx| {
            let _ = cx
                .send_request(s::InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await;
            Ok(())
        })
        .await;
    let e = format!("{:?}", r.expect_err("the agent must refuse to start"));
    assert!(
        e.contains("skills root") && e.contains("config_invalid"),
        "{e}"
    );
    assert!(
        e.contains("Process exited with exit status: 2"),
        "expected the agent's nonzero startup exit status in the error: {e}"
    );
    assert!(rec.updates.lock().unwrap().is_empty(), "no session updates");
    let sessions = s.home().join("agents").join(s.agent).join("sessions");
    assert!(
        !sessions.exists() || std::fs::read_dir(&sessions).unwrap().count() == 0,
        "no session journal may be created"
    );
}

#[tokio::test]
async fn acp_session_new_with_a_cwd_overlapping_a_skills_root_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let root = d.path().join("skills");
    std::fs::create_dir_all(root.join("pk")).unwrap();
    std::fs::write(
        root.join("pk/SKILL.md"),
        "---\nname: pk\ndescription: Pkg.\n---\nb\n",
    )
    .unwrap();
    // Config validation requires grants.workspace whenever grants.tools is set,
    // so a client cwd can only narrow the operator workspace. The skills root
    // lies outside it; a cwd inside the root is outside the workspace and is
    // refused by the cwd binding, a cwd containing the root is too.
    let cfg = d.path().join("c.toml");
    let ws = d.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        &cfg,
        format!(
            "[agent]\nid = \"tester\"\ninstructions = \"x\"\n[provider]\nbase_url = \"{}\"\nmodel = \"m\"\n[grants]\nworkspace = \"{}\"\ntools = [\"read_file\", \"write_file\"]\n[skills]\nroots = [\"{}\"]\n",
            srv.url,
            ws.display(),
            root.display()
        ),
    )
    .unwrap();
    let agent = AcpAgent::new(AcpAgentConfig::new(BIN).args([
        "--config".to_string(),
        cfg.display().to_string(),
        "--home".to_string(),
        d.path().join("home").display().to_string(),
        "acp".to_string(),
    ]));
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(agent, async |cx| {
            init(&cx).await;
            for bad in [root.join("pk"), d.path().to_path_buf()] {
                let e = new_session(&cx, &bad).await.unwrap_err();
                assert_eq!(
                    code(&e),
                    -32602,
                    "cwd {} must be refused: {e:?}",
                    bad.display()
                );
            }
            let sid = new_session(&cx, &ws).await?;
            close_after_commands(&cx, &rec, &sid, 1).await
        })
        .await
        .unwrap();
}

/// `provider.stream = true`: each streamed fragment reaches the ACP client as
/// its own `agent_message_chunk`, and the complete message is NOT sent again.
#[tokio::test]
async fn streamed_provider_text_arrives_as_chunks_without_duplicating_the_message() {
    let d = tempfile::tempdir().unwrap();
    let chunk = |t: &str, fin: Option<&str>| json!({"choices":[{"index":0,"delta":{"content":t},"finish_reason":fin}]});
    let srv = start(vec![ok(sse(&[
        chunk("Hel", None),
        chunk("lo ", None),
        chunk("there", Some("stop")),
    ]))])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let cfg = d.path().join("stream.toml");
    std::fs::write(
        &cfg,
        s.toml()
            .replacen("[provider]\n", "[provider]\nstream = true\n", 1),
    )
    .unwrap();
    let agent = AcpAgent::new(AcpAgentConfig::new(BIN).args([
        "--config".to_string(),
        cfg.display().to_string(),
        "--home".to_string(),
        s.home().display().to_string(),
        "acp".to_string(),
    ]));
    let rec = Rec::new(Perm::Allow);
    let sid_out = Arc::new(Mutex::new(String::new()));
    let so = sid_out.clone();
    client!(rec)
        .connect_with(agent, async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            *so.lock().unwrap() = sid.clone();
            let r = prompt(&cx, &sid, text("hi")).await?;
            assert_eq!(r.stop_reason, s::StopReason::EndTurn);
            Ok(())
        })
        .await
        .unwrap();
    let sid = sid_out.lock().unwrap().clone();
    let msgs: Vec<_> = rec
        .for_session(&sid)
        .iter()
        .filter_map(|u| match u {
            s::SessionUpdate::AgentMessageChunk(c) => match &c.content {
                s::ContentBlock::Text(t) => Some(t.text.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(msgs, vec!["Hel", "lo ", "there"]);
}

#[tokio::test]
async fn empty_final_reply_is_an_acp_error_and_a_new_prompt_still_works() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(sse(&[
            json!({"choices":[{"index":0,"delta":{"content":" \n"},"finish_reason":"stop"}]}),
        ])),
        ok(sse(&[
            json!({"choices":[{"index":0,"delta":{"content":" \n"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"content":"STAR851 "},"finish_reason":"stop"}]}),
        ])),
    ])
    .await;
    let mut setup = Setup::new(d.path(), &srv.url);
    setup.provider_extra = "stream = true";
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&setup), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &setup.workspace()).await?;
            let error = prompt(&cx, &sid, text("First request")).await.unwrap_err();
            assert!(error.to_string().contains("malformed_response"), "{error}");
            assert_eq!(srv.requests.lock().unwrap().len(), 1);
            let next = prompt(&cx, &sid, text("Try again")).await?;
            assert_eq!(next.stop_reason, s::StopReason::EndTurn);
            let chunks: Vec<_> = rec
                .for_session(&sid)
                .iter()
                .filter_map(|u| match u {
                    s::SessionUpdate::AgentMessageChunk(c) => match &c.content {
                        s::ContentBlock::Text(t) => Some(t.text.clone()),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            assert_eq!(chunks, [" \n", "STAR851 "]);
            Ok(())
        })
        .await
        .unwrap();
    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let next: Value = serde_json::from_str(&requests[1]).unwrap();
    assert!(!next["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["role"] == "assistant"));
}

/// The opt-in before_stop hook runs in the shared engine: through ACP a blocked
/// check is a protocol error (never an `end_turn`), after a same-session continue.
#[tokio::test(flavor = "multi_thread")]
async fn before_stop_blocked_is_a_protocol_error_not_end_turn() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(text_body("done?")),
        ok(text_body(
            r#"{"decision":"continue","reason":"r","unmet_criteria":["u"],"next_action":"n"}"#,
        )),
        ok(text_body("cannot go on")),
        ok(text_body(
            r#"{"decision":"blocked","reason":"r","blocker":"needs a deploy token"}"#,
        )),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.extra_toml = "[hooks.before_stop]\nenabled = true\nprompt = \"Check the criteria.\"\n";
    let rec = Rec::new(Perm::Allow);
    client!(rec)
        .connect_with(transport(&s), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &s.workspace()).await?;
            let e = prompt(&cx, &sid, text("deploy it")).await.unwrap_err();
            assert!(e.to_string().contains("blocked"), "{e}");
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(srv.requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn inline_image_wire_and_invalid_image_prompts() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("accepted"))]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    for enabled in [false, true] {
        s.provider_extra = if enabled { "vision = true" } else { "" };
        let mut p = Raw::spawn(&s);
        let init = p.call(1, "initialize", json!({"protocolVersion": 1})).await;
        assert_eq!(
            init["result"]["agentCapabilities"]["promptCapabilities"]["image"],
            enabled
        );
        let new = p
            .call(
                2,
                "session/new",
                json!({"cwd":s.workspace(),"mcpServers":[]}),
            )
            .await;
        let sid = new["result"]["sessionId"].as_str().unwrap();
        let journal = s.session_path(sid);
        let before = std::fs::read(&journal).unwrap();
        let uri = format!("{}/unused-image", srv.url);
        let image =
            |data: &str, mime: &str| json!({"type":"image","data":data,"mimeType":mime,"uri":uri});
        let prompt = |img: Value| json!({"sessionId":sid,"prompt":[{"type":"text","text":"ACP attachment"},img]});
        if enabled {
            for (id, img) in [
                (3, image("", "image/png")),
                (4, image("bad!", "image/png")),
                (5, image(PNG64, "image/jpeg")),
            ] {
                let v = p.call(id, "session/prompt", prompt(img)).await;
                assert_eq!(v["error"]["code"], -32602, "{v}");
            }
            assert_eq!(std::fs::read(&journal).unwrap(), before);
            assert!(srv.requests.lock().unwrap().is_empty());
            let v = p
                .call(6, "session/prompt", prompt(image(PNG64, "image/png")))
                .await;
            assert_eq!(v["result"]["stopReason"], "end_turn", "{v}");
            let requests = srv.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let req: Value = serde_json::from_str(&requests[0]).unwrap();
            assert_eq!(
                req["messages"].as_array().unwrap().last().unwrap(),
                &json!({
                    "role":"user","content":[
                        {"type":"text","text":"ACP attachment"},
                        {"type":"image_url","image_url":{"url":format!("data:image/png;base64,{PNG64}")}}
                    ]
                })
            );
            assert!(!requests[0].contains(&uri));
        } else {
            let v = p
                .call(3, "session/prompt", prompt(image(PNG64, "image/png")))
                .await;
            assert_eq!(v["error"]["code"], -32602, "{v}");
            assert_eq!(std::fs::read(&journal).unwrap(), before);
            assert!(srv.requests.lock().unwrap().is_empty());
        }
        p.stdin.take();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(10), p.child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
}

#[tokio::test]
async fn inline_image_frame_over_transport_ceiling_never_reaches_provider() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.provider_extra = "vision = true";
    let mut p = Raw::spawn(&s);
    p.call(1, "initialize", json!({"protocolVersion":1})).await;
    let new = p
        .call(
            2,
            "session/new",
            json!({"cwd":s.workspace(),"mcpServers":[]}),
        )
        .await;
    let sid = new["result"]["sessionId"].as_str().unwrap();
    commands::assert_discovery(&p.recv().await, sid);
    let journal = s.session_path(sid);
    let before = std::fs::read(&journal).unwrap();
    // The media is below the decoded limit. Its base64 plus the ACP envelope
    // is larger than the frame bound, so only transport admission rejects it.
    let mut png = soulsteads_harness::image::base64_decode(PNG64, 1024).unwrap();
    png.resize(3 * 1024 * 1024, 0);
    let wire = soulsteads_harness::image::base64_encode(&png);
    let frame = format!(
        "{}\n",
        json!({
            "jsonrpc":"2.0", "id":3, "method":"session/prompt",
            "params":{"sessionId":sid, "prompt":[{"type":"image","mimeType":"image/png","data":wire}]}
        })
    );
    assert!(frame.len() > soulsteads_harness::acp::MAX_FRAME_BYTES);
    let timeout = std::time::Duration::from_secs(15);
    let _ = tokio::time::timeout(
        timeout,
        p.stdin.as_mut().unwrap().write_all(frame.as_bytes()),
    )
    .await
    .expect("agent must stop reading the oversized frame");
    let status = tokio::time::timeout(timeout, p.child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(!status.success());
    assert!(p.out.next_line().await.unwrap().is_none());
    assert_eq!(std::fs::read(journal).unwrap(), before);
    assert!(srv.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn model_window_checkpoints_acp_and_reopens_with_verified_context_without_tool_replay() {
    let d = tempfile::tempdir().unwrap();
    let args = r#"{"path":"evidence.txt"}"#;
    let seeded = start(vec![
        ok(calls_body(&[("read-1", "read_file", args)])),
        ok(text_body("first answer")),
        ok(calls_body(&[("read-2", "read_file", args)])),
        ok(text_body("second answer")),
        ok(calls_body(&[("read-3", "read_file", args)])),
        ok(text_body(
            "Accepted evidence reference: evidence.txt line 1.",
        )),
        ok(text_body("corrected answer")),
        ok(text_body("loaded answer")),
    ])
    .await;
    let mut setup = Setup::new(d.path(), &seeded.url);
    setup.limits = "max_turns = 8\n[limits.model_context]\nmodel = \"fake-model\"\nwindow_tokens = 10000\nreserve_output_tokens = 1024";
    std::fs::write(
        setup.workspace().join("evidence.txt"),
        "CHECKPOINT FACT\n".repeat(190),
    )
    .unwrap();
    let session = Arc::new(Mutex::new(String::new()));
    let captured = session.clone();
    let first = Rec::new(Perm::Allow);
    client!(first)
        .connect_with(transport(&setup), async |cx| {
            init(&cx).await;
            let sid = new_session(&cx, &setup.workspace()).await?;
            *captured.lock().unwrap() = sid.clone();
            for message in [
                "Read the evidence",
                "Check more of the same source",
                "Correction: preserve the latest accepted value",
            ] {
                assert_eq!(
                    prompt(&cx, &sid, text(message)).await?.stop_reason,
                    s::StopReason::EndTurn
                );
            }
            Ok(())
        })
        .await
        .unwrap();
    let sid = session.lock().unwrap().clone();
    let next = Rec::new(Perm::Allow);
    client!(next)
        .connect_with(transport(&setup), async |cx| {
            init(&cx).await;
            cx.send_request(s::LoadSessionRequest::new(sid.clone(), setup.workspace()))
                .block_task()
                .await?;
            assert_eq!(
                prompt(
                    &cx,
                    &sid,
                    text("Verify that the correction survived restart")
                )
                .await?
                .stop_reason,
                s::StopReason::EndTurn
            );
            Ok(())
        })
        .await
        .unwrap();
    let wire = seeded.requests.lock().unwrap();
    assert_eq!(
        wire.len(),
        8,
        "one extra model request solely for the summary"
    );
    let summary: Value = serde_json::from_str(&wire[5]).unwrap();
    assert!(summary.get("tools").is_none());
    for request in &wire[6..] {
        let value: Value = serde_json::from_str(request).unwrap();
        assert_eq!(value["max_tokens"], 1024);
        assert!(request.contains("Accepted evidence reference: evidence.txt line 1."));
        assert!(request.contains("preserve the latest accepted value"));
        let messages = value["messages"].as_array().unwrap();
        assert!(messages.iter().any(|m| m["tool_call_id"] == "read-3"));
        assert!(messages
            .iter()
            .any(|m| m["tool_calls"][0]["id"] == "read-3"));
    }
    drop(wire);
    let records = journal(&setup, &sid);
    assert_eq!(
        records
            .iter()
            .filter(|r| r["kind"] == "tool_attempt")
            .count(),
        3
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r["kind"] == "compaction_finished")
            .count(),
        1
    );
}

#[path = "acp/commands.rs"]
mod commands;

#[path = "acp/delete.rs"]
mod delete;

#[path = "acp/controls.rs"]
mod controls;

#[path = "acp/planning.rs"]
mod planning;

#[path = "acp/questions.rs"]
mod questions;

#[path = "acp/skill_picker.rs"]
mod skill_picker;
