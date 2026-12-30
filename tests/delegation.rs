//! Scripted-provider diagnostics only. Real installed qualification is separate.
mod common;
use common::*;
use serde_json::{json, Value};
use soulsteads_harness::journal::Record;
use soulsteads_harness::{RunRequest, RunStatus};
use tokio_util::sync::CancellationToken;

fn request(s: Option<&str>) -> RunRequest {
    RunRequest {
        task: "Delegate the task and join its artifact.".into(),
        session_id: s.map(str::to_string),
        ack_interrupted: vec![],
        allow_instruction_change: false,
        allow_grants_change: false,
    }
}
fn policy(d: &std::path::Path, requests: u32, tools: u32) -> String {
    std::fs::create_dir_all(d.join("children")).unwrap();
    format!(
        r#"
[delegation]
enabled = true
children_root = "{}"
instructions = "Write result.txt with the requested result; then finish."
tools = ["write_file"]
max_requests = {requests}
max_tool_calls = {tools}
deadline_secs = 30
max_output_tokens = 1024
artifacts = ["result.txt"]
"#,
        d.join("children").display()
    )
}
fn steps() -> Vec<Step> {
    vec![
        ok(calls_body(&[(
            "d",
            "delegate",
            r#"{"task":"write result.txt containing verified"}"#,
        )])),
        ok(calls_body(&[(
            "w",
            "write_file",
            r#"{"path":"result.txt","content":"verified"}"#,
        )])),
        ok(text_body("child finished")),
        ok(text_body("parent joined")),
    ]
}
#[tokio::test]
async fn approving_the_parent_delegate_does_not_approve_the_child_write() {
    use soulsteads_harness::policy::{ApprovalDecision, ApprovalRequest, Approver};
    struct ParentOnly;
    #[async_trait::async_trait]
    impl Approver for ParentOnly {
        async fn approve(&self, req: &ApprovalRequest, _: &CancellationToken) -> ApprovalDecision {
            if req.tool == "delegate" {
                ApprovalDecision::Allow {
                    source: "fixture".into(),
                }
            } else {
                ApprovalDecision::Deny {
                    source: "fixture".into(),
                    reason: "child approval withheld".into(),
                }
            }
        }
    }
    let d = tempfile::tempdir().unwrap();
    let srv = start(steps()).await;
    let config = format!(
        "{}\n[hooks.before_tool]\nmutating = 'ask'",
        policy(d.path(), 4, 12)
    );
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["delegate", "write_file"];
    s.extra_toml = &config;
    let engine = soulsteads_harness::build_engine_with(
        &s.loaded(),
        &s.home(),
        std::sync::Arc::new(soulsteads_harness::events::NullSink),
        soulsteads_harness::EngineOptions {
            approver: Some(std::sync::Arc::new(ParentOnly)),
            ..Default::default()
        },
    )
    .unwrap();
    let out = engine
        .run(request(None), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed);
    let records = engine.store.records(&out.session_id).unwrap();
    let ws = records
        .iter()
        .find_map(|r| match r {
            Record::ChildFinished { result, .. } => result["workspace"].as_str(),
            _ => None,
        })
        .unwrap();
    assert!(std::path::Path::new(ws).is_dir());
    assert!(!std::path::Path::new(ws).join("result.txt").exists());
    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[2].contains("child approval withheld"));
}

#[tokio::test]
async fn native_child_artifact_correlation_and_shared_four_request_limit_survive_resume() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(steps()).await;
    let pol = policy(d.path(), 4, 12);
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["delegate", "write_file"];
    s.extra_toml = &pol;
    let (e, sink) = s.engine();
    let o = e
        .run(request(None), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    let recs = e.store.records(&o.session_id).unwrap();
    let (child, path) = recs
        .iter()
        .find_map(|r| {
            if let Record::ChildFinished { result, .. } = r {
                Some((
                    result["child_session"].as_str().unwrap(),
                    result["workspace"].as_str().unwrap(),
                ))
            } else {
                None
            }
        })
        .unwrap();
    assert_ne!(child, o.session_id);
    assert_eq!(
        std::fs::read_to_string(std::path::Path::new(path).join("result.txt")).unwrap(),
        "verified"
    );
    assert!(!s.workspace().join("result.txt").exists());
    assert_eq!(
        recs.iter()
            .filter(|r| matches!(r,Record::DelegationCharge{resource,..} if resource=="request"))
            .count(),
        4
    );
    assert_eq!(
        recs.iter()
            .filter(|r| matches!(r,Record::DelegationCharge{resource,..} if resource=="tool"))
            .count(),
        2
    );
    assert_eq!(
        recs.iter()
            .filter(|r| matches!(r, Record::ChildModelResponse { .. }))
            .count(),
        2
    );
    for body in srv.requests.lock().unwrap().iter() {
        let v: Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["max_tokens"], 1024);
    }
    let (fresh, _) = s.engine();
    assert_eq!(
        fresh
            .run(request(Some(&o.session_id)), CancellationToken::new())
            .await
            .unwrap()
            .status,
        RunStatus::LimitExceeded
    );
    assert_eq!(srv.requests.lock().unwrap().len(), 4);
    // Events project child status onto the owning tool, never parent text.
    let events = sink.0.lock().unwrap();
    let progress = events
        .iter()
        .find(|e| {
            matches!(
                e.event,
                soulsteads_harness::events::Event::ChildProgress { .. }
            )
        })
        .unwrap();
    let updates = soulsteads_harness::acp::updates_for(&progress.event);
    assert_eq!(updates.len(), 1);
}
#[tokio::test]
async fn refused_child_usage_counts_once_as_child_not_worker() {
    let d = tempfile::tempdir().unwrap();
    let mut parent: Value = serde_json::from_str(&calls_body(&[(
        "d",
        "delegate",
        r#"{"task":"write result.txt containing verified"}"#,
    )]))
    .unwrap();
    parent["usage"] = json!({"prompt_tokens":4,"completion_tokens":2});
    let refusal = json!({
        "model":"child-served",
        "choices":[{"message":{"role":"assistant","content":null,"refusal":"synthetic child refusal"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":7,"completion_tokens":5}
    });
    let srv = start(vec![
        ok(parent.to_string()),
        ok(refusal.to_string()),
        ok(text_body("parent joined")),
    ])
    .await;
    let pol = policy(d.path(), 4, 12);
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["delegate", "write_file"];
    s.extra_toml = &pol;
    let (e, _) = s.engine();
    let out = e
        .run(request(None), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{out:?}");
    assert_eq!(srv.requests.lock().unwrap().len(), 3);
    let records = e.store.records(&out.session_id).unwrap();
    let usage = soulsteads_harness::usage::SessionUsage::from_records(&records);
    assert_eq!(usage.worker.requests, 2, "{usage:?}");
    assert_eq!(usage.children.requests, 1, "{usage:?}");
    assert_eq!(usage.children.prompt_tokens, 7);
    assert_eq!(usage.children.completion_tokens, 5);
    assert_eq!(usage.children.unknown_requests, 0);
}

#[tokio::test]
async fn rejected_child_response_counts_toward_parent_token_ceiling() {
    for (completion, ceiling_code) in [
        (Some(3), "max_session_tokens"),
        (None, "session_token_usage_unverifiable"),
    ] {
        let d = tempfile::tempdir().unwrap();
        let mut parent: Value = serde_json::from_str(&steps()[0].body).unwrap();
        parent["usage"] = json!({"prompt_tokens":1,"completion_tokens":1});
        let write = r#"{"path":"result.txt","content":"must not execute"}"#;
        let mut child: Value = serde_json::from_str(&calls_body(&[
            ("duplicate", "write_file", write),
            ("duplicate", "write_file", write),
        ]))
        .unwrap();
        child["model"] = json!("fake-served");
        child["usage"] = json!({"prompt_tokens":7,"completion_tokens":completion});
        let srv = start(vec![
            ok(parent.to_string()),
            ok(child.to_string()),
            ok(text_body("parent request must not be sent")),
        ])
        .await;
        let pol = policy(d.path(), 8, 12);
        let mut s = Setup::new(d.path(), &srv.url);
        s.tools = &["delegate", "write_file"];
        s.limits = "max_session_tokens = 10";
        s.extra_toml = &pol;
        let (e, sink) = s.engine();
        let o = e
            .run(request(None), CancellationToken::new())
            .await
            .unwrap();
        let recs = e.store.records(&o.session_id).unwrap();
        let child = recs
            .iter()
            .find_map(|r| match r {
                Record::ChildFinished { result, .. } => Some(result),
                _ => None,
            })
            .unwrap();
        assert_eq!(child["child_status"], "failed");
        assert!(child["reason"]
            .as_str()
            .unwrap()
            .contains("duplicate tool call id"));
        assert!(!std::path::Path::new(child["workspace"].as_str().unwrap())
            .join("result.txt")
            .exists());
        assert_eq!(
            srv.requests.lock().unwrap().len(),
            2,
            "no next parent request"
        );
        assert_eq!(o.status, RunStatus::LimitExceeded);
        assert!(sink.0.lock().unwrap().iter().any(|e| matches!(
            &e.event, soulsteads_harness::events::Event::Error { code, .. } if code == ceiling_code
        )));
        let u = soulsteads_harness::usage::SessionUsage::from_records(&recs);
        assert_eq!(u.children.requests, 1);
        assert_eq!(u.children.prompt_tokens, 7);
        assert_eq!(u.children.completion_tokens, completion.unwrap_or(0));
        assert_eq!(u.children.unknown_requests, u64::from(completion.is_none()));
        let (fresh, _) = s.engine();
        assert_eq!(
            fresh
                .run(request(Some(&o.session_id)), CancellationToken::new())
                .await
                .unwrap()
                .status,
            RunStatus::LimitExceeded
        );
        assert_eq!(
            srv.requests.lock().unwrap().len(),
            2,
            "no request on resume"
        );
    }
}

#[tokio::test]
async fn expanded_input_nested_child_and_second_dispatch_are_denied() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "bad",
            "delegate",
            r#"{"task":"x","tools":["run_command"]}"#,
        )])),
        ok(calls_body(&[("d", "delegate", r#"{"task":"x"}"#)])),
        ok(calls_body(&[("nested", "delegate", r#"{"task":"x"}"#)])),
        ok(text_body("child denied nesting")),
        ok(calls_body(&[("again", "delegate", r#"{"task":"x"}"#)])),
        ok(text_body("done")),
    ])
    .await;
    let pol = policy(d.path(), 6, 12);
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["delegate", "write_file"];
    s.extra_toml = &pol;
    let (e, _) = s.engine();
    let o = e
        .run(request(None), CancellationToken::new())
        .await
        .unwrap();
    let r = e.store.records(&o.session_id).unwrap();
    assert_eq!(
        r.iter()
            .filter(|r| matches!(r, Record::ChildStarted { .. }))
            .count(),
        1
    );
    assert_eq!(
        r.iter()
            .filter(|r| matches!(r,Record::ToolResult{status,..} if status=="denied"))
            .count(),
        2
    );
    let started = r
        .iter()
        .find_map(|r| {
            if let Record::ChildStarted {
                home,
                child_agent,
                child_session,
                ..
            } = r
            {
                Some((home, child_agent, child_session))
            } else {
                None
            }
        })
        .unwrap();
    let store =
        soulsteads_harness::journal::SessionStore::new(std::path::Path::new(started.0), started.1);
    assert!(store
        .records(started.2)
        .unwrap()
        .iter()
        .any(|r| matches!(r,Record::ToolResult{status,..}if status=="denied")));
}
#[tokio::test]
async fn aggregate_tool_limit_stops_child_before_write() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(steps()).await;
    let pol = policy(d.path(), 4, 1);
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["delegate", "write_file"];
    s.extra_toml = &pol;
    let (e, _) = s.engine();
    e.run(request(None), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_dir(d.path().join("children"))
            .unwrap()
            .count(),
        0
    );
}
#[tokio::test]
async fn cancellation_joins_child_and_records_terminal_correlation() {
    let d = tempfile::tempdir().unwrap();
    let mut st = steps();
    st[1].delay_ms = 3000;
    let srv = start(st).await;
    let pol = policy(d.path(), 4, 12);
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["delegate", "write_file"];
    s.extra_toml = &pol;
    let (e, _) = s.engine();
    let cancel = CancellationToken::new();
    let c = cancel.clone();
    let reqs = srv.requests.clone();
    let canceller = tokio::spawn(async move {
        loop {
            if reqs.lock().unwrap().len() >= 2 {
                c.cancel();
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    });
    let o = e.run(request(None), cancel).await.unwrap();
    canceller.await.unwrap();
    assert_eq!(o.status, RunStatus::Cancelled);
    let records = e.store.records(&o.session_id).unwrap();
    assert!(records.iter().any(
        |r| matches!(r,Record::ChildFinished{result,..}if result["child_status"]=="cancelled")
    ));
    assert_eq!(srv.requests.lock().unwrap().len(), 2);
}
#[test]
fn policy_refuses_expansion_nesting_and_unsupported_money() {
    let d = tempfile::tempdir().unwrap();
    let pol = policy(d.path(), 4, 12);
    let mut s = Setup::new(d.path(), "http://127.0.0.1:1/v1");
    s.tools = &["delegate", "write_file"];
    s.extra_toml = &pol;
    for (from, to) in [
        ("tools = [\"write_file\"]", "tools = [\"delegate\"]"),
        ("artifacts = [\"result.txt\"]", "max_nesting = 1"),
        ("artifacts = [\"result.txt\"]", "currency_budget = 1.0"),
        ("artifacts = [\"result.txt\"]", "token_budget = 1"),
    ] {
        let cfg: soulsteads_harness::config::Config =
            toml::from_str(&s.toml().replace(from, to)).unwrap();
        assert!(cfg.validate().is_err());
    }
    let cfg: soulsteads_harness::config::Config = toml::from_str(&s.toml()).unwrap();
    assert!(cfg.validate().is_ok());
    assert!(soulsteads_harness::engine::delegation::validate_paths(
        cfg.delegation.as_ref().unwrap(),
        Some(&d.path().join("children")),
        &s.home(),
        &s.config_path()
    )
    .is_err());
    let _ = json!({"diagnostic":"model-free"});
}

#[tokio::test]
async fn process_loss_never_relaunches_child_and_torn_reservations_are_not_repaired() {
    let d = tempfile::tempdir().unwrap();
    let mut st = steps();
    st[1].delay_ms = 3000;
    let srv = start(st).await;
    let pol = policy(d.path(), 4, 12);
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["delegate", "write_file"];
    s.extra_toml = &pol;
    let (e, _) = s.engine();
    let task = tokio::spawn(async move { e.run(request(None), CancellationToken::new()).await });
    while srv.requests.lock().unwrap().len() < 2 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    task.abort();
    let _ = task.await;
    let (fresh, _) = s.engine();
    let sid = fresh.store.list().unwrap().pop().unwrap();
    assert!(matches!(
        fresh
            .run(request(Some(&sid)), CancellationToken::new())
            .await,
        Err(soulsteads_harness::error::HarnessError::InterruptedEffect(
            _
        ))
    ));
    assert_eq!(srv.requests.lock().unwrap().len(), 2);
    let records = fresh.store.records(&sid).unwrap();
    let (home, agent, child) = records
        .iter()
        .find_map(|r| {
            if let Record::ChildStarted {
                home,
                child_agent,
                child_session,
                ..
            } = r
            {
                Some((home, child_agent, child_session))
            } else {
                None
            }
        })
        .unwrap();
    let mut owned = s.engine().0;
    owned.store = soulsteads_harness::journal::SessionStore::new(std::path::Path::new(home), agent);
    owned.delegation = None;
    let mut req = request(Some(child));
    req.allow_instruction_change = true;
    req.allow_grants_change = true;
    assert!(owned
        .run(req, CancellationToken::new())
        .await
        .unwrap_err()
        .to_string()
        .contains("owned child"));
    // Refuse even after a repeated invocation; the incomplete reservation stays
    // byte-identical, so no first failed resume can refund a subsequent resume.
    use std::io::Write;
    let path = fresh.store.path(&sid).unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"kind\":\"delegation_charge\"")
        .unwrap();
    let bytes = std::fs::read(&path).unwrap();
    for _ in 0..2 {
        assert!(fresh
            .run(request(Some(&sid)), CancellationToken::new())
            .await
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
    assert_eq!(srv.requests.lock().unwrap().len(), 2);
}

fn group_policy(d: &std::path::Path, requests: u32, tools: u32) -> String {
    format!("{}\n[delegation.group]\nreviewer_instructions = \"Read-only reviewer: check actual snapshot evidence; no approval authority.\"\nmax_active_children = 2\nmax_starts = 3\nprovider_concurrency = 1\nsnapshot_max_bytes = 2048\n", policy(d, requests, tools))
}
fn group_steps() -> Vec<Step> {
    vec![
        ok(calls_body(&[(
            "g",
            "delegate_group",
            r#"{"tasks":["derive alpha from raw inputs","derive beta from other raw inputs"]}"#,
        )])),
        Step {
            delay_ms: 80,
            ..ok(calls_body(&[(
                "a",
                "write_file",
                r#"{"path":"result.txt","content":"alpha"}"#,
            )]))
        },
        ok(calls_body(&[(
            "b",
            "write_file",
            r#"{"path":"result.txt","content":"beta"}"#,
        )])),
        ok(text_body("finished")),
        ok(text_body("finished")),
        ok(text_body("reviewed actual artifact bytes")),
        ok(text_body("parent joined")),
    ]
}

#[tokio::test]
async fn queued_group_worker_checks_shared_tokens_before_dispatch() {
    for (completion, reason) in [
        (Some(4), "max_session_tokens"),
        (None, "session_token_usage_unverifiable"),
    ] {
        let d = tempfile::tempdir().unwrap();
        let mut steps = group_steps();
        let mut parent: Value = serde_json::from_str(&steps[0].body).unwrap();
        parent["usage"] = json!({"prompt_tokens":1,"completion_tokens":1});
        steps[0].body = parent.to_string();
        let mut first_worker: Value = serde_json::from_str(&text_body("No artifact yet.")).unwrap();
        first_worker["usage"] = json!({"prompt_tokens":5,"completion_tokens":completion});
        steps[1].body = first_worker.to_string();
        let srv = start(steps).await;
        let pol = group_policy(d.path(), 8, 12);
        let mut s = Setup::new(d.path(), &srv.url);
        s.tools = &["delegate_group", "write_file"];
        s.limits = "tool_output_max_bytes = 32768\nmax_session_tokens = 10";
        s.extra_toml = &pol;
        let (e, _) = s.engine();
        let result = e
            .run(request(None), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            srv.requests.lock().unwrap().len(),
            2,
            "queued sibling must not dispatch"
        );
        assert_eq!(result.status, RunStatus::LimitExceeded);
        let rows = e.store.records(&result.session_id).unwrap();
        let responding_child = rows
            .iter()
            .find_map(|r| match r {
                Record::ChildModelResponse { session_id, .. } => Some(session_id),
                _ => None,
            })
            .unwrap();
        let workers: Vec<_> = rows
            .iter()
            .filter_map(|r| match r {
                Record::ChildStarted {
                    child_session,
                    home,
                    child_agent,
                    role,
                    ..
                } => Some((child_session, home, child_agent, role.as_deref())),
                _ => None,
            })
            .collect();
        assert_eq!(
            workers.len(),
            2,
            "both worker roles started; no reviewer started"
        );
        assert!(workers
            .iter()
            .all(|(_, _, _, role)| matches!(role, Some("worker_1" | "worker_2"))));
        let (sid, home, agent, _) = workers
            .into_iter()
            .find(|w| w.0 != responding_child)
            .unwrap();
        let denied =
            soulsteads_harness::journal::SessionStore::new(std::path::Path::new(home), agent)
                .records(sid)
                .unwrap();
        assert!(denied.iter().any(
            |r| matches!(r, Record::RunFinished { status, reason: Some(why), .. }
            if status == "limit_exceeded" && why.contains(reason))
        ));
        assert!(!rows.iter().any(
            |r| matches!(r, Record::ProviderDispatch { session_id, .. } if session_id == sid)
        ));
        assert!(rows.iter().any(|r| matches!(r, Record::DelegationCharge { session_id, resource, .. } if session_id == sid && resource == "request")), "waiting reservations remain charged");
        let fresh = s.engine().0;
        let continued = fresh
            .run(request(Some(&result.session_id)), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(continued.status, RunStatus::LimitExceeded);
        assert_eq!(srv.requests.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn checker_usage_is_visible_to_the_next_shared_worker_admission() {
    let d = tempfile::tempdir().unwrap();
    let mut first: Value = serde_json::from_str(&calls_body(&[(
        "w",
        "write_file",
        r#"{"path":"result.txt","content":"evidence"}"#,
    )]))
    .unwrap();
    first["usage"] = json!({"prompt_tokens":1,"completion_tokens":1});
    let mut checker: Value = serde_json::from_str(&text_body(
        r#"{"decision":"continue","reason":"one step remains","unmet_criteria":["read result.txt"],"next_action":"read result.txt"}"#,
    )).unwrap();
    checker["usage"] = json!({"prompt_tokens":5,"completion_tokens":2});
    let srv = start(vec![
        ok(first.to_string()),
        ok(text_body("done")),
        ok(checker.to_string()),
    ])
    .await;
    let pol = format!(
        "{}\n[hooks.before_stop]\nenabled = true\nprompt = \"Check the evidence.\"\n",
        policy(d.path(), 8, 12)
    );
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["delegate", "write_file"];
    s.limits = "max_session_tokens = 10";
    s.extra_toml = &pol;
    let (e, _) = s.engine();
    let o = e
        .run(request(None), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(o.status, RunStatus::LimitExceeded, "{o:?}");
    assert_eq!(o.reason.as_deref(), Some("max_session_tokens"));
    assert_eq!(srv.requests.lock().unwrap().len(), 3);
    let rows = e.store.records(&o.session_id).unwrap();
    let usage = soulsteads_harness::usage::SessionUsage::from_records(&rows);
    assert_eq!(usage.checker.requests, 1);
    assert_eq!(usage.known_tokens(), 11);
}

#[tokio::test]
async fn group_overlaps_workers_serializes_provider_and_reviews_exact_snapshots() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(group_steps()).await;
    let pol = group_policy(d.path(), 7, 12);
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["delegate_group", "write_file"];
    s.limits = "tool_output_max_bytes = 32768";
    s.extra_toml = &pol;
    let (e, _) = s.engine();
    let o = e
        .run(request(None), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    let r = e.store.records(&o.session_id).unwrap();
    let starts: Vec<_> = r
        .iter()
        .enumerate()
        .filter_map(|(i, r)| match r {
            Record::ChildStarted {
                role,
                child_session,
                home,
                child_agent,
                ..
            } => Some((i, role, child_session, home, child_agent)),
            _ => None,
        })
        .collect();
    assert_eq!(starts.len(), 3);
    assert_eq!(starts[0].1.as_deref(), Some("worker_1"));
    assert_eq!(starts[1].1.as_deref(), Some("worker_2"));
    assert_eq!(starts[2].1.as_deref(), Some("reviewer"));
    let finishes: Vec<_> = r
        .iter()
        .enumerate()
        .filter_map(|(i, r)| match r {
            Record::ChildFinished { result, .. } => Some((i, result)),
            _ => None,
        })
        .collect();
    assert!(
        starts[1].0 < finishes[0].0,
        "independent lifecycles overlap"
    );
    assert!(
        starts[2].0 > finishes[1].0,
        "review only after both workers joined"
    );
    let snapshots = r
        .iter()
        .find_map(|r| match r {
            Record::GroupState {
                status, details, ..
            } if status == "workers_joined" => Some(details),
            _ => None,
        })
        .unwrap();
    for w in snapshots["workers"].as_array().unwrap() {
        let a = &w["artifacts"][0];
        let bytes = std::fs::read(
            std::path::Path::new(w["workspace"].as_str().unwrap()).join("result.txt"),
        )
        .unwrap();
        assert_eq!(a["content"], std::str::from_utf8(&bytes).unwrap());
        assert_eq!(
            a["sha256"],
            soulsteads_harness::instructions::sha256_hex(&bytes)
        );
    }
    let reqs: Vec<Value> = srv
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| serde_json::from_str(r).unwrap())
        .collect();
    assert_eq!(reqs.len(), 7);
    let review = &reqs[5];
    assert!(review
        .get("tools")
        .is_none_or(|v| v.as_array().is_some_and(|a| a.is_empty())));
    let text = review["messages"].to_string();
    for w in snapshots["workers"].as_array().unwrap() {
        assert!(text.contains(w["artifacts"][0]["sha256"].as_str().unwrap()));
    }
    let mut active = 0;
    for r in &r {
        if let Record::ProviderDispatch { status, .. } = r {
            if status == "started" {
                active += 1;
                assert_eq!(active, 1);
            } else {
                active -= 1;
                assert_eq!(active, 0);
            }
        }
    }
    assert_eq!(active, 0);
    let reviewer = &starts[2];
    let cr = soulsteads_harness::journal::SessionStore::new(
        std::path::Path::new(reviewer.3),
        reviewer.4,
    )
    .records(reviewer.2)
    .unwrap();
    assert!(!cr.iter().any(|r| matches!(r, Record::ToolAttempt { .. })));
    let fresh = s.engine().0;
    let before = srv.requests.lock().unwrap().len();
    let resumed = fresh
        .run(request(Some(&o.session_id)), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(resumed.status, RunStatus::LimitExceeded);
    assert_eq!(srv.requests.lock().unwrap().len(), before);
}

#[tokio::test]
async fn group_cancel_and_process_loss_keep_charges_and_never_relaunch() {
    for abort in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let mut steps = group_steps();
        steps[1].delay_ms = 3000;
        let srv = start(steps).await;
        let pol = group_policy(d.path(), 8, 12);
        let mut s = Setup::new(d.path(), &srv.url);
        s.tools = &["delegate_group", "write_file"];
        s.limits = "tool_output_max_bytes = 32768";
        s.extra_toml = &pol;
        let (e, _) = s.engine();
        let cancel = CancellationToken::new();
        let c = cancel.clone();
        let task = tokio::spawn(async move { e.run(request(None), c).await });
        while srv.requests.lock().unwrap().len() < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        if abort {
            task.abort();
            let _ = task.await;
        } else {
            cancel.cancel();
            assert_eq!(task.await.unwrap().unwrap().status, RunStatus::Cancelled);
        }
        let fresh = s.engine().0;
        let sid = fresh.store.list().unwrap().pop().unwrap();
        let r = fresh.store.records(&sid).unwrap();
        assert_eq!(
            r.iter()
                .filter(|r| matches!(r, Record::ChildStarted { .. }))
                .count(),
            2
        );
        assert_eq!(
            r.iter()
                .filter(
                    |r| matches!(r,Record::DelegationCharge{resource,..} if resource=="request")
                )
                .count(),
            3,
            "waiting requests remain reserved/charged"
        );
        assert_eq!(
            srv.requests.lock().unwrap().len(),
            2,
            "waiting child must not dispatch on cancellation"
        );
        if abort {
            for _ in 0..2 {
                assert!(matches!(
                    fresh
                        .run(request(Some(&sid)), CancellationToken::new())
                        .await,
                    Err(soulsteads_harness::error::HarnessError::InterruptedEffect(
                        _
                    ))
                ));
            }
            assert_eq!(srv.requests.lock().unwrap().len(), 2);
        } else {
            assert!(r
                .iter()
                .any(|r| matches!(r,Record::GroupState{status,..} if status=="partial")));
        }
    }
}

#[tokio::test]
async fn group_request_tool_exhaustion_and_missing_artifacts_skip_review() {
    for (requests, tools) in [(3, 12), (8, 2)] {
        let d = tempfile::tempdir().unwrap();
        let srv = start(group_steps()).await;
        let pol = group_policy(d.path(), requests, tools);
        let mut s = Setup::new(d.path(), &srv.url);
        s.tools = &["delegate_group", "write_file"];
        s.limits = "tool_output_max_bytes = 32768";
        s.extra_toml = &pol;
        let (e, _) = s.engine();
        let o = e
            .run(request(None), CancellationToken::new())
            .await
            .unwrap();
        let r = e.store.records(&o.session_id).unwrap();
        assert_eq!(
            r.iter()
                .filter(|r| matches!(r, Record::ChildStarted { .. }))
                .count(),
            2
        );
        for (resource, cap) in [("request", requests), ("tool", tools)] {
            let ordinals: Vec<_> = r
                .iter()
                .filter_map(|r| match r {
                    Record::DelegationCharge {
                        resource: r,
                        ordinal,
                        ..
                    } if r == resource => Some(*ordinal),
                    _ => None,
                })
                .collect();
            assert!(ordinals.len() <= cap as usize);
            assert_eq!(ordinals, (1..=ordinals.len() as u32).collect::<Vec<_>>());
        }
        assert!(r.iter().any(|r|matches!(r,Record::GroupState{status,details,..} if status=="partial" && details["reviewer"]["child_status"]=="not_started")));
    }
}

#[test]
fn group_policy_and_argument_expansion_denied_before_dispatch() {
    use soulsteads_harness::tools::Tool;
    let tool = soulsteads_harness::engine::delegation::DelegateGroupTool;
    for v in [
        json!({"tasks":["a","b"],"tools":["write_file"]}),
        json!({"tasks":["a"]}),
        json!({"tasks":["a","b"],"model":"other"}),
    ] {
        assert!(tool.precheck(&v).is_err());
    }
    let d = tempfile::tempdir().unwrap();
    let pol = group_policy(d.path(), 8, 12);
    let mut s = Setup::new(d.path(), "http://127.0.0.1:1/v1");
    s.tools = &["delegate_group", "write_file"];
    s.limits = "tool_output_max_bytes = 32768";
    s.extra_toml = &pol;
    for (a, b) in [
        ("max_active_children = 2", "max_active_children = 3"),
        ("max_starts = 3", "max_starts = 4"),
        ("provider_concurrency = 1", "provider_concurrency = 2"),
        ("tools = [\"write_file\"]", "tools = [\"delegate_group\"]"),
        (
            "artifacts = [\"result.txt\"]",
            "artifacts = [\"../escape\"]",
        ),
    ] {
        let c: soulsteads_harness::config::Config =
            toml::from_str(&s.toml().replace(a, b)).unwrap();
        assert!(c.validate().is_err());
    }
}

#[tokio::test]
async fn distinct_reviewer_denied_writes_and_nesting_and_second_group_denied() {
    let d = tempfile::tempdir().unwrap();
    let mut steps = group_steps();
    steps[5] = ok(calls_body(&[
        ("rw", "write_file", r#"{"path":"forbidden","content":"x"}"#),
        ("nest", "delegate_group", r#"{"tasks":["a","b"]}"#),
    ]));
    steps[6] = ok(text_body("review after denied attempts"));
    steps.push(ok(calls_body(&[(
        "again",
        "delegate_group",
        r#"{"tasks":["a","b"]}"#,
    )])));
    steps.push(ok(text_body("done")));
    let srv = start(steps).await;
    let pol = group_policy(d.path(), 9, 12);
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["delegate_group", "write_file"];
    s.limits = "tool_output_max_bytes = 32768";
    s.extra_toml = &pol;
    let (e, _) = s.engine();
    let o = e
        .run(request(None), CancellationToken::new())
        .await
        .unwrap();
    let r = e.store.records(&o.session_id).unwrap();
    assert_eq!(
        r.iter()
            .filter(|r| matches!(r, Record::ChildStarted { .. }))
            .count(),
        3
    );
    assert!(r
        .iter()
        .any(|r| matches!(r,Record::ToolResult{status,..} if status=="denied")));
    let review = r
        .iter()
        .find_map(|r| match r {
            Record::ChildFinished { result, .. } if result["role"] == "reviewer" => Some(result),
            _ => None,
        })
        .unwrap();
    let bytes = std::fs::read_to_string(review["journal"].as_str().unwrap()).unwrap();
    let cr: Vec<Value> = bytes
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        cr.iter()
            .filter(|r| r["kind"] == "tool_result" && r["status"] == "denied")
            .count(),
        2
    );
    assert!(!std::path::Path::new(review["workspace"].as_str().unwrap())
        .join("forbidden")
        .exists());
}

#[tokio::test]
async fn model_opt_in_child_checkpoint_consumes_the_held_shared_budget_before_next_request() {
    for ceiling in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let usage = |source: String, prompt: u64, completion: u64| {
            let mut response: Value = serde_json::from_str(&source).unwrap();
            response["usage"] = json!({"prompt_tokens":prompt,"completion_tokens":completion});
            ok(response.to_string())
        };
        let mut replies = vec![usage(steps()[0].body.clone(), 1, 1)];
        for i in 0..4 {
            let id = format!("write{i}");
            let args = json!({"path":"result.txt","content":format!("write{i} {}", "fixture ".repeat(250))});
            replies.push(usage(
                calls_body(&[(&id, "write_file", &args.to_string())]),
                1,
                1,
            ));
        }
        replies.push(usage(
            text_body("Verified child checkpoint: wrote the fixture."),
            85,
            5,
        ));
        replies.push(usage(text_body("Child done"), 1, 1));
        replies.push(usage(text_body("Parent done"), 1, 1));
        let srv = start(replies).await;
        let pol =
            policy(d.path(), 8, 12).replace("max_output_tokens = 1024", "max_output_tokens = 256");
        let mut s = Setup::new(d.path(), &srv.url);
        s.tools = &["delegate", "write_file"];
        s.limits = if ceiling {
            "max_turns = 10\nmax_session_tokens = 50\n[limits.model_context]\nmodel = 'fake-model'\nwindow_tokens = 6500\nreserve_output_tokens = 1024"
        } else {
            "max_turns = 10\n[limits.model_context]\nmodel = 'fake-model'\nwindow_tokens = 6500\nreserve_output_tokens = 1024"
        };
        s.extra_toml = &pol;

        let (e, _) = s.engine();
        let out = e
            .run(request(None), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            out.status,
            if ceiling {
                RunStatus::LimitExceeded
            } else {
                RunStatus::Completed
            }
        );
        let rows = e.store.records(&out.session_id).unwrap();
        let (child_home, child_agent, child_id) = rows
            .iter()
            .find_map(|r| match r {
                Record::ChildStarted {
                    home,
                    child_agent,
                    child_session,
                    ..
                } => Some((home, child_agent, child_session)),
                _ => None,
            })
            .unwrap();
        let children =
            soulsteads_harness::journal::SessionStore::new(child_home.as_ref(), child_agent)
                .records(child_id)
                .unwrap();
        let key = children
            .iter()
            .find_map(|r| match r {
                Record::CompactionStarted { request } => Some(request.id.as_str()),
                _ => None,
            })
            .expect("child checkpoint");
        let (run_id, model_ordinal) = rows
            .iter()
            .find_map(|r| match r {
                Record::DelegationCheckpointUsage {
                    checkpoint_id,
                    session_id,
                    run_id,
                    ordinal,
                    finished: false,
                    ..
                } if checkpoint_id == key && session_id == child_id => Some((run_id, ordinal)),
                _ => None,
            })
            .expect("root shared intent");
        assert!(rows.iter().any(|r| matches!(r,
            Record::DelegationCheckpointUsage { checkpoint_id, session_id, run_id: run, ordinal, finished: true, prompt_tokens: Some(85), completion_tokens: Some(5) }
                if checkpoint_id == key && session_id == child_id && run == run_id && ordinal == model_ordinal
        )));
        for status in ["started", "returned"] {
            assert!(rows.iter().any(|r| matches!(r,
                Record::ProviderDispatch { session_id, run_id: run, ordinal, status: stage }
                    if session_id == child_id && run == run_id && ordinal == model_ordinal && stage == status
            )));
        }
        assert!(children.iter().any(|r| matches!(r, Record::CompactionFinished { result } if result.id == key && result.status == "completed")));
        assert_eq!(
            children
                .iter()
                .filter(|r| matches!(r, Record::ToolAttempt { name, .. } if name == "write_file"))
                .count(),
            4
        );
        assert_eq!(rows.iter().filter(|r| matches!(r, Record::DelegationCharge { resource, .. } if resource == "request")).count(), if ceiling {6} else {8});
        let usage = soulsteads_harness::usage::SessionUsage::from_records(&rows);
        assert_eq!(usage.compaction.requests, 1);
        assert_eq!(usage.compaction.prompt_tokens, 85);
        assert_eq!(usage.compaction.completion_tokens, 5);
        assert_eq!(usage.compaction.unknown_requests, 0);
        let (fresh, _) = s.engine();
        assert_eq!(
            fresh
                .run(request(Some(&out.session_id)), CancellationToken::new())
                .await
                .unwrap()
                .status,
            RunStatus::LimitExceeded
        );
        let wire = srv.requests.lock().unwrap();
        assert_eq!(wire.len(), if ceiling { 6 } else { 8 });
        let checkpoint: Value = serde_json::from_str(&wire[5]).unwrap();
        assert!(checkpoint.get("tools").is_none());
        assert_eq!(checkpoint["max_tokens"], 256);
        assert!(wire[5].contains("Write a work handoff"));
        if !ceiling {
            assert!(wire[6].contains("Verified child checkpoint"));
            assert!(
                !wire[7].contains("Verified child checkpoint"),
                "child summary stays in child history"
            );
        }
    }
}

#[test]
fn unfinished_shared_checkpoint_keeps_token_usage_unknown_after_restart() {
    let receipt = |finished, prompt_tokens, completion_tokens| Record::DelegationCheckpointUsage {
        checkpoint_id: "disposable-id".into(),
        session_id: "fixture-session".into(),
        run_id: "fixture-run".into(),
        ordinal: 2,
        finished,
        prompt_tokens,
        completion_tokens,
    };
    let started = receipt(false, None, None);
    let unresolved =
        soulsteads_harness::usage::SessionUsage::from_records(std::slice::from_ref(&started));
    assert_eq!(unresolved.compaction.requests, 1);
    assert_eq!(
        unresolved.compaction_coverage.reservations_without_result,
        1
    );
    assert!(matches!(
        soulsteads_harness::usage::ceiling(100, &unresolved),
        Some(soulsteads_harness::usage::Ceiling::Unverifiable {
            unknown_requests: 1
        })
    ));
    let finish = receipt(true, Some(80), Some(20));
    let local = Record::CompactionFinished {
        result: soulsteads_harness::journal::compaction::Completion {
            id: "disposable-id".into(),
            status: "completed".into(),
            summary: Some("summary".into()),
            summary_sha256: None,
            prompt_tokens: Some(80),
            completion_tokens: Some(20),
            served_model: None,
            diagnostic: None,
        },
    };
    let resolved = soulsteads_harness::usage::SessionUsage::from_records(&[started, finish, local]);
    assert_eq!(resolved.compaction.requests, 1);
    assert_eq!(resolved.known_tokens(), 100);
    assert_eq!(resolved.unknown_requests(), 0);
}

const AUDIT_ROLE: &str = r#"
[delegation.roles.audit]
instructions = "Inspect the disposable child workspace."
tools = ["list_dir"]
"#;

#[tokio::test]
async fn named_delegate_narrows_tools_and_shares_the_lifetime_reservation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let server = start(vec![
        ok(calls_body(&[
            (
                "bad",
                "delegate",
                r#"{"task":"no dispatch","role":"missing"}"#,
            ),
            (
                "good",
                "delegate",
                r#"{"task":"inspect files","role":"audit"}"#,
            ),
        ])),
        ok(calls_body(&[
            (
                "denied",
                "write_file",
                r#"{"path":"escape.txt","content":"denied"}"#,
            ),
            ("read", "list_dir", r#"{"path":"."}"#),
        ])),
        ok(text_body("child fixture result")),
        ok(text_body("parent fixture result")),
        ok(calls_body(&[(
            "again",
            "delegate",
            r#"{"task":"repeat","role":"audit"}"#,
        )])),
        ok(text_body("parent resumed")),
    ])
    .await;
    let policy = policy(root, 6, 12).replace(
        r#"tools = ["write_file"]"#,
        r#"tools = ["write_file", "list_dir"]"#,
    ) + AUDIT_ROLE;
    let mut setup = Setup::new(root, &server.url);
    setup.tools = &["delegate", "write_file", "list_dir"];
    setup.extra_toml = &policy;
    let (engine, sink) = setup.engine();
    let first = engine
        .run(request(None), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(first.status, RunStatus::Completed);
    let second = engine
        .run(request(Some(&first.session_id)), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(second.status, RunStatus::Completed);
    let records = engine.store.records(&first.session_id).unwrap();
    let starts: Vec<_> = records
        .iter()
        .filter_map(|record| match record {
            Record::ChildStarted {
                role, workspace, ..
            } => Some((role.as_deref(), workspace)),
            _ => None,
        })
        .collect();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].0, Some("audit"));
    assert!(!std::path::Path::new(starts[0].1)
        .join("escape.txt")
        .exists());
    let observed = soulsteads_harness::journal::children::inspect(
        &engine.store,
        &first.session_id,
        engine.delegation.as_ref().unwrap(),
        None,
        None,
        false,
        8192,
        None,
    )
    .unwrap();
    assert_eq!(observed["children"][0]["role"], "audit");
    assert_eq!(observed["children"][0]["status"], "completed");
    let report = common::agent_report(root, &first.session_id);
    let child = &report["entries"][0];
    assert_eq!(child["kind"], "child", "{report}");
    assert_eq!(child["role"], "audit");
    assert_eq!(child["status"], "completed");
    assert_eq!(
        child["child_session"],
        observed["children"][0]["child_session"]
    );
    let mut changed = engine.delegation.as_ref().unwrap().clone();
    changed
        .roles
        .get_mut("audit")
        .unwrap()
        .tools
        .push("write_file".into());
    assert!(soulsteads_harness::journal::children::inspect(
        &engine.store,
        &first.session_id,
        &changed,
        None,
        None,
        false,
        8192,
        None,
    )
    .is_err());
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 6);
    let initial: Value = serde_json::from_str(&requests[0]).unwrap();
    let delegate = initial["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["function"]["name"] == "delegate")
        .unwrap();
    assert_eq!(
        delegate["function"]["parameters"]["properties"]["role"]["enum"],
        json!(["audit"])
    );
    let child: Value = serde_json::from_str(&requests[1]).unwrap();
    let child_tools: Vec<_> = child["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(child_tools, ["list_dir"]);
    assert_eq!(child["model"], initial["model"]);
    assert!(requests[1].contains("Inspect the disposable child workspace."));
    assert!(requests[2].contains("write_file"));
    assert!(requests[3].contains("child role is not configured"));
    assert!(requests[5].contains("never automatically relaunched"));
    let parent_events = sink.0.lock().unwrap();
    assert!(!parent_events.iter().any(|envelope| matches!(
        &envelope.event,
        soulsteads_harness::events::Event::AssistantMessage { content: Some(text) }
            if text == "child fixture result"
    )));
}

#[test]
fn named_role_policy_rejects_expansion_duplicates_and_reserved_names() {
    for role in [
        AUDIT_ROLE.replace("list_dir", "write_file"),
        AUDIT_ROLE.replace("list_dir", "list_dir\", \"list_dir"),
        AUDIT_ROLE.replace(".audit]", ".reviewer]"),
        AUDIT_ROLE.replace(".audit]", ".unsafe_role]"),
        format!("{AUDIT_ROLE}\nroute = 'injected'"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let policy = policy(dir.path(), 6, 12)
            .replace(r#"tools = ["write_file"]"#, r#"tools = ["list_dir"]"#)
            + &role;
        let mut setup = Setup::new(dir.path(), "http://127.0.0.1:1/v1");
        setup.tools = &["delegate", "write_file", "list_dir"];
        setup.extra_toml = &policy;
        std::fs::write(dir.path().join("tester.toml"), setup.toml()).unwrap();
        assert!(
            soulsteads_harness::config::Config::load(&dir.path().join("tester.toml")).is_err(),
            "{role}"
        );
    }
}
