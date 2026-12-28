//! Persistent provider-reported usage and the opt-in session token ceiling.
//! Synthetic provider; installed real-model reconciliation is separate evidence.
mod common;
use common::*;
use serde_json::{json, Value};
use soulsteads_harness::journal::SessionStore;
use soulsteads_harness::usage::SessionUsage;
use soulsteads_harness::{RunRequest, RunStatus};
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

fn set_usage(body: String, p: Option<u64>, c: Option<u64>) -> String {
    let mut v: Value = serde_json::from_str(&body).unwrap();
    match (p, c) {
        (None, None) => {
            v.as_object_mut().unwrap().remove("usage");
        }
        _ => v["usage"] = json!({"prompt_tokens": p, "completion_tokens": c}),
    }
    v.to_string()
}
/// A text reply that reports `p` prompt and `c` completion tokens.
fn text_used(t: &str, p: u64, c: u64) -> Step {
    ok(set_usage(text_body(t), Some(p), Some(c)))
}
fn calls_used(calls: &[(&str, &str, &str)], p: u64, c: u64) -> Step {
    ok(set_usage(calls_body(calls), Some(p), Some(c)))
}
fn usage_of(s: &Setup<'_>, sid: &str) -> SessionUsage {
    SessionUsage::from_records(&SessionStore::new(&s.home(), "tester").records(sid).unwrap())
}

#[tokio::test]
async fn worker_usage_is_journaled_and_totals_survive_a_restart() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        calls_used(&[("a", "read_file", r#"{"path":"f.txt"}"#)], 100, 20),
        text_used("one", 150, 5),
        text_used("two", 40, 10),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    std::fs::write(s.workspace().join("f.txt"), "x").unwrap();
    let (e, _) = s.engine();
    let a = e
        .run(request(None, "first"), CancellationToken::new())
        .await
        .unwrap();
    e.run(
        request(Some(&a.session_id), "second"),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    drop(e);
    // A brand-new store/process view recomputes exactly the same totals.
    let u = usage_of(&s, &a.session_id);
    assert_eq!(u.worker.requests, 3);
    assert_eq!(
        (u.worker.prompt_tokens, u.worker.completion_tokens),
        (290, 35)
    );
    assert_eq!(u.unknown_requests(), 0);
    assert_eq!(u.known_tokens(), 325);
    assert_eq!(
        u.checker.requests + u.compaction.requests + u.children.requests,
        0
    );
}

#[tokio::test]
async fn missing_usage_is_unknown_not_zero_and_makes_a_ceiling_unverifiable() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(set_usage(text_body("no usage reported"), None, None)),
        text_used("never sent", 1, 1),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "max_session_tokens = 1000000";
    let (e, _) = s.engine();
    let a = e
        .run(request(None, "first"), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(a.status, RunStatus::Completed);
    let u = usage_of(&s, &a.session_id);
    assert_eq!((u.worker.requests, u.worker.unknown_requests), (1, 1));
    assert_eq!(
        u.known_tokens(),
        0,
        "unknown usage is not an invented zero total"
    );

    let b = e
        .run(
            request(Some(&a.session_id), "second"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(b.status, RunStatus::LimitExceeded);
    assert_eq!(
        b.reason.as_deref(),
        Some("session_token_usage_unverifiable")
    );
    assert_eq!(
        srv.requests.lock().unwrap().len(),
        1,
        "nothing more was sent"
    );
}

#[tokio::test]
async fn the_session_ceiling_persists_across_runs_and_restarts() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        text_used("one", 60, 30),
        text_used("two", 40, 30),
        text_used("other session", 5, 5),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "max_session_tokens = 100";
    let (e, _) = s.engine();
    let a = e
        .run(request(None, "first"), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(a.status, RunStatus::Completed); // 90 < 100 before the 2nd request
    let b = e
        .run(
            request(Some(&a.session_id), "second"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    // The request that crossed the ceiling was allowed to finish (one-request overshoot).
    assert_eq!(b.status, RunStatus::Completed);
    assert_eq!(usage_of(&s, &a.session_id).known_tokens(), 160);
    drop(e);

    let (fresh, sink) = s.engine();
    let c = fresh
        .run(
            request(Some(&a.session_id), "third"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(c.status, RunStatus::LimitExceeded);
    assert_eq!(c.reason.as_deref(), Some("max_session_tokens"));
    assert_eq!(
        srv.requests.lock().unwrap().len(),
        2,
        "the third request was not sent"
    );
    assert!(sink
        .events()
        .iter()
        .any(|e| matches!(&e.event, soulsteads_harness::events::Event::Error { code, .. } if code == "max_session_tokens")));
    // Another session is a separate budget: it still runs.
    let other = fresh
        .run(request(None, "other session"), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(other.status, RunStatus::Completed);
    assert_eq!(srv.requests.lock().unwrap().len(), 3);
    assert_eq!(
        usage_of(&s, &a.session_id).known_tokens(),
        160,
        "unchanged by the refusal"
    );
}

#[tokio::test]
async fn compaction_spend_counts_toward_and_is_refused_by_the_ceiling() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        calls_used(&[("a", "read_file", r#"{"path":"old.txt"}"#)], 30, 10),
        text_used("Earlier task done.", 30, 10),
        calls_used(&[("b", "read_file", r#"{"path":"new.txt"}"#)], 30, 10),
        text_used("Recent task pending.", 30, 10),
        text_used("Summary: pending review.", 30, 20),
        text_used("never sent", 1, 1),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "max_session_tokens = 200";
    std::fs::write(s.workspace().join("old.txt"), "17.50\n".repeat(1200)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "recent").unwrap();
    let (e, _) = s.engine();
    let a = e
        .run(
            request(None, "Keep the exact amount."),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    e.run(
        request(Some(&a.session_id), "Correction: pending."),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(usage_of(&s, &a.session_id).known_tokens(), 160);
    e.compact(request(Some(&a.session_id), ""), CancellationToken::new())
        .await
        .unwrap();
    let u = usage_of(&s, &a.session_id);
    assert_eq!(
        (
            u.compaction.requests,
            u.compaction.prompt_tokens,
            u.compaction.completion_tokens
        ),
        (1, 30, 20)
    );
    assert_eq!(u.known_tokens(), 210, "worker 160 + compaction 50");
    assert_eq!(u.compaction_coverage.finished_without_decoded_response, 0);
    assert_eq!(u.compaction_coverage.reservations_without_result, 0);

    // Over the ceiling: neither another compaction nor a run sends a request.
    let err = e
        .compact(request(Some(&a.session_id), ""), CancellationToken::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("max_session_tokens"), "{err}");
    let r = e
        .run(
            request(Some(&a.session_id), "more"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(r.status, RunStatus::LimitExceeded);
    assert_eq!(srv.requests.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn reservation_without_a_result_counts_as_unknown_usage() {
    use soulsteads_harness::journal::compaction::Reservation;
    use soulsteads_harness::journal::Record;
    let rec = |id: &str| Record::CompactionStarted {
        request: Reservation {
            version: 1,
            id: id.into(),
            covered_records: 1,
            prefix_sha256: String::new(),
            source_sha256: String::new(),
            source_bytes: 0,
            covered_messages: 0,
            provider: String::new(),
            model: String::new(),
            endpoint_sha256: String::new(),
            max_requests: 1,
            max_output_tokens: 1024,
            max_output_bytes: 8192,
            deadline_secs: 1,
            base: None,
        },
    };
    let u = SessionUsage::from_records(&[rec("x")]);
    assert_eq!(
        (u.compaction.requests, u.compaction.unknown_requests),
        (1, 1)
    );
    assert_eq!(u.known_tokens(), 0);
    let reported = serde_json::to_value(&u).unwrap();
    assert_eq!(
        reported["compaction_coverage"]["reservations_without_result"],
        1
    );
    assert_eq!(
        reported["compaction_coverage"]["finished_without_decoded_response"],
        0
    );
}

#[tokio::test]
async fn a_tool_turn_that_crosses_the_ceiling_stops_the_run_before_its_next_request() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        calls_used(&[("a", "read_file", r#"{"path":"f.txt"}"#)], 100, 20),
        text_used("never sent", 1, 1),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "max_session_tokens = 100";
    std::fs::write(s.workspace().join("f.txt"), "x").unwrap();
    let (e, _) = s.engine();
    let o = e
        .run(request(None, "read it"), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(o.status, RunStatus::LimitExceeded);
    assert_eq!(o.reason.as_deref(), Some("max_session_tokens"));
    assert_eq!(
        o.tool_calls, 1,
        "the crossing request and its tool call completed"
    );
    assert_eq!(srv.requests.lock().unwrap().len(), 1, "no second request");
    assert_eq!(
        o.error.as_ref().unwrap()["usage"]["worker"]["prompt_tokens"],
        100
    );
}

#[tokio::test]
async fn automatic_compaction_is_declined_by_the_ceiling_without_a_request() {
    use soulsteads_harness::events::Event;
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        calls_used(&[("a", "read_file", r#"{"path":"old.txt"}"#)], 30, 10),
        text_used("Earlier task done.", 30, 10),
        calls_used(&[("b", "read_file", r#"{"path":"new.txt"}"#)], 30, 10),
        text_used("Recent task pending.", 30, 10),
        text_used("never sent", 1, 1),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "auto_compact_bytes = 4096\nmax_session_tokens = 150";
    std::fs::write(s.workspace().join("old.txt"), "17.50\n".repeat(1200)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "recent").unwrap();
    let (e, sink) = s.engine();
    let a = e
        .run(
            request(None, "Keep the exact amount."),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    e.run(
        request(Some(&a.session_id), "Correction."),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(usage_of(&s, &a.session_id).known_tokens(), 160);
    let r = e
        .run(
            request(Some(&a.session_id), "continue"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(r.status, RunStatus::LimitExceeded);
    let skipped = sink.events().into_iter().filter_map(|e| match e.event {
        Event::AutoCompaction { status, reason, .. } => Some((status, reason.unwrap_or_default())),
        _ => None,
    });
    let skipped: Vec<_> = skipped.collect();
    assert!(
        skipped
            .iter()
            .any(|(st, why)| st == "skipped" && why.contains("max_session_tokens")),
        "{skipped:?}"
    );
    assert_eq!(
        srv.requests.lock().unwrap().len(),
        4,
        "no compaction request, no run request"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_compaction_spend_is_visible_without_changing_the_ceiling() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        calls_used(&[("a", "read_file", r#"{"path":"old.txt"}"#)], 30, 10),
        text_used("Earlier task done.", 30, 10),
        calls_used(&[("b", "read_file", r#"{"path":"new.txt"}"#)], 30, 10),
        text_used("Recent task pending.", 30, 10),
        Step {
            status: 500,
            delay_ms: 0,
            body: "boom".into(),
        },
        text_used("still allowed", 30, 10),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "max_session_tokens = 1000000";
    std::fs::write(s.workspace().join("old.txt"), "17.50\n".repeat(1200)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "recent").unwrap();
    let (e, _) = s.engine();
    let a = e
        .run(
            request(None, "Keep the exact amount."),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    e.run(
        request(Some(&a.session_id), "Correction."),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(e
        .compact(request(Some(&a.session_id), ""), CancellationToken::new())
        .await
        .is_err());
    let u = usage_of(&s, &a.session_id);
    assert_eq!(u.compaction.requests, 0, "no response, no usage to account");
    assert_eq!(u.unknown_requests(), 0);
    // A new read-only CLI process exposes the gap without touching the journal.
    let path = s.session_path(&a.session_id);
    let before = std::fs::read(&path).unwrap();
    let show = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .arg("--config")
            .arg(s.config_path())
            .arg("--home")
            .arg(s.home())
            .arg("show")
            .arg(&a.session_id)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        out.stdout
    };
    let shown: Value = serde_json::from_slice(&show(&[])).unwrap();
    assert_eq!(
        shown["usage"]["compaction_coverage"],
        json!({
            "responses": {"observed": 0, "partial": 0, "missing": 0},
            "finished_without_decoded_response": 1,
            "reservations_without_result": 0
        })
    );
    let human = String::from_utf8(show(&["--human"])).unwrap();
    assert!(
        human.contains("responses 0 observed / 0 partial / 0 missing; 1 finished without a decoded response; 0 without a recorded result"),
        "{human}"
    );
    assert_eq!(shown["usage"]["compaction"]["requests"], 0);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(srv.requests.lock().unwrap().len(), 5);

    // Ceiling admission is unchanged; the session keeps working.
    let r = e
        .run(
            request(Some(&a.session_id), "go on"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(r.status, RunStatus::Completed);
}

#[test]
fn child_usage_is_read_from_the_persisted_child_response_event() {
    use soulsteads_harness::events::Event;
    use soulsteads_harness::journal::Record;
    let child = |p: Option<u64>, c: Option<u64>| Record::ChildModelResponse {
        session_id: "child".into(),
        // Exactly what the delegation sink persists.
        response: serde_json::to_value(&Event::ModelResponse {
            turn: 1,
            content_bytes: 0,
            tool_calls: 0,
            finish_reason: None,
            served_model: None,
            prompt_tokens: p,
            completion_tokens: c,
        })
        .unwrap(),
    };
    let u = SessionUsage::from_records(&[child(Some(7), Some(3)), child(None, None)]);
    assert_eq!(
        (
            u.children.requests,
            u.children.prompt_tokens,
            u.children.completion_tokens
        ),
        (2, 7, 3)
    );
    assert_eq!(u.children.unknown_requests, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn show_separates_terminal_provider_failures_from_usage_and_ceiling_refusals() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        Step {
            status: 503,
            delay_ms: 0,
            body: "PRIVATE_ERROR_BODY".into(),
        },
        calls_used(
            &[("dup", "read_file", "{}"), ("dup", "read_file", "{}")],
            11,
            4,
        ),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "max_session_tokens = 10";
    let (e, _) = s.engine();
    let a = e
        .run(request(None, "http failure"), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(a.status, RunStatus::Failed);
    let sid = &a.session_id;
    let b = e
        .run(
            request(Some(sid), "decoded but rejected"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(b.status, RunStatus::Failed);
    let c = e
        .run(
            request(Some(sid), "refused before dispatch"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(c.reason.as_deref(), Some("max_session_tokens"));
    drop(e);
    let journal = s.session_path(sid);
    let prior = std::fs::read(&journal).unwrap();
    s.provider_extra = "api_key_env = 'SOULSTEADS_COVERAGE_ABSENT_FIXTURE_7519'";
    let cfg = s.config_path();
    let cli = |extra: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .arg("--config")
            .arg(&cfg)
            .arg("--home")
            .arg(s.home())
            .args(["show", sid])
            .args(extra)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let output = cli(&[]);
    let shown: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(
        shown["model_failure_coverage"],
        json!({
            "terminal_provider_failures_without_usage_record": 1,
            "with_recorded_http_status": 1,
        })
    );
    assert_eq!(shown["usage"]["worker"]["requests"], 1);
    assert_eq!(shown["usage"]["worker"]["unknown_requests"], 0);
    assert_eq!(shown["usage"]["worker"]["prompt_tokens"], 11);
    assert!(shown["runs"][1]["provider_failure"].is_object());
    let empty = json!({"observed": 0, "partial": 0, "missing": 0});
    assert_eq!(
        shown["runs"][1]["model_usage_coverage"],
        json!({
            "worker": {"observed": 1, "partial": 0, "missing": 0},
            "checker": empty,
            "unknown_tail": false,
        })
    );
    assert_eq!(
        shown["runs"][2]["model_usage_coverage"],
        json!({"worker": empty, "checker": empty, "unknown_tail": false})
    );
    assert!(!output.contains("PRIVATE_ERROR_BODY"));
    let human = cli(&["--human"]);
    assert!(human.contains("1 terminal provider failure(s) without a matching usage record; 1 with a recorded HTTP status"), "{human}");
    assert_eq!(std::fs::read(journal).unwrap(), prior);
    assert_eq!(srv.requests.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn show_and_capabilities_report_the_usage() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![text_used("one", 11, 4)]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "max_session_tokens = 500";
    let (e, _) = s.engine();
    let a = e
        .run(request(None, "first"), CancellationToken::new())
        .await
        .unwrap();
    drop(e);
    let cfg = s.config_path();
    let cli = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .args([
                "--config",
                cfg.to_str().unwrap(),
                "--home",
                s.home().to_str().unwrap(),
            ])
            .args(args)
            .output()
            .unwrap()
    };
    let shown: Value = serde_json::from_slice(&cli(&["show", &a.session_id]).stdout).unwrap();
    assert_eq!(shown["usage"]["worker"]["prompt_tokens"], 11);
    assert_eq!(shown["usage"]["worker"]["completion_tokens"], 4);
    assert_eq!(shown["usage"]["worker"]["unknown_requests"], 0);
    assert!(shown["usage_note"]
        .as_str()
        .unwrap()
        .contains("provider-reported"));
    let human = String::from_utf8(cli(&["show", "--human", &a.session_id]).stdout).unwrap();
    assert!(
        human.contains("usage (provider-reported, lower bound): 15 tokens"),
        "{human}"
    );
    let caps: Value = serde_json::from_slice(&cli(&["capabilities"]).stdout).unwrap();
    assert_eq!(caps["usage"]["max_session_tokens"], 500);
}

#[test]
fn coverage_does_not_infer_http_status_or_match_an_earlier_ordinal() {
    use soulsteads_harness::journal::Record;
    use soulsteads_harness::provider::ProviderDiagnostic;
    use soulsteads_harness::usage::ModelFailureCoverage;
    use soulsteads_harness::HarnessError;

    let usage = Record::ModelUsage {
        run_id: "run".into(),
        ordinal: 1,
        check_id: None,
        prompt_tokens: None,
        completion_tokens: None,
        details: Default::default(),
        served_model: None,
    };
    let error = HarnessError::provider_at("send", "transport", "fixture");
    let failure = Record::RunFinished {
        run_id: "run".into(),
        status: "failed".into(),
        reason: None,
        provider_failure: ProviderDiagnostic::from_error(
            &error,
            2,
            "digest",
            "model",
            false,
            Some("check"),
        ),
        context_limit: None,
    };
    let other_run = Record::ModelUsage {
        run_id: "other-run".into(),
        ordinal: 2,
        check_id: None,
        prompt_tokens: Some(0),
        completion_tokens: Some(0),
        details: Default::default(),
        served_model: None,
    };
    let (coverage, by_run) =
        ModelFailureCoverage::session_and_runs([&usage, &failure, &other_run].into_iter());
    assert_eq!(coverage.terminal_provider_failures_without_usage_record, 1);
    assert_eq!(coverage.with_recorded_http_status, 0);
    assert_eq!(by_run.len(), 1);
    assert_eq!(by_run["run"], coverage);
}

#[test]
fn run_usage_coverage_keeps_response_evidence_separate_from_an_unknown_tail() {
    use soulsteads_harness::journal::Record;
    use soulsteads_harness::usage::RunUsageCoverage;

    let started = |run_id: &str| Record::RunStarted {
        run_id: run_id.into(),
        system_sha256: "fixture".into(),
    };
    let usage =
        |ordinal, check_id: Option<&str>, prompt_tokens, completion_tokens| Record::ModelUsage {
            run_id: "interrupted".into(),
            ordinal,
            check_id: check_id.map(str::to_owned),
            prompt_tokens,
            completion_tokens,
            details: Default::default(),
            served_model: None,
        };
    let finished = |run_id: &str, status: &str, reason: Option<&str>| Record::RunFinished {
        run_id: run_id.into(),
        status: status.into(),
        reason: reason.map(str::to_owned),
        provider_failure: None,
        context_limit: None,
    };
    let mut records = vec![
        started("legacy"),
        finished("legacy", "completed", None),
        started("interrupted"),
        usage(1, None, Some(0), Some(0)),
        usage(2, None, Some(14), None),
        usage(3, Some("check"), None, Some(7)),
        usage(4, Some("check"), None, None),
    ];
    let snapshot = || {
        json!({
            "worker": {"observed": 1, "partial": 1, "missing": 0},
            "checker": {"observed": 0, "partial": 1, "missing": 1},
            "unknown_tail": true,
        })
    };
    let read = |records: &[Record], id| {
        serde_json::to_value(&RunUsageCoverage::by_run(records.iter())[id]).unwrap()
    };
    assert_eq!(read(&records, "interrupted"), snapshot());
    records.extend([
        finished(
            "interrupted",
            "failed",
            Some("run interrupted before completion; no tool attempt with unknown effect recorded"),
        ),
        started("cancelled"),
        finished("cancelled", "cancelled", Some("cancelled")),
        started("timed_out"),
        finished("timed_out", "timed_out", Some("deadline_exceeded")),
    ]);
    assert_eq!(read(&records, "interrupted"), snapshot());
    for id in ["legacy", "cancelled", "timed_out"] {
        let empty = json!({"observed": 0, "partial": 0, "missing": 0});
        assert_eq!(
            read(&records, id),
            json!({"worker": empty, "checker": empty, "unknown_tail": id != "legacy"})
        );
    }
}

#[tokio::test]
async fn a_compaction_that_hits_its_deadline_is_not_counted_as_unknown_usage() {
    use soulsteads_harness::journal::Record;
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        calls_used(&[("a", "read_file", r#"{"path":"old.txt"}"#)], 30, 10),
        text_used("Earlier task done.", 30, 10),
        calls_used(&[("b", "read_file", r#"{"path":"new.txt"}"#)], 30, 10),
        text_used("Recent task pending.", 30, 10),
        Step {
            status: 200,
            delay_ms: 4000,
            body: text_body("too late"),
        },
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    std::fs::write(s.workspace().join("old.txt"), "17.50\n".repeat(1200)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "recent").unwrap();
    let (mut e, _) = s.engine();
    let a = e
        .run(
            request(None, "Keep the exact amount."),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(a.status, RunStatus::Completed);
    let b = e
        .run(
            request(Some(&a.session_id), "Correction."),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(b.status, RunStatus::Completed);

    // Only the summary request should race the short deadline.
    e.policy.limits.deadline_secs = 1;
    assert!(e
        .compact(request(Some(&a.session_id), ""), CancellationToken::new())
        .await
        .is_err());
    let records = SessionStore::new(&s.home(), "tester")
        .records(&a.session_id)
        .unwrap();
    assert!(matches!(
        records.last(),
        Some(Record::CompactionFinished { result }) if result.status == "deadline_exceeded"
    ));
    let u = SessionUsage::from_records(&records);
    assert_eq!(u.compaction.requests, 0, "a deadline is not a response");
    assert_eq!(u.unknown_requests(), 0);
    let reported = serde_json::to_value(&u).unwrap();
    assert_eq!(
        reported["compaction_coverage"]["finished_without_decoded_response"],
        1
    );
    assert_eq!(
        reported["compaction_coverage"]["reservations_without_result"],
        0
    );
}

#[tokio::test]
async fn reported_zero_optional_breakdown_is_distinct_from_missing_without_double_counting() {
    let dir = tempfile::tempdir().unwrap();
    let mut first: Value = serde_json::from_str(&text_body("first")).unwrap();
    first["usage"] = json!({
        "prompt_tokens": 10, "completion_tokens": 20,
        "prompt_tokens_details": {"cached_tokens": 0},
        "completion_tokens_details": {"reasoning_tokens": 4}
    });
    let mut third: Value = serde_json::from_str(&text_body("third")).unwrap();
    third["usage"] = json!({
        "prompt_tokens": 8, "completion_tokens": 2,
        "prompt_tokens_details": {"cached_tokens": 3},
        "completion_tokens_details": {"reasoning_tokens": 0}
    });
    let server = start(vec![
        ok(first.to_string()),
        text_used("unspecified", 5, 6),
        ok(third.to_string()),
    ])
    .await;
    let setup = Setup::new(dir.path(), &server.url);
    let (engine, _) = setup.engine();
    let first = engine
        .run(request(None, "first"), CancellationToken::new())
        .await
        .unwrap();
    for task in ["second", "third"] {
        engine
            .run(
                request(Some(&first.session_id), task),
                CancellationToken::new(),
            )
            .await
            .unwrap();
    }
    let usage = usage_of(&setup, &first.session_id);
    let details = &usage.worker.reported_breakdowns;
    assert_eq!(usage.worker.requests, 3);
    assert_eq!(details.cached_input_reported, 2);
    assert_eq!(details.cached_input_tokens, 3);
    assert_eq!(details.reasoning_output_reported, 2);
    assert_eq!(details.reasoning_output_tokens, 4);
    assert_eq!(usage.known_tokens(), 51);
}
