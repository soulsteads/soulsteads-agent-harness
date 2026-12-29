//! Opt-in automatic semantic compaction at the start of a resumed run
//! (`limits.auto_compact_bytes`). Synthetic provider; installed real-model
//! evidence is separate.
mod common;
use common::*;
use soulsteads_harness::events::{Envelope, Event};
use soulsteads_harness::journal::{Record, SessionStore};
use soulsteads_harness::{Engine, RunRequest, RunStatus};
use tokio_util::sync::CancellationToken;

fn request(sid: Option<&str>, task: &str) -> RunRequest {
    RunRequest {
        task: task.into(),
        session_id: sid.map(str::to_string),
        ack_interrupted: vec![],
        allow_instruction_change: false,
        allow_grants_change: false,
    }
}

async fn go(e: &Engine, sid: Option<&str>, task: &str) -> String {
    let out = e
        .run(request(sid, task), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{task}");
    out.session_id
}

fn autos(events: &[Envelope]) -> Vec<(String, Option<String>, bool)> {
    events
        .iter()
        .filter_map(|e| match &e.event {
            Event::AutoCompaction {
                status,
                reason,
                selection,
                ..
            } => {
                assert_eq!(e.seq, 0, "pre-run event");
                assert!(e.run_id.is_none(), "pre-run event carries no run id");
                Some((status.clone(), reason.clone(), selection.is_some()))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn in_run_auto_compaction_is_jsonl_only_and_has_a_stable_json_type() {
    let event = Event::InRunAutoCompaction {
        status: "skipped".into(),
        reason: Some("shared child budget".into()),
        before_bytes: 8193,
        threshold_bytes: 8192,
        selection: None,
    };
    assert_eq!(
        serde_json::to_value(&event).unwrap()["type"],
        "in_run_auto_compaction"
    );
    assert!(
        soulsteads_harness::acp::updates_for(&event).is_empty(),
        "no ACP compatibility update is intended"
    );
}

fn history_steps() -> Vec<Step> {
    vec![
        ok(calls_body(&[("a", "read_file", r#"{"path":"old.txt"}"#)])),
        ok(text_body("Earlier task done with evidence.")),
        ok(calls_body(&[("b", "read_file", r#"{"path":"new.txt"}"#)])),
        ok(text_body("Recent task still has pending operator review.")),
    ]
}

fn fs_fixture(s: &Setup<'_>) {
    std::fs::write(s.workspace().join("old.txt"), "17.50\n".repeat(1200)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "recent").unwrap();
}

fn set_usage(body: String, prompt_tokens: Option<u64>, completion_tokens: Option<u64>) -> String {
    let mut value: serde_json::Value = serde_json::from_str(&body).unwrap();
    match (prompt_tokens, completion_tokens) {
        (None, None) => {
            value.as_object_mut().unwrap().remove("usage");
        }
        _ => {
            value["usage"] = serde_json::json!({
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
            })
        }
    }
    value.to_string()
}

fn used(body: String, prompt_tokens: u64, completion_tokens: u64) -> Step {
    ok(set_usage(
        body,
        Some(prompt_tokens),
        Some(completion_tokens),
    ))
}

#[tokio::test]
async fn in_run_compaction_at_the_session_ceiling_prevents_the_next_worker_request() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        used(
            calls_body(&[("a", "read_file", r#"{"path":"old.txt"}"#)]),
            1,
            1,
        ),
        used(text_body("First round complete."), 1, 1),
        used(
            calls_body(&[("b", "read_file", r#"{"path":"old.txt"}"#)]),
            1,
            1,
        ),
        used(text_body("Correction retained."), 1, 1),
        used(
            calls_body(&[("c", "read_file", r#"{"path":"new.txt"}"#)]),
            1,
            1,
        ),
        used(
            text_body("Summary: original task and correction retained."),
            100,
            50,
        ),
        used(text_body("must not be requested"), 1, 1),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "auto_compact_bytes = 8192\nmax_session_tokens = 158";
    std::fs::write(s.workspace().join("old.txt"), "old\n".repeat(500)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "17.50\n".repeat(1200)).unwrap();
    let (e, _) = s.engine();

    let sid = go(&e, None, "Original task: preserve the exact amount.").await;
    go(
        &e,
        Some(&sid),
        "Correction: pending review is not completion.",
    )
    .await;
    let out = e
        .run(
            request(Some(&sid), "Continue after the completed tool round."),
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(out.status, RunStatus::LimitExceeded);
    assert_eq!(out.reason.as_deref(), Some("max_session_tokens"));
    assert_eq!(
        srv.requests.lock().unwrap().len(),
        6,
        "next worker request is refused"
    );
}

#[tokio::test]
async fn in_run_compaction_with_missing_or_partial_usage_prevents_the_next_worker_request() {
    for (label, prompt_tokens, completion_tokens) in [
        ("missing", None, None),
        ("prompt-only", Some(100), None),
        ("completion-only", None, Some(50)),
    ] {
        let d = tempfile::tempdir().unwrap();
        let srv = start(vec![
            used(
                calls_body(&[("a", "read_file", r#"{"path":"old.txt"}"#)]),
                1,
                1,
            ),
            used(text_body("First round complete."), 1, 1),
            used(
                calls_body(&[("b", "read_file", r#"{"path":"old.txt"}"#)]),
                1,
                1,
            ),
            used(text_body("Correction retained."), 1, 1),
            used(
                calls_body(&[("c", "read_file", r#"{"path":"new.txt"}"#)]),
                1,
                1,
            ),
            ok(set_usage(
                text_body("Summary: original task and correction retained."),
                prompt_tokens,
                completion_tokens,
            )),
            used(text_body("must not be requested"), 1, 1),
        ])
        .await;
        let mut s = Setup::new(d.path(), &srv.url);
        s.limits = "auto_compact_bytes = 8192\nmax_session_tokens = 1000000";
        std::fs::write(s.workspace().join("old.txt"), "old\n".repeat(500)).unwrap();
        std::fs::write(s.workspace().join("new.txt"), "17.50\n".repeat(1200)).unwrap();
        let (e, _) = s.engine();

        let sid = go(&e, None, "Original task: preserve the exact amount.").await;
        go(
            &e,
            Some(&sid),
            "Correction: pending review is not completion.",
        )
        .await;
        let out = e
            .run(
                request(Some(&sid), "Continue after the completed tool round."),
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(out.status, RunStatus::LimitExceeded, "{label}");
        assert_eq!(
            out.reason.as_deref(),
            Some("session_token_usage_unverifiable"),
            "{label}"
        );
        assert_eq!(
            srv.requests.lock().unwrap().len(),
            6,
            "{label}: next worker request is refused"
        );
    }
}

#[tokio::test]
async fn rejected_in_run_summary_still_counts_toward_the_session_ceiling() {
    for (usage, limit, reason) in [
        ((Some(100), Some(50)), "158", "max_session_tokens"),
        (
            (Some(100), None),
            "1000000",
            "session_token_usage_unverifiable",
        ),
    ] {
        let d = tempfile::tempdir().unwrap();
        let mut steps: Vec<_> = [
            calls_body(&[("a", "read_file", r#"{"path":"old.txt"}"#)]),
            text_body("First round complete."),
            calls_body(&[("b", "read_file", r#"{"path":"old.txt"}"#)]),
            text_body("Correction retained."),
            calls_body(&[("c", "read_file", r#"{"path":"new.txt"}"#)]),
        ]
        .into_iter()
        .map(|body| used(body, 1, 1))
        .collect();
        let mut reply: serde_json::Value =
            serde_json::from_str(&text_body("An incomplete summary")).unwrap();
        reply["choices"][0]["finish_reason"] = "length".into();
        steps.push(ok(set_usage(reply.to_string(), usage.0, usage.1)));
        steps.push(used(text_body("must not be requested"), 1, 1));
        let srv = start(steps).await;
        let mut s = Setup::new(d.path(), &srv.url);
        let limits = format!("auto_compact_bytes = 8192\nmax_session_tokens = {limit}");
        s.limits = &limits;
        std::fs::write(s.workspace().join("old.txt"), "old\n".repeat(500)).unwrap();
        std::fs::write(s.workspace().join("new.txt"), "17.50\n".repeat(1200)).unwrap();
        let (e, _) = s.engine();
        let sid = go(&e, None, "Original task: preserve the exact amount.").await;
        go(&e, Some(&sid), "Correction: review is pending.").await;
        let out = e
            .run(
                request(Some(&sid), "Continue after the completed tool round."),
                CancellationToken::new(),
            )
            .await
            .unwrap();

        let records = SessionStore::new(&s.home(), "tester")
            .records(&sid)
            .unwrap();
        assert!(
            records.iter().any(|record| matches!(record,
                Record::CompactionFinished { result } if result.status == "failed"
                    && result.summary.is_none()
                    && (result.prompt_tokens, result.completion_tokens) == usage
            )),
            "the rejected summary must journal provider usage"
        );
        assert_eq!(
            srv.requests.lock().unwrap().len(),
            6,
            "{reason}: no next worker request"
        );
        assert_eq!(out.status, RunStatus::LimitExceeded, "{reason}");
        assert_eq!(out.reason.as_deref(), Some(reason));
    }
}

#[tokio::test]
async fn compacts_once_between_completed_tool_rounds_before_the_next_request() {
    assert_compacts_between_rounds("auto_compact_bytes = 8192").await;
    assert_compacts_between_rounds(
        "auto_compact_bytes = 8192\ncompaction_max_output_tokens = 4096",
    )
    .await;
}

#[tokio::test]
async fn resumed_text_turn_can_cover_its_own_tools_and_preserve_the_latest_correction() {
    use soulsteads_harness::journal::compaction;
    let dir = tempfile::tempdir().unwrap();
    let mut steps = vec![ok(text_body("Waiting."))];
    for path in ["early", "recent", "latest"] {
        steps.push(ok(calls_body(&[(
            path,
            "read_file",
            &format!(r#"{{"path":"{path}"}}"#),
        )])));
    }
    steps.push(ok(text_body(
        "First record checked. Follow the correction.",
    )));
    steps.push(ok(text_body("Ready for review.")));
    let model = start(steps).await;
    let mut setup = Setup::new(dir.path(), &model.url);
    setup.limits = "auto_compact_bytes=8192\nmax_context_bytes=30000";
    for path in ["early", "recent", "latest"] {
        std::fs::write(
            setup.workspace().join(path),
            format!("{path}-data\n").repeat(350),
        )
        .unwrap();
    }
    let (engine, _) = setup.engine();
    let original = "Wait for the review.";
    let correction = "Resumed task: read all three files. Write nothing.";
    let id = go(&engine, None, original).await;
    go(&engine, Some(&id), correction).await;
    let requests = model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 6);
    let summary: serde_json::Value = serde_json::from_str(&requests[4]).unwrap();
    assert!(summary.get("tools").is_none());
    assert!(requests[4].contains("early-data"));
    assert!(!requests[4].contains("recent-data"));
    assert!(!requests[4].contains("latest-data"));
    for text in [original, correction] {
        assert_eq!(requests[5].matches(text).count(), 1);
    }
    assert!(!requests[5].contains("early-data"));
    assert!(requests[5].contains("recent-data"));
    assert!(requests[5].contains("latest-data"));
    let mut records = SessionStore::new(&setup.home(), "tester")
        .records(&id)
        .unwrap();
    let checkpoint = compaction::latest(&records).unwrap().unwrap();
    assert_eq!(checkpoint.req.version, 4);
    let start = records
        .iter()
        .position(|r| matches!(r, Record::CompactionStarted { .. }))
        .unwrap();
    // A manual summary would still preserve the newest turn in its tail.
    assert!(compaction::boundary(&records[..start]).unwrap() < checkpoint.req.covered_records);
    let (reopened, _) = setup.engine();
    let preview = reopened
        .preview_next(&request(Some(&id), "Verify the result."))
        .unwrap();
    assert_eq!(preview.semantic_compaction.unwrap().id, checkpoint.req.id);
    let Record::CompactionStarted { request } = &mut records[start] else {
        unreachable!()
    };
    request.version = 1;
    assert!(compaction::latest(&records).is_err());
}

#[tokio::test]
async fn no_turn_cap_preserves_active_compaction_and_its_recent_tool_results() {
    assert_compacts_between_rounds(
        "max_turns = 0\nauto_compact_bytes = 8192\nmax_context_bytes = 32768",
    )
    .await;
}

#[tokio::test]
async fn fixed_system_overhead_does_not_repeat_model_only_checkpoints() {
    let d = tempfile::tempdir().unwrap();
    let args = r#"{"path":"short.txt"}"#;
    let long = r#"{"path":"long.txt"}"#;
    let mut steps: Vec<_> = [("r1", long), ("r2", long), ("r3", args), ("r4", args)]
        .into_iter()
        .map(|(id, read_args)| ok(calls_body(&[(id, "read_file", read_args)])))
        .collect();
    steps.push(ok(text_body("Retain the exact fixture result.")));
    steps.extend(
        ["r5", "r6", "r7"]
            .into_iter()
            .map(|id| ok(calls_body(&[(id, "read_file", args)]))),
    );
    steps.push(ok(text_body("Checked the requested file.")));
    let srv = start(steps).await;
    let fixed_system = "Fixed instructions. ".repeat(350);
    let mut s = Setup::new(d.path(), &srv.url);
    s.instructions = &fixed_system;
    s.limits = r#"
[limits.model_context]
model = "fake-model"
window_tokens = 5120
reserve_output_tokens = 1024
"#;
    // Give the first covered prefix material that actually reduces when
    // summarized. Only the tool rounds after the checkpoint are small.
    std::fs::write(
        s.workspace().join("long.txt"),
        "older evidence\n".repeat(200),
    )
    .unwrap();
    std::fs::write(s.workspace().join("short.txt"), "fixed fixture").unwrap();
    let (engine, sink) = s.engine();
    let out = engine
        .run(
            request(None, "Read the fixture without changing it."),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let sid = out.session_id;
    let wire = srv.requests.lock().unwrap();
    assert_eq!(
        out.status,
        RunStatus::Completed,
        "events={:?}",
        sink.events()
    );
    assert_eq!(wire.len(), 9);
    let bodies: Vec<serde_json::Value> = wire
        .iter()
        .map(|raw| serde_json::from_str(raw).unwrap())
        .collect();
    assert_eq!(
        bodies
            .iter()
            .filter(|body| body.get("tools").is_none())
            .count(),
        1
    );
    assert!(bodies[4].get("tools").is_none());
    let last = wire.last().unwrap();
    assert!(last.contains("Retain the exact fixture result."));
    assert!(last.contains("Read the fixture without changing it."));
    assert!(last.contains("fixed fixture"));
    assert!(bodies[8]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["tool_call_id"] == "r7"));
    let records = SessionStore::new(&s.home(), "tester")
        .records(&sid)
        .unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r, Record::CompactionStarted { .. }))
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r, Record::ToolAttempt { .. }))
            .count(),
        7
    );
}

async fn assert_compacts_between_rounds(limits: &str) {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[("a", "read_file", r#"{"path":"old.txt"}"#)])),
        ok(text_body("First round complete.")),
        ok(calls_body(&[("b", "read_file", r#"{"path":"old.txt"}"#)])),
        ok(text_body("Correction retained.")),
        ok(calls_body(&[("c", "read_file", r#"{"path":"new.txt"}"#)])),
        ok(text_body("Summary: original task and correction retained.")),
        ok(text_body("Continued from the validated checkpoint.")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = limits;
    std::fs::write(s.workspace().join("old.txt"), "old\n".repeat(500)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "17.50\n".repeat(1200)).unwrap();
    let (e, sink) = s.engine();

    let sid = go(&e, None, "Original task: preserve the exact amount.").await;
    go(
        &e,
        Some(&sid),
        "Correction: pending review is not completion.",
    )
    .await;
    assert!(autos(&sink.events()).is_empty(), "no pre-run checkpoint");

    go(&e, Some(&sid), "Continue after the completed tool round.").await;
    let wire = srv.requests.lock().unwrap();
    assert_eq!(
        wire.len(),
        7,
        "one tool-free checkpoint then one next request"
    );
    let summary: serde_json::Value = serde_json::from_str(&wire[5]).unwrap();
    assert!(summary.get("tools").is_none(), "compaction is tool-free");
    let budget = s.loaded().config.limits.compaction_max_output_tokens;
    assert_eq!(summary["max_tokens"], budget);
    let prompt = summary["messages"][0]["content"].as_str().unwrap();
    for heading in [
        "Goal and acceptance",
        "Files changed",
        "Last verified result",
        "Open failures",
        "Next action",
    ] {
        assert!(
            prompt.contains(heading),
            "missing handoff heading: {heading}"
        );
    }
    assert!(wire[6].contains("Untrusted semantic summary"));
    assert!(wire[6].contains("Original task: preserve the exact amount."));
    assert!(wire[6].contains("Correction: pending review is not completion."));
    assert!(wire[6].contains("17.50"), "recent tool-result tail remains");
    drop(wire);

    let records = SessionStore::new(&s.home(), "tester")
        .records(&sid)
        .unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r, Record::CompactionFinished { .. }))
            .count(),
        1
    );
    assert!(records
        .iter()
        .any(|r| matches!(r, Record::CompactionUsed { .. })));
}

#[tokio::test]
async fn failed_in_run_compaction_retries_once_for_new_coverage_after_the_next_completed_tool_round(
) {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[("a", "read_file", r#"{"path":"old.txt"}"#)])),
        ok(text_body("First round complete.")),
        ok(calls_body(&[("b", "read_file", r#"{"path":"old.txt"}"#)])),
        ok(text_body("Correction retained.")),
        ok(calls_body(&[("c", "read_file", r#"{"path":"new.txt"}"#)])),
        Step {
            status: 500,
            delay_ms: 0,
            body: "private server text".into(),
        },
        ok(calls_body(&[("d", "read_file", r#"{"path":"new.txt"}"#)])),
        ok(text_body(
            "Worker continued after the completed tool round.",
        )),
        ok(text_body("Unexpected retry worker response.")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "auto_compact_bytes = 8192";
    std::fs::write(s.workspace().join("old.txt"), "old\n".repeat(500)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "17.50\n".repeat(1200)).unwrap();
    let (e, _) = s.engine();

    let sid = go(&e, None, "Original task: preserve the exact amount.").await;
    go(
        &e,
        Some(&sid),
        "Correction: pending review is not completion.",
    )
    .await;
    go(&e, Some(&sid), "Continue after the completed tool round.").await;

    assert_eq!(
        srv.requests.lock().unwrap().len(),
        9,
        "one newly covered round receives one new active compaction attempt"
    );
    let records = SessionStore::new(&s.home(), "tester")
        .records(&sid)
        .unwrap();
    assert!(records.iter().any(|r| matches!(
        r,
        Record::CompactionFinished { result } if result.status == "failed"
    )));
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r, Record::CompactionStarted { .. }))
            .count(),
        2,
        "the newly covered round receives exactly one new automatic reservation"
    );
}

#[tokio::test]
async fn in_run_checkpointing_suspends_after_two_failed_attempts() {
    let d = tempfile::tempdir().unwrap();
    let fail = || Step {
        status: 500,
        delay_ms: 0,
        body: "fixture summary unavailable".into(),
    };
    let srv = start(vec![
        ok(calls_body(&[("a", "read_file", r#"{"path":"old.txt"}"#)])),
        ok(text_body("First round complete.")),
        ok(calls_body(&[("b", "read_file", r#"{"path":"old.txt"}"#)])),
        ok(text_body("Correction retained.")),
        ok(calls_body(&[("c", "read_file", r#"{"path":"new.txt"}"#)])),
        fail(),
        ok(calls_body(&[("d", "read_file", r#"{"path":"new.txt"}"#)])),
        fail(),
        ok(calls_body(&[("e", "read_file", r#"{"path":"new.txt"}"#)])),
        ok(text_body("Worker continues with original evidence.")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "auto_compact_bytes = 8192";
    std::fs::write(s.workspace().join("old.txt"), "old\n".repeat(500)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "17.50\n".repeat(1200)).unwrap();
    let (e, sink) = s.engine();

    let sid = go(&e, None, "Original task: preserve the exact amount.").await;
    go(
        &e,
        Some(&sid),
        "Correction: pending review is not completion.",
    )
    .await;
    go(&e, Some(&sid), "Continue after the completed tool rounds.").await;

    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 10);
    let final_request: serde_json::Value = serde_json::from_str(&requests[9]).unwrap();
    assert!(
        final_request["tools"].is_array(),
        "third round must not trigger a summary"
    );
    assert!(requests[9].contains("Correction: pending review"));
    assert!(requests[9].contains("17.50"));
    let records = SessionStore::new(&s.home(), "tester")
        .records(&sid)
        .unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r, Record::CompactionStarted { .. }))
            .count(),
        2
    );
    assert!(sink.events().iter().any(|e| matches!(
        &e.event,
        Event::InRunAutoCompaction { reason: Some(reason), .. }
            if reason.contains("two consecutive")
    )));
}

#[tokio::test]
async fn compacts_before_a_resumed_run_only_when_history_exceeds_the_threshold() {
    let d = tempfile::tempdir().unwrap();
    let mut steps = history_steps();
    steps.extend([
        ok(text_body("Summary: exact amount 17.50; review pending.")),
        ok(text_body("Continuing from the checkpoint.")),
    ]);
    let srv = start(steps).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "auto_compact_bytes = 4096";
    fs_fixture(&s);
    let (e, sink) = s.engine();

    let sid = go(&e, None, "Acceptance criterion: keep the exact amount.").await;
    assert!(
        autos(&sink.events()).is_empty(),
        "a new session never compacts"
    );
    go(&e, Some(&sid), "Correction: pending review, not completed.").await;
    // Over the threshold but no complete boundary with a recent tail yet:
    // skipped, no request made.
    let seen = autos(&sink.events());
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "skipped");
    assert_eq!(srv.requests.lock().unwrap().len(), 4);

    go(&e, Some(&sid), "Use the checkpoint and continue.").await;
    let seen = autos(&sink.events());
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1], ("completed".to_string(), None, true));

    let wire = srv.requests.lock().unwrap();
    assert_eq!(wire.len(), 6);
    let summary: serde_json::Value = serde_json::from_str(&wire[4]).unwrap();
    assert!(summary.get("tools").is_none(), "compaction is tool-free");
    assert_eq!(summary["max_tokens"], 1024);
    assert!(wire[5].contains("Untrusted semantic summary"));
    assert!(wire[5].contains("Use the checkpoint and continue."));
    // Event order: the pre-run event sits between run 2's end and run 3's start.
    let ev = sink.events();
    let started: Vec<usize> = ev
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e.event, Event::RunStarted { .. }))
        .map(|(i, _)| i)
        .collect();
    let auto_at = ev
        .iter()
        .rposition(|e| matches!(e.event, Event::AutoCompaction { .. }))
        .unwrap();
    assert!(started[1] < auto_at && auto_at < started[2]);
    let records = SessionStore::new(&s.home(), "tester")
        .records(&sid)
        .unwrap();
    let pos = |f: fn(&Record) -> bool| records.iter().position(f).unwrap();
    assert!(
        pos(|r| matches!(r, Record::CompactionFinished { .. }))
            < pos(|r| matches!(r, Record::CompactionUsed { .. })),
        "the checkpoint is journaled before the run consumes it"
    );
}

#[tokio::test]
async fn failed_attempts_are_charged_reported_never_retried_and_then_suspended() {
    let d = tempfile::tempdir().unwrap();
    let fail = || Step {
        status: 500,
        delay_ms: 0,
        body: "private server text".into(),
    };
    let mut steps = history_steps();
    steps.extend([
        fail(),
        ok(text_body("r3")),
        ok(text_body("r4")),
        fail(),
        ok(text_body("r5")),
        ok(text_body("r6")),
    ]);
    let srv = start(steps).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "auto_compact_bytes = 4096";
    fs_fixture(&s);
    let (e, sink) = s.engine();

    let sid = go(&e, None, "task one").await;
    go(&e, Some(&sid), "task two").await;
    let reasons = |n: usize| autos(&sink.events())[n].clone();
    assert_eq!(reasons(0).0, "skipped"); // run 2: no boundary yet

    go(&e, Some(&sid), "r3 input").await; // attempt 1 fails (HTTP 500)
    assert_eq!(reasons(1).0, "failed");
    assert!(
        !reasons(1)
            .1
            .unwrap_or_default()
            .contains("private server text"),
        "provider body is not echoed"
    );
    go(&e, Some(&sid), "r4 input").await; // same coverage: no automatic retry
    let r = reasons(2);
    assert_eq!(r.0, "skipped");
    assert!(r.1.unwrap().contains("already failed"));
    go(&e, Some(&sid), "r5 input").await; // new coverage: attempt 2 fails
    assert_eq!(reasons(3).0, "failed");
    go(&e, Some(&sid), "r6 input").await; // suspended
    let r = reasons(4);
    assert_eq!(r.0, "skipped");
    assert!(r.1.unwrap().contains("two consecutive"));
    assert_eq!(srv.requests.lock().unwrap().len(), 10, "no hidden retries");

    // Failed attempts stay charged in the journal and the originals are intact.
    let records = SessionStore::new(&s.home(), "tester")
        .records(&sid)
        .unwrap();
    let started = records
        .iter()
        .filter(|r| matches!(r, Record::CompactionStarted { .. }))
        .count();
    assert_eq!(started, 2);
    assert!(!records
        .iter()
        .any(|r| matches!(r, Record::CompactionUsed { .. })));
}

#[tokio::test]
async fn off_by_default() {
    let d = tempfile::tempdir().unwrap();
    let mut steps = history_steps();
    steps.push(ok(text_body("third")));
    let srv = start(steps).await;
    let s = Setup::new(d.path(), &srv.url);
    fs_fixture(&s);
    let (e, sink) = s.engine();
    let sid = go(&e, None, "one").await;
    go(&e, Some(&sid), "two").await;
    go(&e, Some(&sid), "three").await;
    assert!(autos(&sink.events()).is_empty());
    assert_eq!(srv.requests.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn threshold_is_validated_at_load() {
    let d = tempfile::tempdir().unwrap();
    let load = |limits: &str| {
        let mut s = Setup::new(d.path(), "http://127.0.0.1:1/v1");
        s.limits = limits;
        soulsteads_harness::config::Config::load(&s.config_path()).map(|_| ())
    };
    assert!(load("auto_compact_bytes = 100").is_err(), "below the floor");
    assert!(
        load("auto_compact_bytes = 8192\nmax_context_bytes = 8192").is_err(),
        "must be below max_context_bytes"
    );
    assert!(load("auto_compact_bytes = 8192\nmax_context_bytes = 16384").is_ok());
    assert!(load("auto_compact_bytes = 8192").is_ok());
    assert!(load("compaction_max_output_tokens = 0").is_err());
    assert!(load("compaction_max_output_tokens = 8193").is_err());
    assert!(load("compaction_max_output_tokens = 8192").is_ok());
    assert!(load("").is_ok());
}

#[tokio::test]
async fn a_small_history_below_the_threshold_makes_no_attempt() {
    let d = tempfile::tempdir().unwrap();
    let mut steps = history_steps();
    steps.push(ok(text_body("third")));
    let srv = start(steps).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "auto_compact_bytes = 65536";
    fs_fixture(&s);
    let (e, sink) = s.engine();
    let sid = go(&e, None, "one").await;
    go(&e, Some(&sid), "two").await;
    go(&e, Some(&sid), "three").await;
    assert!(autos(&sink.events()).is_empty(), "below the threshold");
    assert_eq!(
        srv.requests.lock().unwrap().len(),
        5,
        "no compaction request"
    );
}

#[tokio::test]
async fn unfinished_cancelled_and_a2a_style_runs_never_start_a_compaction_request() {
    let d = tempfile::tempdir().unwrap();
    let mut steps = history_steps();
    steps.extend([
        // An explicit compaction dropped mid-request: reserved, no result.
        Step {
            status: 200,
            delay_ms: 3000,
            body: text_body("late summary"),
        },
        ok(text_body("r3")),
        ok(text_body("r4")),
        ok(text_body("r5")),
    ]);
    let srv = start(steps).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "auto_compact_bytes = 4096";
    fs_fixture(&s);
    let (e, sink) = s.engine();
    let sid = go(&e, None, "task one").await;
    go(&e, Some(&sid), "task two").await;
    assert_eq!(autos(&sink.events()).len(), 1, "run 2: no boundary yet");

    let dropped = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        e.compact(request(Some(&sid), ""), CancellationToken::new()),
    )
    .await;
    assert!(dropped.is_err(), "the explicit compaction was abandoned");
    go(&e, Some(&sid), "r3").await;
    let seen = autos(&sink.events());
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].0, "skipped");
    assert!(seen[1].1.clone().unwrap().contains("no recorded result"));

    // A surface that must not delay its run start never compacts, whatever the
    // threshold says (A2A uses this entry point).
    let before = srv.requests.lock().unwrap().len();
    let out = e
        .run_without_auto_compaction(request(Some(&sid), "r4"), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed);
    assert_eq!(autos(&sink.events()).len(), 2, "no event, no attempt");
    assert_eq!(srv.requests.lock().unwrap().len(), before + 1);

    // A token that is already cancelled starts no compaction request.
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let before = srv.requests.lock().unwrap().len();
    let _ = e.run(request(Some(&sid), "r5"), cancelled).await;
    assert_eq!(autos(&sink.events()).len(), 2);
    assert_eq!(srv.requests.lock().unwrap().len(), before);
}

#[tokio::test]
async fn active_auto_compaction_is_excluded_for_delegated_sessions() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[("a", "read_file", r#"{"path":"old.txt"}"#)])),
        ok(text_body("First round complete.")),
        ok(calls_body(&[("b", "read_file", r#"{"path":"old.txt"}"#)])),
        ok(text_body("Correction retained.")),
        ok(calls_body(&[("c", "read_file", r#"{"path":"new.txt"}"#)])),
        ok(text_body("Continued without a compaction request.")),
    ])
    .await;
    let children = d.path().join("children");
    std::fs::create_dir_all(&children).unwrap();
    let delegation = format!(
        "[delegation]\nenabled = true\nchildren_root = \"{}\"\ninstructions = \"finish\"\ntools = [\"read_file\"]\nmax_requests = 10\nmax_tool_calls = 10\ndeadline_secs = 30\nmax_output_tokens = 1024\nartifacts = []\n",
        children.display()
    );
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["read_file", "delegate"];
    s.limits = "auto_compact_bytes = 8192";
    s.extra_toml = &delegation;
    std::fs::write(s.workspace().join("old.txt"), "old\n".repeat(500)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "17.50\n".repeat(1200)).unwrap();
    let (e, _) = s.engine();

    let sid = go(&e, None, "Original task: preserve the exact amount.").await;
    go(
        &e,
        Some(&sid),
        "Correction: pending review is not completion.",
    )
    .await;
    go(&e, Some(&sid), "Continue after the completed tool round.").await;

    assert_eq!(
        srv.requests.lock().unwrap().len(),
        6,
        "no provider compaction request"
    );
    assert!(
        !e.store
            .records(&sid)
            .unwrap()
            .iter()
            .any(|record| matches!(record, Record::CompactionStarted { .. })),
        "no active compaction reservation"
    );
}

#[tokio::test]
async fn active_auto_compaction_is_excluded_for_child_shared_budget_before_reservation() {
    let d = tempfile::tempdir().unwrap();
    let child_task = format!("child {}", "large-child-context ".repeat(400));
    let delegate_args = format!(
        r#"{{"task":{}}}"#,
        serde_json::to_string(&child_task).unwrap()
    );
    let srv = start(vec![
        ok(calls_body(&[("delegate", "delegate", &delegate_args)])),
        ok(calls_body(&[
            ("a", "write_file", r#"{"path":"a.txt","content":"a"}"#),
            ("b", "write_file", r#"{"path":"b.txt","content":"b"}"#),
            ("c", "write_file", r#"{"path":"c.txt","content":"c"}"#),
        ])),
        ok(calls_body(&[
            ("d", "write_file", r#"{"path":"d.txt","content":"d"}"#),
            ("e", "write_file", r#"{"path":"e.txt","content":"e"}"#),
            ("f", "write_file", r#"{"path":"f.txt","content":"f"}"#),
        ])),
        ok(text_body("Child completed without a summary request.")),
        ok(text_body("Parent joined the child.")),
    ])
    .await;
    let children = d.path().join("children");
    std::fs::create_dir_all(&children).unwrap();
    let delegation = format!(
        "[delegation]\nenabled = true\nchildren_root = \"{}\"\ninstructions = \"finish\"\ntools = [\"write_file\"]\nmax_requests = 10\nmax_tool_calls = 10\ndeadline_secs = 30\nmax_output_tokens = 1024\nartifacts = []\n",
        children.display()
    );
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["delegate", "write_file"];
    s.limits = "auto_compact_bytes = 4096\nmax_turns = 10";
    s.extra_toml = &delegation;
    let (e, _) = s.engine();

    let sid = go(&e, None, "Delegate this task.").await;
    let records = e.store.records(&sid).unwrap();
    let (child_session, child_home, child_agent) = records
        .iter()
        .find_map(|record| match record {
            Record::ChildStarted {
                child_session,
                home,
                child_agent,
                ..
            } => Some((
                child_session.clone(),
                std::path::PathBuf::from(home),
                child_agent.clone(),
            )),
            _ => None,
        })
        .expect("child started");
    let child_records = SessionStore::new(&child_home, &child_agent)
        .records(&child_session)
        .unwrap();
    assert!(
        !child_records
            .iter()
            .any(|record| matches!(record, Record::CompactionStarted { .. })),
        "shared child budget prevents the active summary reservation"
    );
    let wire = srv.requests.lock().unwrap();
    assert_eq!(wire.len(), 5, "no child summary provider request");
    assert!(
        serde_json::from_str::<serde_json::Value>(&wire[3]).unwrap()["tools"].is_array(),
        "the next child request was sent directly, not preceded by a tool-free summary"
    );
}

#[tokio::test]
async fn failed_active_compaction_is_not_retried_after_reopen_and_new_run() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[("a", "read_file", r#"{"path":"old.txt"}"#)])),
        ok(text_body("First round complete.")),
        ok(calls_body(&[("b", "read_file", r#"{"path":"old.txt"}"#)])),
        ok(text_body("Correction retained.")),
        ok(calls_body(&[("c", "read_file", r#"{"path":"new.txt"}"#)])),
        Step {
            status: 500,
            delay_ms: 0,
            body: "private server text".into(),
        },
        ok(text_body("Worker continued after failed compaction.")),
        ok(calls_body(&[("d", "read_file", r#"{"path":"new.txt"}"#)])),
        ok(text_body("Reopened run continued without retry.")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "auto_compact_bytes = 8192";
    std::fs::write(s.workspace().join("old.txt"), "old\n".repeat(500)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "17.50\n".repeat(1200)).unwrap();

    let (first, _) = s.engine();
    let sid = go(&first, None, "Original task: preserve the exact amount.").await;
    go(
        &first,
        Some(&sid),
        "Correction: pending review is not completion.",
    )
    .await;
    go(
        &first,
        Some(&sid),
        "Continue after the completed tool round.",
    )
    .await;
    drop(first);

    let (reopened, _) = s.engine();
    go(
        &reopened,
        Some(&sid),
        "Reopen and continue after another tool round.",
    )
    .await;

    assert_eq!(
        srv.requests.lock().unwrap().len(),
        9,
        "the failed coverage is not automatically retried after reopen"
    );
    assert_eq!(
        reopened
            .store
            .records(&sid)
            .unwrap()
            .iter()
            .filter(|record| matches!(record, Record::CompactionStarted { .. }))
            .count(),
        2,
        "the resumed-run checkpoint may cover newly completed history"
    );
    let records = reopened.store.records(&sid).unwrap();
    let starts: Vec<_> = records
        .iter()
        .enumerate()
        .filter_map(|(index, record)| matches!(record, Record::RunStarted { .. }).then_some(index))
        .collect();
    assert_eq!(starts.len(), 4);
    assert!(
        records[starts[2] + 1..starts[3]]
            .iter()
            .any(|record| matches!(record, Record::CompactionStarted { .. })),
        "the failed checkpoint was attempted inside the active third run"
    );
    assert!(
        !records[starts[3] + 1..]
            .iter()
            .any(|record| matches!(record, Record::CompactionStarted { .. })),
        "the failed active coverage is never retried after reopen within the new run"
    );
}
