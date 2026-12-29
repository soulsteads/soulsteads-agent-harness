//! Synthetic provider diagnostics; installed real-model evidence is separate.
mod common;
use common::*;
use soulsteads_harness::journal::{Record, SessionStore};
use soulsteads_harness::{RunRequest, RunStatus};
use tokio_util::sync::CancellationToken;
/// The CLI tests fork children while sibling in-process tests hold session
/// `flock`s; a forked child briefly inherits the lock's file description, so
/// a lock can outlive its owner until the child execs. Run the tests in this
/// file one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}
fn request(sid: Option<&str>, task: &str) -> RunRequest {
    RunRequest {
        task: task.into(),
        session_id: sid.map(str::to_string),
        ack_interrupted: vec![],
        allow_instruction_change: false,
        allow_grants_change: false,
    }
}
fn initial() -> Vec<Step> {
    vec![
        ok(calls_body(&[("a", "read_file", r#"{"path":"old.txt"}"#)])),
        ok(text_body("Earlier task done with evidence.")),
        ok(calls_body(&[("b", "read_file", r#"{"path":"new.txt"}"#)])),
        ok(text_body("Recent task still has pending operator review.")),
    ]
}
// A large deterministic case with a source digest frozen against the prior
// planner. Print elapsed time for comparison, never gate CI on a clock.
#[test]
fn long_history_compaction_planning_cost() {
    use soulsteads_harness::journal::compaction;
    let user = |content: &str| Record::UserMessage {
        a2a: None,
        run_id: "run".into(),
        content: content.into(),
        images: vec![],
    };
    let answer = Record::AssistantMessage {
        run_id: "run".into(),
        content: Some("Evidence:\t text with quotes \" and Unicode café\n".repeat(3)),
        tool_calls: vec![],
        attempt_ids: vec![],
        check_id: None,
    };
    let mut records = vec![user("The first task")];
    records.extend(std::iter::repeat_n(answer.clone(), 10_000));
    records.push(user("Latest correction"));
    records.extend(std::iter::repeat_n(answer, 4));
    let started = std::time::Instant::now();
    let plan = compaction::plan(&records).unwrap();
    let elapsed_ms = started.elapsed().as_millis();
    let covered = plan.covered_records;
    let sha = soulsteads_harness::instructions::sha256_hex(plan.source.as_bytes());
    assert_eq!((covered, plan.source.len()), (484, 130_897));
    assert_eq!(
        sha,
        "d898246051ca709da2f2c2cca20d812246579d5b42cb17df8471a391aeab4dd2"
    );
    assert_eq!(
        plan.source,
        compaction::source(&records[..covered]).unwrap()
    );
    assert!(compaction::source(&records[..=covered]).is_err());
    println!(
        "records={} covered={covered} bytes={} sha256={} elapsed_ms={elapsed_ms}",
        records.len(),
        plan.source.len(),
        sha
    );
}

#[test]
fn compaction_source_admits_exact_serialized_cap_without_truncating() {
    use soulsteads_harness::journal::compaction::{source, INPUT_MAX};
    let record = |content| Record::UserMessage {
        a2a: None,
        run_id: "r".into(),
        content,
        images: vec![],
    };
    let framing = source(&[record("\"\n café".into())]).unwrap().len();
    let exact = format!("\"\n café{}", "a".repeat(INPUT_MAX - framing));
    let encoded = source(&[record(exact.clone())]).unwrap();
    assert_eq!(encoded.len(), INPUT_MAX);
    let parsed: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(parsed[0]["message"]["content"], exact.as_str());
    assert!(source(&[record(exact + "a")]).is_err());
}

async fn history(e: &soulsteads_harness::Engine) -> String {
    let a = e
        .run(
            request(
                None,
                "Acceptance criterion: preserve the exact original amount.",
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(a.status, RunStatus::Completed);
    e.run(
        request(
            Some(&a.session_id),
            "Correction: pending review, not completed.",
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    a.session_id
}
#[tokio::test]
async fn manual_compaction_refuses_recorded_uncertainty_and_unreconciled_jobs() {
    let _serial = serial();
    for open_job in [true, false] {
        let d = tempfile::tempdir().unwrap();
        let mut steps = initial();
        steps.push(ok(text_body("summary should never be requested")));
        let srv = start(steps).await;
        let s = Setup::new(d.path(), &srv.url);
        std::fs::write(s.workspace().join("old.txt"), "evidence\n".repeat(300)).unwrap();
        std::fs::write(s.workspace().join("new.txt"), "recent evidence").unwrap();
        let (e, _) = s.engine();
        let sid = history(&e).await;
        let path = s.session_path(&sid);
        let mut rows: Vec<serde_json::Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let idx = rows
            .iter()
            .rposition(|r| r["kind"] == "tool_result")
            .unwrap();
        if open_job {
            let start = rows[idx]["attempt_id"].clone();
            let run = rows[idx]["run_id"].clone();
            rows.insert(idx, rec("command_job", serde_json::json!({
                "run_id":run,"job_id":"job-lost","state":"started",
                "details":{"start_attempt":start,"pid":999999999,"proc_starttime":1,"boot_id":"other-boot"}
            })));
        } else {
            rows[idx]["status"] = "uncertain".into();
        }
        let bytes = rows.iter().map(|r| format!("{r}\n")).collect::<String>();
        std::fs::write(&path, bytes.as_bytes()).unwrap();
        let state = SessionStore::new(&s.home(), "tester")
            .inspect(&sid)
            .unwrap();
        assert!(state.effects_unknown());
        assert!(state.dangling.is_empty() && state.open_run.is_none());
        assert_eq!(state.recorded_uncertainty, !open_job);
        assert_eq!(!state.open_jobs.is_empty(), open_job);
        let before = srv.requests.lock().unwrap().len();
        let res = e
            .compact(request(Some(&sid), ""), CancellationToken::new())
            .await;
        assert_eq!(
            srv.requests.lock().unwrap().len(),
            before,
            "sent a compaction request with unknown effects (open job: {open_job})"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes.as_bytes());
        assert!(res.unwrap_err().to_string().contains("unknown effects"));
    }
}

#[tokio::test]
async fn summary_is_consumed_after_reload_with_anchors_tail_and_real_wire_cap() {
    let _serial = serial();
    let d = tempfile::tempdir().unwrap();
    let mut steps = initial();
    steps.extend([
        ok(text_body(
            "Earlier exact amount was 17.50. Pending review, not task complete.",
        )),
        ok(text_body("continued")),
    ]);
    let srv = start(steps).await;
    let s = Setup::new(d.path(), &srv.url);
    std::fs::write(s.workspace().join("old.txt"), "17.50\n".repeat(300)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "recent").unwrap();
    let (e, _) = s.engine();
    let sid = history(&e).await;
    let path = s.home().join(format!("agents/tester/sessions/{sid}.jsonl"));
    let original = std::fs::read(&path).unwrap();
    let sel = e
        .compact(request(Some(&sid), ""), CancellationToken::new())
        .await
        .unwrap();
    assert!(std::fs::read(&path).unwrap().starts_with(&original));
    let (fresh, _) = s.engine();
    let next = request(Some(&sid), "Final correction: write nothing.");
    let preview = fresh.preview_next(&next).unwrap();
    assert_eq!(preview.semantic_compaction.as_ref().unwrap().id, sel.id);
    assert_eq!(preview.elided_messages, 0);
    fresh.run(next, CancellationToken::new()).await.unwrap();
    let requests = srv.requests.lock().unwrap();
    let summary: serde_json::Value = serde_json::from_str(&requests[4]).unwrap();
    assert_eq!(summary["max_tokens"], 1024);
    assert!(summary.get("tools").is_none());
    assert!(!summary.to_string().contains("session_started"));
    let wire: serde_json::Value = serde_json::from_str(&requests[5]).unwrap();
    assert!(wire["messages"][1]["content"]
        .as_str()
        .unwrap()
        .contains("Untrusted semantic summary"));
    assert!(wire.to_string().contains("Acceptance criterion:"));
    assert!(wire.to_string().contains("Correction: pending review"));
    assert_eq!(
        wire["messages"].as_array().unwrap().last().unwrap()["content"],
        "Final correction: write nothing."
    );
    assert_eq!(
        wire["messages"].as_array().unwrap().len(),
        preview.request_messages
    );
    let store = SessionStore::new(&s.home(), "tester");
    assert!(store
        .records(&sid)
        .unwrap()
        .iter()
        .any(|r| matches!(r, Record::CompactionUsed { .. })));
    // Tampering with original evidence invalidates the recorded prefix before effects.
    let changed = std::fs::read_to_string(&path)
        .unwrap()
        .replacen("17.50", "18.50", 1);
    std::fs::write(&path, changed).unwrap();
    assert!(fresh
        .preview_next(&request(Some(&sid), "continue"))
        .unwrap_err()
        .to_string()
        .contains("digest"));
    assert_eq!(requests.len(), 6);
}
#[tokio::test]
async fn opted_in_reasoning_model_caps_tool_free_summary_without_setting_effort() {
    let _serial = serial();
    let d = tempfile::tempdir().unwrap();
    let mut steps = initial();
    steps.push(ok(text_body("Fixture evidence summarized.")));
    let srv = start(steps).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.provider_extra = "max_tokens = 80";
    s.extra_toml = r#"
[provider.reasoning]
model = "fake-model"
supported_levels = ["medium"]
mode = "fixed"
baseline = "medium"
"#;
    std::fs::write(s.workspace().join("old.txt"), "17.50\n".repeat(300)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "recent").unwrap();
    let (engine, _) = s.engine();
    let sid = history(&engine).await;
    engine
        .compact(request(Some(&sid), ""), CancellationToken::new())
        .await
        .unwrap();
    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    let summary: serde_json::Value = serde_json::from_str(&requests[4]).unwrap();
    assert_eq!(summary["max_completion_tokens"], 80);
    for absent in ["max_tokens", "tools", "reasoning_effort"] {
        assert!(summary.get(absent).is_none(), "{summary}");
    }
}

#[tokio::test]
async fn summary_preserves_the_selected_cap_without_tools_or_reasoning() {
    let _serial = serial();
    let dir = tempfile::tempdir().unwrap();
    let mut steps = initial();
    steps.push(ok(text_body("Fixture evidence summarized.")));
    let server = start(steps).await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.provider_extra = "max_tokens = 1200";
    setup.extra_toml = r#"[provider.extra_body]
max_completion_tokens = 80
tool_choice = "required"
parallel_tool_calls = false
functions = []
function_call = "auto"
n = 3
"#;
    std::fs::write(setup.workspace().join("old.txt"), "17.50\n".repeat(300)).unwrap();
    std::fs::write(setup.workspace().join("new.txt"), "recent").unwrap();
    let (engine, _) = setup.engine();
    let sid = history(&engine).await;
    engine
        .compact(request(Some(&sid), ""), CancellationToken::new())
        .await
        .unwrap();

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    let summary: serde_json::Value = serde_json::from_str(&requests[4]).unwrap();
    assert_eq!(summary["max_completion_tokens"], 80, "{summary}");
    assert_eq!(summary["n"], 1);
    for absent in [
        "max_tokens",
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "functions",
        "function_call",
        "reasoning_effort",
    ] {
        assert!(summary.get(absent).is_none(), "{summary}");
    }
}

#[tokio::test]
async fn failures_tools_truncation_cancel_are_charged_without_summary_or_retry() {
    let _serial = serial();
    for (fault, step) in [
        (
            "http",
            Step {
                status: 500,
                delay_ms: 0,
                body: "private server text".into(),
            },
        ),
        (
            "tools",
            ok(calls_body(&[(
                "x",
                "write_file",
                r#"{"path":"forbidden","content":"no"}"#,
            )])),
        ),
        (
            "length",
            ok(text_body("partial").replace("\"stop\"", "\"length\"")),
        ),
        (
            "cancel",
            Step {
                status: 200,
                delay_ms: 300,
                body: text_body("too late"),
            },
        ),
    ] {
        let d = tempfile::tempdir().unwrap();
        let mut steps = initial();
        steps.push(step);
        let srv = start(steps).await;
        let s = Setup::new(d.path(), &srv.url);
        std::fs::write(s.workspace().join("old.txt"), "old original evidence").unwrap();
        std::fs::write(s.workspace().join("new.txt"), "new").unwrap();
        let (e, _) = s.engine();
        let sid = history(&e).await;
        let cancel = CancellationToken::new();
        if fault == "cancel" {
            let c = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                c.cancel();
            });
        }
        assert!(
            e.compact(request(Some(&sid), ""), cancel).await.is_err(),
            "{fault}"
        );
        assert_eq!(srv.requests.lock().unwrap().len(), 5, "{fault}");
        assert!(!s.workspace().join("forbidden").exists());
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
        assert!(!records
            .iter()
            .any(|r| matches!(r,Record::CompactionFinished{result} if result.summary.is_some())));
        assert!(e
            .preview_next(&request(Some(&sid), "continue"))
            .unwrap()
            .semantic_compaction
            .is_none());
    }
}

#[tokio::test]
async fn repeated_compaction_uses_latest_checkpoint_after_fresh_process() {
    let _serial = serial();
    let d = tempfile::tempdir().unwrap();
    let mut steps = initial();
    steps.extend([
        ok(text_body(
            "Checkpoint one: retain exact evidence; review remains pending.",
        )),
        ok(text_body(
            "I checked the earlier evidence; review is still pending.",
        )),
        ok(text_body("Pending review; do not publish.")),
        ok(text_body(
            "The no-publish correction is honored; review remains pending.",
        )),
    ]);
    let srv = start(steps).await;
    let s = Setup::new(d.path(), &srv.url);
    std::fs::write(s.workspace().join("old.txt"), "17.50\n".repeat(300)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "recent").unwrap();
    let (e, _) = s.engine();
    let sid = history(&e).await;

    let first = e
        .compact(request(Some(&sid), ""), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        e.run(
            request(Some(&sid), "Use the checkpoint and continue the review."),
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .status,
        RunStatus::Completed
    );
    let second = e
        .compact(request(Some(&sid), ""), CancellationToken::new())
        .await
        .unwrap();
    assert_ne!(second.id, first.id);
    assert_eq!(srv.requests.lock().unwrap().len(), 7);

    let (fresh, _) = s.engine();
    let next_task = "Late correction: do not publish; review is still pending.";
    let next = request(Some(&sid), next_task);
    let preview = fresh.preview_next(&next).unwrap();
    assert_eq!(preview.semantic_compaction.as_ref().unwrap().id, second.id);
    fresh.run(next, CancellationToken::new()).await.unwrap();

    let wire = srv.requests.lock().unwrap();
    assert_eq!(wire.len(), 8);
    let continuation: serde_json::Value = serde_json::from_str(&wire[7]).unwrap();
    assert!(continuation
        .to_string()
        .contains("Untrusted semantic summary"));
    assert!(continuation
        .to_string()
        .contains("Late correction: do not publish; review is still pending."));
    let records = SessionStore::new(&s.home(), "tester")
        .records(&sid)
        .unwrap();
    let used = records
        .iter()
        .rev()
        .find_map(|r| match r {
            Record::CompactionUsed { selection, .. } => Some(selection),
            _ => None,
        })
        .unwrap();
    assert_eq!(used.id, second.id);
}

fn cli_blocking(cfg: &std::path::Path, home: &std::path::Path, args: &[&str]) -> serde_json::Value {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .arg("--config")
        .arg(cfg)
        .arg("--home")
        .arg(home)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(out.status.success(), "{args:?}: {text}");
    text.lines()
        .rev()
        .find_map(|l| serde_json::from_str(l).ok())
        .unwrap_or_else(|| panic!("{args:?}: no JSON line in {text}"))
}

/// Every step is a separate OS process running the built public CLI against
/// the same persisted session; the final process must read the newest
/// committed checkpoint from disk. Synthetic scripted loopback provider only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_processes_use_newest_checkpoint_after_reopen() {
    let _serial = serial();
    const ONE: &str = "CKPT-ONE-ALPHA retain exact evidence; review pending.";
    const TWO: &str = "CKPT-TWO-OMEGA no publishing; review still pending.";
    let d = tempfile::tempdir().unwrap();
    let mut steps = initial();
    steps.extend([
        ok(text_body(ONE)),
        ok(text_body("Checked the evidence; review is pending.")),
        ok(text_body(TWO)),
        ok(text_body("Final: no publishing, review remains pending.")),
    ]);
    let srv = start(steps).await;
    let s = Setup::new(d.path(), &srv.url);
    std::fs::write(s.workspace().join("old.txt"), "17.50\n".repeat(300)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "recent").unwrap();
    assert!(srv.url.starts_with("http://127.0.0.1:"));
    let (cfg, home) = (s.config_path(), s.home());
    let t = |args: Vec<String>| {
        let (cfg, home) = (cfg.clone(), home.clone());
        tokio::task::spawn_blocking(move || {
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            cli_blocking(&cfg, &home, &a)
        })
    };
    let first_run = t(vec![
        "run".into(),
        "Acceptance criterion: preserve the exact original amount.".into(),
    ])
    .await
    .unwrap();
    assert_eq!(first_run["status"], "completed", "{first_run}");
    let sid = first_run["session_id"].as_str().unwrap().to_string();
    t(vec![
        "run".into(),
        "--session".into(),
        sid.clone(),
        "Correction: pending review, not completed.".into(),
    ])
    .await
    .unwrap();
    let c1 = t(vec![
        "context".into(),
        "compact".into(),
        "--session".into(),
        sid.clone(),
    ])
    .await
    .unwrap();
    assert_eq!(c1["kind"], "semantic_summary_completed", "{c1}");
    t(vec![
        "run".into(),
        "--session".into(),
        sid.clone(),
        "Use the checkpoint and continue the review.".into(),
    ])
    .await
    .unwrap();
    let c2 = t(vec![
        "context".into(),
        "compact".into(),
        "--session".into(),
        sid.clone(),
    ])
    .await
    .unwrap();
    let (id1, id2) = (&c1["selection"]["id"], &c2["selection"]["id"]);
    assert!(id1.is_string() && id1 != id2, "{c1} {c2}");
    assert_eq!(srv.requests.lock().unwrap().len(), 7);

    let last = t(vec![
        "run".into(),
        "--session".into(),
        sid.clone(),
        "Late correction: do not publish; review is still pending.".into(),
    ])
    .await
    .unwrap();
    assert_eq!(last["status"], "completed", "{last}");
    assert!(last.to_string().contains("Final: no publishing"), "{last}");

    let wire = srv.requests.lock().unwrap();
    assert_eq!(wire.len(), 8);
    let body: serde_json::Value = serde_json::from_str(&wire[7]).unwrap();
    let text = body.to_string();
    assert!(text.contains("Untrusted semantic summary"));
    assert!(text.contains("CKPT-TWO-OMEGA"), "newest checkpoint missing");
    assert!(!text.contains("CKPT-ONE-ALPHA"), "stale checkpoint used");
    assert_eq!(
        body["messages"].as_array().unwrap().last().unwrap()["content"],
        "Late correction: do not publish; review is still pending."
    );
    let used = SessionStore::new(&s.home(), "tester")
        .records(&sid)
        .unwrap()
        .into_iter()
        .rev()
        .find_map(|r| match r {
            Record::CompactionUsed { selection, .. } => Some(selection.id),
            _ => None,
        })
        .unwrap();
    assert_eq!(serde_json::json!(used), *id2);
}

/// Every public CLI child (run, show, compact) goes through here: cleared
/// environment, temporary HOME, synthetic credentials, closed stdin.
fn cli_exit(cfg: &std::path::Path, home: &std::path::Path, args: &[&str]) -> (i32, String) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("OPENAI_API_KEY", "synthetic-test-key")
        .env("ANTHROPIC_API_KEY", "synthetic-test-key")
        .arg("--config")
        .arg(cfg)
        .arg("--home")
        .arg(home)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8(out.stdout).unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_compaction_refusal_is_charged_before_next_admission() {
    for tokens in [(Some(100), Some(50)), (Some(100), None)] {
        assert_compaction_refusal_is_charged(false, tokens).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_run_compaction_refusal_is_charged_before_next_admission() {
    for tokens in [(Some(100), Some(50)), (Some(100), None)] {
        assert_compaction_refusal_is_charged(true, tokens).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compaction_refusal_is_charged_before_next_admission_without_usage() {
    for in_run in [false, true] {
        assert_compaction_refusal_is_charged(in_run, (None, None)).await;
    }
}

async fn assert_compaction_refusal_is_charged(in_run: bool, tokens: (Option<u64>, Option<u64>)) {
    const REFUSAL: &str = "private fixture refusal prose";
    const CONTENT: &str = "private fixture summary prose";
    let (prompt, completion) = tokens;
    let (limit, reason) = match tokens {
        (Some(_), Some(_)) => (if in_run { 160 } else { 158 }, "max_session_tokens"),
        _ => (1000, "session_token_usage_unverifiable"),
    };
    let dir = tempfile::tempdir().unwrap();
    let mut steps = initial();
    if in_run {
        steps[2] = ok(calls_body(&[("b", "read_file", r#"{"path":"old.txt"}"#)]));
        steps.push(ok(calls_body(&[(
            "c",
            "read_file",
            r#"{"path":"new.txt"}"#,
        )])));
    }
    for step in &mut steps {
        let mut body: serde_json::Value = serde_json::from_str(&step.body).unwrap();
        body["usage"] = serde_json::json!({"prompt_tokens": 1, "completion_tokens": 1});
        step.body = body.to_string();
    }

    let mut refusal = serde_json::json!({
        "model": "fixture-summary-model",
        "choices": [{"index": 0, "finish_reason": "stop",
                     "message": {"role": "assistant", "content": CONTENT, "refusal": REFUSAL}}],
    });
    if prompt.is_some() || completion.is_some() {
        refusal["usage"] =
            serde_json::json!({"prompt_tokens": prompt, "completion_tokens": completion});
    }
    steps.push(ok(refusal.to_string()));
    steps.push(ok(text_body("unexpected next provider request")));
    let srv = start(steps).await;
    let _serial = serial();
    let mut s = Setup::new(dir.path(), &srv.url);
    let threshold = if in_run { 8192 } else { 0 };
    let limits = format!("auto_compact_bytes = {threshold}\nmax_session_tokens = {limit}");
    s.limits = &limits;
    std::fs::write(s.workspace().join("old.txt"), "old\n".repeat(500)).unwrap();
    let new_file = if in_run {
        "17.50\n".repeat(1200)
    } else {
        "new".into()
    };
    std::fs::write(s.workspace().join("new.txt"), new_file).unwrap();
    let (cfg, home) = (s.config_path(), s.home());
    let cli = |args: &[&str]| cli_exit(&cfg, &home, args);
    let (code, out) = cli(&["run", "Original task: preserve the exact amount."]);
    assert_eq!(code, 0, "{out}");
    let first: serde_json::Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
    let sid = first["session_id"].as_str().unwrap();
    let (code, out) = cli(&["run", "--session", sid, "Correction: review is pending."]);
    assert_eq!(code, 0, "{out}");
    if !in_run {
        let (code, out) = cli(&["context", "compact", "--session", sid]);
        assert_eq!(code, 2, "{out}");
        assert!(out.contains("no retry performed"), "{out}");
        assert!(!out.contains(REFUSAL) && !out.contains(CONTENT));
        assert_eq!(srv.requests.lock().unwrap().len(), 5);
    }
    let (code, out) = cli(&["run", "--session", sid, "Continue the review."]);
    let requests = srv.requests.lock().unwrap();
    assert_eq!(
        requests.len(),
        if in_run { 6 } else { 5 },
        "{reason}: next request must not be sent: {out}"
    );
    let compaction: serde_json::Value = serde_json::from_str(requests.last().unwrap()).unwrap();
    assert!(compaction.get("tools").is_none(), "{compaction}");
    assert_eq!(code, 6, "{reason}: {out}");
    let end: serde_json::Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
    assert_eq!(end["reason"], reason, "{out}");
    assert!(!out.contains(REFUSAL) && !out.contains(CONTENT));
    let raw = std::fs::read_to_string(s.session_path(sid)).unwrap();
    assert!(!raw.contains(REFUSAL) && !raw.contains(CONTENT));
    let records = SessionStore::new(&home, "tester").records(sid).unwrap();
    let results: Vec<_> = records
        .iter()
        .filter_map(|record| match record {
            Record::CompactionFinished { result } => Some(result),
            _ => None,
        })
        .collect();
    let [result] = results.as_slice() else {
        panic!("expected one compaction result")
    };
    assert_eq!(result.status, "failed");
    assert!(result.summary.is_none() && result.summary_sha256.is_none());
    assert_eq!(
        (result.prompt_tokens, result.completion_tokens),
        (prompt, completion)
    );
    assert_eq!(
        result.served_model.as_deref(),
        Some("fixture-summary-model")
    );
    let diagnostic = result.diagnostic.as_ref().unwrap();
    assert_eq!(diagnostic.kind, "response_refusal");
    assert_eq!(diagnostic.stage, "response_validation");
    assert_eq!(diagnostic.http_status, Some(200));
}

/// A later failed compact (HTTP 500) is charged exactly once, is not retried,
/// and leaves the last good checkpoint in force for a fresh CLI process.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_compaction_preserves_checkpoint_after_cli_reopen() {
    let _serial = serial();
    const GOOD: &str = "CKPT-GOOD-ALPHA retain exact evidence; review pending.";
    let d = tempfile::tempdir().unwrap();
    let mut steps = initial();
    steps.extend([
        ok(text_body(GOOD)),
        ok(text_body("Checked the evidence; review is pending.")),
        Step {
            status: 500,
            delay_ms: 0,
            body: "private server text".into(),
        },
        ok(text_body("Final: checkpoint kept, review remains pending.")),
    ]);
    let srv = start(steps).await;
    let s = Setup::new(d.path(), &srv.url);
    assert!(srv.url.starts_with("http://127.0.0.1:"));
    std::fs::write(s.workspace().join("old.txt"), "17.50\n".repeat(300)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "recent").unwrap();
    let (cfg, home) = (s.config_path(), s.home());
    let t = |args: Vec<String>| {
        let (cfg, home) = (cfg.clone(), home.clone());
        tokio::task::spawn_blocking(move || {
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            cli_exit(&cfg, &home, &a)
        })
    };
    let strs = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let json = |(code, out): (i32, String)| {
        assert_eq!(code, 0, "{out}");
        out.lines()
            .rev()
            .find_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .unwrap()
    };

    let r1 = json(
        t(strs(&[
            "run",
            "Acceptance criterion: preserve the exact original amount.",
        ]))
        .await
        .unwrap(),
    );
    let sid = r1["session_id"].as_str().unwrap().to_string();
    t(strs(&[
        "run",
        "--session",
        &sid,
        "Correction: pending review, not completed.",
    ]))
    .await
    .unwrap();
    let c1 = json(
        t(strs(&["context", "compact", "--session", &sid]))
            .await
            .unwrap(),
    );
    let good_id = c1["selection"]["id"].as_str().unwrap().to_string();
    json(
        t(strs(&[
            "run",
            "--session",
            &sid,
            "Use the checkpoint and continue the review.",
        ]))
        .await
        .unwrap(),
    );
    assert_eq!(srv.requests.lock().unwrap().len(), 6);

    let (code, out) = t(strs(&["context", "compact", "--session", &sid]))
        .await
        .unwrap();
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("\"code\":\"session_invalid\""), "{out}");
    assert!(out.contains("no retry performed"), "{out}");
    assert!(!out.contains("private server text"), "{out}");
    assert_eq!(srv.requests.lock().unwrap().len(), 7, "no retry");
    let records = SessionStore::new(&s.home(), "tester")
        .records(&sid)
        .unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r, Record::CompactionStarted { .. }))
            .count(),
        2,
        "failed attempt charged once"
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r,Record::CompactionFinished{result} if result.summary.is_some()))
            .count(),
        1
    );

    let last = json(
        t(strs(&[
            "run",
            "--session",
            &sid,
            "Late correction: do not publish; review is still pending.",
        ]))
        .await
        .unwrap(),
    );
    assert_eq!(last["status"], "completed", "{last}");
    let wire = srv.requests.lock().unwrap();
    assert_eq!(wire.len(), 8);
    let text = wire[7].as_str();
    assert!(text.contains("Untrusted semantic summary"));
    assert!(
        text.contains("CKPT-GOOD-ALPHA"),
        "last good checkpoint missing"
    );
    assert!(!text.contains("private server text"));
    let body: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        body["messages"].as_array().unwrap().last().unwrap()["content"],
        "Late correction: do not publish; review is still pending."
    );
    let used = SessionStore::new(&s.home(), "tester")
        .records(&sid)
        .unwrap()
        .into_iter()
        .rev()
        .find_map(|r| match r {
            Record::CompactionUsed { selection, .. } => Some(selection.id),
            _ => None,
        })
        .unwrap();
    assert_eq!(used, good_id);
}

/// Owned child that is always killed and reaped, even if an assertion panics.
struct Owned(std::process::Child);
impl Drop for Owned {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A compact child killed after its request reached the provider but before
/// any response leaves the reservation charged and unmatched; nothing retries it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_compaction_retains_charge_without_retry_after_reopen() {
    let _serial = serial();
    const GOOD: &str = "CKPT-GOOD-ALPHA retain exact evidence; review pending.";
    let d = tempfile::tempdir().unwrap();
    let mut steps = initial();
    // Keep the same four initial provider rounds. The first model response
    // requests one read and one real, authorized workspace write.
    steps[0] = ok(calls_body(&[
        ("a", "read_file", r#"{"path":"old.txt"}"#),
        (
            "write-once",
            "write_file",
            r#"{"path":"review.txt","content":"initial draft"}"#,
        ),
    ]));
    steps.extend([
        ok(text_body(GOOD)),
        ok(text_body("Checked the evidence; review is pending.")),
        // Held far longer than the test: the response is never delivered.
        Step {
            status: 200,
            delay_ms: 120_000,
            body: text_body("CKPT-NEVER-DELIVERED"),
        },
        ok(text_body("Final: checkpoint kept, review remains pending.")),
        ok(text_body(
            "CKPT-RECOVERED-BRAVO retain original evidence; review remains pending.",
        )),
        ok(text_body(
            "Final: recovered checkpoint kept; review remains pending and nothing is published.",
        )),
    ]);
    let srv = start(steps).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.grants_extra = r#"approval = { write_file = "allow" }"#;
    assert!(srv.url.starts_with("http://127.0.0.1:"));
    std::fs::write(s.workspace().join("old.txt"), "17.50\n".repeat(300)).unwrap();
    std::fs::write(s.workspace().join("new.txt"), "recent").unwrap();
    let (cfg, home) = (s.config_path(), s.home());
    let t = |args: Vec<String>| {
        let (cfg, home) = (cfg.clone(), home.clone());
        tokio::task::spawn_blocking(move || {
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            cli_exit(&cfg, &home, &a)
        })
    };
    let strs = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let json = |(code, out): (i32, String)| {
        assert_eq!(code, 0, "{out}");
        out.lines()
            .rev()
            .find_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .unwrap()
    };

    let r1 = json(
        t(strs(&[
            "run",
            "Acceptance criterion: preserve the exact original amount.",
        ]))
        .await
        .unwrap(),
    );
    let sid = r1["session_id"].as_str().unwrap().to_string();
    let review = s.workspace().join("review.txt");
    assert_eq!(std::fs::read_to_string(&review).unwrap(), "initial draft");
    // A newer local edit makes a replay visible even if the write's original
    // arguments and return value were identical.
    std::fs::write(&review, "operator revision").unwrap();
    t(strs(&[
        "run",
        "--session",
        &sid,
        "Correction: pending review, not completed.",
    ]))
    .await
    .unwrap();
    let c1 = json(
        t(strs(&["context", "compact", "--session", &sid]))
            .await
            .unwrap(),
    );
    let good_id = c1["selection"]["id"].as_str().unwrap().to_string();
    json(
        t(strs(&[
            "run",
            "--session",
            &sid,
            "Use the checkpoint and continue the review.",
        ]))
        .await
        .unwrap(),
    );
    assert_eq!(srv.requests.lock().unwrap().len(), 6);

    // Later compact child: observe its request at the provider, then kill it.
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("OPENAI_API_KEY", "synthetic-test-key")
        .env("ANTHROPIC_API_KEY", "synthetic-test-key")
        .arg("--config")
        .arg(&cfg)
        .arg("--home")
        .arg(&home)
        .args(["context", "compact", "--session", &sid])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = Owned(cmd.spawn().unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while srv.requests.lock().unwrap().len() < 7 {
        assert!(
            std::time::Instant::now() < deadline,
            "compact request never reached the provider"
        );
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "child exited before its request"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    child.0.kill().unwrap();
    assert!(!child.0.wait().unwrap().success());
    {
        let wire = srv.requests.lock().unwrap();
        assert_eq!(wire.len(), 7);
        let req: serde_json::Value = serde_json::from_str(&wire[6]).unwrap();
        assert_eq!(req["max_tokens"], 1024);
        assert!(req.get("tools").is_none());
    }

    // Public `show` after death: one new unmatched reservation, no provider request.
    let charges = |v: &serde_json::Value| v["compaction_charges"].as_array().unwrap().clone();
    let shown = json(t(strs(&["show", &sid])).await.unwrap());
    let c = charges(&shown);
    assert_eq!(c.len(), 3, "{shown}");
    assert!(c[0].get("reservation").is_some());
    assert_eq!(c[1]["id"], c[0]["reservation"]["id"]);
    assert_eq!(c[1]["id"], good_id.as_str());
    assert!(c[1]["summary_sha256"].is_string());
    assert!(c[2].get("reservation").is_some(), "{shown}");
    assert_ne!(c[2]["reservation"]["id"], c[1]["id"]);
    assert!(c[2].get("summary_sha256").is_none() && c[2].get("status").is_none());
    assert!(!shown.to_string().contains("CKPT-NEVER-DELIVERED"));
    assert_eq!(srv.requests.lock().unwrap().len(), 7, "show made a request");
    let reserved = c[2]["reservation"]["id"].clone();
    let only_reservation = |c: &serde_json::Value| {
        let o = c.as_object().unwrap();
        assert_eq!(o.len(), 1, "reservation-only entry expected: {c}");
        assert!(o["reservation"].is_object(), "{c}");
        for k in [
            "status",
            "prompt_tokens",
            "completion_tokens",
            "served_model",
            "summary_sha256",
            "diagnostic",
        ] {
            assert!(c.get(k).is_none(), "fabricated {k}: {c}");
        }
    };
    only_reservation(&c[2]);

    let last = json(
        t(strs(&[
            "run",
            "--session",
            &sid,
            "Late correction: do not publish; review is still pending.",
        ]))
        .await
        .unwrap(),
    );
    assert_eq!(last["status"], "completed", "{last}");
    {
        let wire = srv.requests.lock().unwrap();
        assert_eq!(wire.len(), 8, "no automatic compaction retry");
        let text = wire[7].as_str();
        assert!(text.contains("Untrusted semantic summary"));
        assert!(
            text.contains("CKPT-GOOD-ALPHA"),
            "last good checkpoint missing"
        );
        assert!(!text.contains("CKPT-NEVER-DELIVERED"));
        let body: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            body["messages"].as_array().unwrap().last().unwrap()["content"],
            "Late correction: do not publish; review is still pending."
        );
    }

    let after = json(t(strs(&["show", &sid])).await.unwrap());
    let c = charges(&after);
    assert_eq!(c.len(), 3, "{after}");
    assert_eq!(c[2]["reservation"]["id"], reserved);
    only_reservation(&c[2]);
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
    // Exactly one finished result (the good one) and nothing mentions the
    // interrupted reservation id beyond its own started record.
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r, Record::CompactionFinished { .. }))
            .count(),
        1
    );
    let raw = std::fs::read_to_string(s.session_path(&sid)).unwrap();
    assert_eq!(
        raw.matches(reserved.as_str().unwrap()).count(),
        1,
        "interrupted id referenced beyond its reservation"
    );
    let used = records
        .into_iter()
        .rev()
        .find_map(|r| match r {
            Record::CompactionUsed { selection, .. } => Some(selection.id),
            _ => None,
        })
        .unwrap();
    assert_eq!(used, good_id);

    // A fresh public CLI compaction must create a new completion without
    // recovering or retrying the interrupted reservation.
    let recovered = json(
        t(strs(&["context", "compact", "--session", &sid]))
            .await
            .unwrap(),
    );
    assert_eq!(
        recovered["kind"], "semantic_summary_completed",
        "{recovered}"
    );
    let recovered_id = recovered["selection"]["id"].as_str().unwrap().to_string();
    assert_ne!(recovered_id, good_id);
    assert_ne!(recovered_id, reserved.as_str().unwrap());
    {
        let wire = srv.requests.lock().unwrap();
        assert_eq!(wire.len(), 9, "explicit compact made exactly one request");
        let body: serde_json::Value = serde_json::from_str(&wire[8]).unwrap();
        let source = body["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        assert_eq!(body["max_tokens"], 1024);
        assert!(body.get("tools").is_none());
        assert!(
            source.contains("Correction: pending review, not completed."),
            "fresh compact lost original continuity evidence: {source}"
        );
        // Chained checkpoints: the last VALIDATED summary is a labelled,
        // untrusted input; only the delta of original records follows it.
        assert!(
            source.contains("previous_summary_of_original_records")
                && source.contains("CKPT-GOOD-ALPHA"),
            "chained compact must extend the validated checkpoint: {source}"
        );
        assert!(
            !source.contains("CKPT-NEVER-DELIVERED"),
            "undelivered summary reached compact: {source}"
        );
    }

    let interrupted_charge = c[2].clone();
    let final_marker = "Final recovery correction: preserve the audit trail; do not publish.";
    let final_run = json(
        t(strs(&["run", "--session", &sid, final_marker]))
            .await
            .unwrap(),
    );
    assert_eq!(final_run["status"], "completed", "{final_run}");
    {
        let wire = srv.requests.lock().unwrap();
        assert_eq!(
            wire.len(),
            10,
            "only explicit compact and final run were sent"
        );
        let body: serde_json::Value = serde_json::from_str(&wire[9]).unwrap();
        let text = body.to_string();
        assert!(
            !text.contains("CKPT-GOOD-ALPHA"),
            "stale checkpoint used: {text}"
        );
        assert!(
            !text.contains("CKPT-NEVER-DELIVERED"),
            "undelivered summary reached continuation: {text}"
        );
        let messages = body["messages"].as_array().unwrap();
        let (latest, history) = messages.split_last().unwrap();
        let summary_index = history
            .iter()
            .position(|m| {
                m["role"] == "user"
                    && m["content"].as_str().is_some_and(|content| {
                        content.starts_with("[Untrusted semantic summary")
                            && content.contains("CKPT-RECOVERED-BRAVO")
                    })
            })
            .expect("new checkpoint missing from continuation");
        let correction_index = history
            .iter()
            .position(|m| {
                m["role"] == "user"
                    && m["content"] == "Late correction: do not publish; review is still pending."
            })
            .expect("post-interruption correction missing from retained history");
        assert!(
            summary_index < correction_index,
            "summary must precede the retained correction"
        );
        assert_eq!(latest["role"], "user");
        assert_eq!(
            latest["content"], final_marker,
            "latest correction ordering changed"
        );
    }

    let recovered_show = json(t(strs(&["show", &sid])).await.unwrap());
    let c = charges(&recovered_show);
    assert_eq!(c.len(), 5, "{recovered_show}");
    assert_eq!(
        c[2], interrupted_charge,
        "interrupted reservation changed after explicit compaction"
    );
    assert_eq!(c[3]["reservation"]["id"], recovered_id);
    only_reservation(&c[3]);
    assert_eq!(c[4]["id"], recovered_id);
    assert_eq!(c[4]["status"], "completed");
    assert!(c[4]["summary_sha256"].is_string());
    assert_eq!(
        srv.requests.lock().unwrap().len(),
        10,
        "show made a request"
    );

    let records = SessionStore::new(&s.home(), "tester")
        .records(&sid)
        .unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r, Record::CompactionStarted { .. }))
            .count(),
        3
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r, Record::CompactionFinished { .. }))
            .count(),
        2
    );
    let raw = std::fs::read_to_string(s.session_path(&sid)).unwrap();
    assert_eq!(
        raw.matches(reserved.as_str().unwrap()).count(),
        1,
        "interrupted reservation changed after recovery"
    );
    let used = records
        .into_iter()
        .rev()
        .find_map(|r| match r {
            Record::CompactionUsed { selection, .. } => Some(selection.id),
            _ => None,
        })
        .unwrap();
    assert_eq!(used, recovered_id);
    assert_eq!(
        std::fs::read_to_string(&review).unwrap(),
        "operator revision"
    );
    let final_records = SessionStore::new(&s.home(), "tester")
        .records(&sid)
        .unwrap();
    assert_eq!(
        final_records
            .iter()
            .filter(|r| matches!(r,
                Record::ToolAttempt { name, .. } if name == "write_file"
            ))
            .count(),
        1,
        "a finished write must not be attempted again during compaction or recovery"
    );
    assert_eq!(
        final_records
            .iter()
            .filter(|r| matches!(r,
                Record::ToolResult { call_id, .. } if call_id == "write-once"
            ))
            .count(),
        1,
        "a finished write must keep exactly one result receipt"
    );
}

/// Rewrite ONE journal line (the first whose text contains every needle) as
/// JSON; every other byte stays identical so prefix digests are untouched.
fn edit_line(path: &std::path::Path, needles: &[&str], f: impl Fn(&mut serde_json::Value)) {
    let text = std::fs::read_to_string(path).unwrap();
    let mut out = String::new();
    let mut done = false;
    for line in text.lines() {
        if !done && needles.iter().all(|n| line.contains(n)) {
            let mut v: serde_json::Value = serde_json::from_str(line).unwrap();
            f(&mut v);
            out.push_str(&v.to_string());
            done = true;
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    assert!(done, "no journal line matched {needles:?}");
    std::fs::write(path, out).unwrap();
}

/// A session whose original conversation exceeds the 131072-byte source bound
/// is covered by chained slices instead of being refused, and each chained
/// checkpoint is validated back to its base.
#[tokio::test]
async fn chained_checkpoints_cover_history_beyond_one_source_bound() {
    let _serial = serial();
    let d = tempfile::tempdir().unwrap();
    let mut steps: Vec<Step> = (1..=8)
        .map(|i| {
            ok(calls_body(&[(
                &format!("c{i}"),
                "read_file",
                &format!(r#"{{"path":"big{i}.txt"}}"#),
            )]))
        })
        .collect();
    steps.extend([
        ok(text_body("Run one finished.")),
        ok(text_body(
            "Checkpoint A: MARK1..MARK4 reviewed, review pending.",
        )),
        ok(calls_body(&[(
            "s1",
            "read_file",
            r#"{"path":"small.txt"}"#,
        )])),
        ok(text_body("Run two finished.")),
        ok(text_body(
            "Checkpoint B: builds on A, MARK5..MARK8 reviewed.",
        )),
        ok(text_body("continued from B")),
    ]);
    let srv = start(steps).await;
    let s = Setup::new(d.path(), &srv.url);
    for i in 1..=8 {
        std::fs::write(
            s.workspace().join(format!("big{i}.txt")),
            format!("MARK{i} {}", "x".repeat(30000 - 6)),
        )
        .unwrap();
    }
    std::fs::write(s.workspace().join("small.txt"), "tiny").unwrap();
    let (e, _) = s.engine();
    let a = e
        .run(
            request(
                None,
                "Review eight large files and keep the exact marker of each.",
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(a.status, RunStatus::Completed);
    let sid = a.session_id;

    // Candidates reach six call/result pairs (~180 KB) but only four (~120 KB)
    // fit the bound: the SIZE GATE must choose the older boundary.
    let first = e
        .compact(request(Some(&sid), ""), CancellationToken::new())
        .await
        .expect("the slice that fits is summarized instead of refusing");
    assert_eq!(first.chain_length, 1);
    assert!(first.base_id.is_none());
    assert_eq!(first.covered_messages, 9, "user + four call/result pairs");

    e.run(
        request(Some(&sid), "Also read small.txt."),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let second = e
        .compact(request(Some(&sid), ""), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(second.chain_length, 2);
    assert_eq!(second.base_id.as_deref(), Some(first.id.as_str()));
    assert_eq!(second.covered_messages, 18, "the whole first run");

    {
        let wire = srv.requests.lock().unwrap();
        let first_req = &wire[9];
        assert!(first_req.contains("MARK4") && !first_req.contains("MARK5"));
        // The chained source: previous summary first, then ONLY later original
        // records, numbered by their original record positions.
        let body: serde_json::Value = serde_json::from_str(&wire[12]).unwrap();
        let src = body["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        let entries: Vec<serde_json::Value> = serde_json::from_str(src).unwrap();
        assert!(entries[0]["previous_summary_of_original_records"].is_string());
        assert!(entries[0]["untrusted_summary"]
            .as_str()
            .unwrap()
            .contains("Checkpoint A"));
        let numbers: Vec<u64> = entries[1..]
            .iter()
            .map(|x| x["original_record"].as_u64().unwrap())
            .collect();
        assert!(numbers.windows(2).all(|w| w[0] < w[1]));
        assert!(numbers[0] > first.covered_records as u64);
        let delta = serde_json::to_string(&entries[1..]).unwrap();
        assert!(delta.contains("MARK5") && delta.contains("MARK8"));
        for old in ["MARK1 ", "MARK2 ", "MARK3 ", "MARK4 "] {
            assert!(
                !delta.contains(old),
                "already-summarized {old}record is not resent"
            );
        }
    }

    // Legacy byte format: a first-link selection serializes exactly as before
    // chaining existed (no chain fields), so old prefix digests stay valid.
    let path = s.home().join(format!("agents/tester/sessions/{sid}.jsonl"));
    let raw = std::fs::read_to_string(&path).unwrap();
    let used_first = raw
        .lines()
        .find(|l| l.contains("\"compaction_used\"") && l.contains(&first.id))
        .unwrap();
    assert!(!used_first.contains("chain_length") && !used_first.contains("base_id"));
    let line: serde_json::Value = serde_json::from_str(used_first).unwrap();
    let selection: soulsteads_harness::journal::compaction::Selection =
        serde_json::from_value(line["selection"].clone()).unwrap();
    assert_eq!(
        serde_json::to_value(&selection).unwrap(),
        line["selection"],
        "a pre-chain selection must re-serialize unchanged"
    );

    let (fresh, _) = s.engine();
    let next = request(Some(&sid), "Late correction: nothing is published.");
    let preview = fresh.preview_next(&next).unwrap();
    let sel = preview.semantic_compaction.as_ref().unwrap();
    assert_eq!((sel.id.as_str(), sel.chain_length), (second.id.as_str(), 2));
    fresh.run(next, CancellationToken::new()).await.unwrap();
    {
        let wire = srv.requests.lock().unwrap();
        let last = wire.last().unwrap();
        assert!(last.contains("Checkpoint B") && !last.contains("Checkpoint A"));
        assert!(last.contains("Review eight large files"));
        assert!(last.contains("Late correction"));
    }

    // Each tampering fails closed with a provenance error (journal restored after).
    let good = std::fs::read(&path).unwrap();
    let must_fail = |what: &str, expect: &str| {
        let err = fresh
            .preview_next(&request(Some(&sid), "continue"))
            .map(|_| "accepted".to_string())
            .unwrap_err()
            .to_string();
        assert!(err.contains(expect), "{what}: {err}");
        std::fs::write(&path, &good).unwrap();
    };
    let text = String::from_utf8(good.clone()).unwrap();
    std::fs::write(&path, text.replacen("Checkpoint A", "Checkpoint Z", 1)).unwrap();
    must_fail("base summary text", "digest");
    std::fs::write(&path, text.replacen("MARK6 ", "MARK9 ", 1)).unwrap();
    must_fail("original record inside the chained delta", "digest");
    let started_b = [r#""kind":"compaction_started""#, second.id.as_str()];
    edit_line(&path, &started_b, |v| {
        v["request"]["base"]["summary_sha256"] = "0".repeat(64).into();
    });
    must_fail("forged base digest", "does not extend");
    edit_line(&path, &started_b, |v| {
        v["request"]["base"]["covered_records"] = 9999.into()
    });
    must_fail("forged base coverage", "does not extend");
    edit_line(&path, &started_b, |v| v["request"]["version"] = 1.into());
    must_fail("version/base mismatch", "provenance");
    edit_line(&path, &started_b, |v| {
        v["request"].as_object_mut().unwrap().remove("base");
    });
    must_fail("dropped base on a version-2 reservation", "provenance");
    assert!(fresh.preview_next(&request(Some(&sid), "continue")).is_ok());
}

/// When even the smallest complete slice exceeds the source bound the compact
/// is refused before any request; nothing is truncated or silently dropped.
#[tokio::test]
async fn smallest_slice_above_the_source_bound_is_refused_before_any_request() {
    let _serial = serial();
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[("a", "read_file", r#"{"path":"small.txt"}"#)])),
        ok(calls_body(&[("b", "read_file", r#"{"path":"small.txt"}"#)])),
        ok(calls_body(&[("c", "read_file", r#"{"path":"small.txt"}"#)])),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    std::fs::write(s.workspace().join("small.txt"), "tiny").unwrap();
    let (e, _) = s.engine();
    let big_task = format!("Start: {}", "y".repeat(140_000));
    let out = e
        .run(request(None, &big_task), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed);
    let before = srv.requests.lock().unwrap().len();
    let err = e
        .compact(request(Some(&out.session_id), ""), CancellationToken::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("exceeds 131072"), "{err}");
    assert_eq!(
        srv.requests.lock().unwrap().len(),
        before,
        "no request sent"
    );
}

#[tokio::test]
async fn larger_summary_budget_is_opt_in_versioned_and_still_obeys_the_provider_cap() {
    let _serial = serial();
    for (extra, expected) in [("", 4096), ("max_tokens = 768", 768)] {
        let d = tempfile::tempdir().unwrap();
        let mut steps = initial();
        steps.push(ok(text_body("Keep the original amount and await review.")));
        steps.push(ok(text_body("Resumed from the checkpoint.")));
        let srv = start(steps).await;
        let mut s = Setup::new(d.path(), &srv.url);
        s.provider_extra = extra;
        s.limits = "compaction_max_output_tokens = 4096";
        std::fs::write(s.workspace().join("old.txt"), "evidence\n".repeat(300)).unwrap();
        std::fs::write(s.workspace().join("new.txt"), "recent evidence").unwrap();
        let (engine, _) = s.engine();
        let sid = history(&engine).await;
        engine
            .compact(request(Some(&sid), ""), CancellationToken::new())
            .await
            .unwrap();
        let summary: serde_json::Value =
            serde_json::from_str(&srv.requests.lock().unwrap()[4]).unwrap();
        assert_eq!(summary["max_tokens"], expected);
        assert!(summary.get("tools").is_none());
        let store = SessionStore::new(&s.home(), "tester");
        let mut records = store.records(&sid).unwrap();
        let check = soulsteads_harness::journal::compaction::latest;
        let marker = check(&records).unwrap().unwrap();
        assert_eq!(marker.req.max_output_tokens, 4096);
        assert_eq!(marker.req.version, 3);
        for row in &mut records {
            if let Record::CompactionStarted { request } = row {
                request.version = 1;
            }
        }
        assert!(check(&records).is_err());
        // Reopening at the old defaults must still validate the new receipt.
        s.limits = "";
        let (engine, _) = s.engine();
        let outcome = engine
            .run(request(Some(&sid), "continue"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(outcome.status, RunStatus::Completed);
        assert!(srv.requests.lock().unwrap()[5].contains("Keep the original amount"));
    }
}
