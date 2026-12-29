//! A goal checkpoint must never become an extra uncharged model request,
//! a tool dispatch, a successful verifier result, or an automatic replay.
mod common;

use common::*;
use serde_json::{json, Value};
use soulsteads_harness::{
    config::Config,
    instructions::sha256_hex,
    journal::{goals, Record, SessionStore},
};
use std::{fs, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

const POLICY: &str = "[goal.checkpoints]\ntrigger_bytes=4096\nmax_output_tokens=3072";
const PROMPT: &str =
    "Read the evidence and replace result.txt once. Preserve the review requirement.";

fn fixture<'a>(dir: &'a Path, model: &'a FakeServer, limits: &'a str) -> Setup<'a> {
    let mut setup = Setup::new(dir, &model.url);
    setup.limits = limits;
    fs::write(setup.workspace().join("result.txt"), "old").unwrap();
    fs::write(
        setup.workspace().join("evidence.txt"),
        "evidence\n".repeat(400),
    )
    .unwrap();
    setup
}

fn profile(setup: &Setup<'_>, policy: &str) -> std::path::PathBuf {
    let config = setup.dir.join("goal.toml");
    fs::write(
        &config,
        format!(
            "{}\n[goal]\nartifact='result.txt'\nsha256='{}'\n{policy}\n",
            setup.toml(),
            sha256_hex(b"correct"),
        ),
    )
    .unwrap();
    config
}

fn invoke(setup: &Setup<'_>, policy: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .arg("--config")
        .arg(profile(setup, policy))
        .arg("--home")
        .arg(setup.home());
    command
}

fn proposed(id: &str, name: &str, arguments: &str) -> Step {
    let mut response: Value = serde_json::from_str(&calls_body(&[(id, name, arguments)])).unwrap();
    response["usage"] = json!({"prompt_tokens":1, "completion_tokens":1});
    ok(response.to_string())
}

fn rounds() -> Vec<Step> {
    let mut replies: Vec<_> = ["first", "second", "third"]
        .map(|id| proposed(id, "read_file", r#"{"path":"evidence.txt"}"#))
        .into();
    replies.push(proposed(
        "once",
        "write_file",
        r#"{"path":"result.txt","content":"correct"}"#,
    ));
    replies
}

fn sid(setup: &Setup<'_>) -> String {
    let files: Vec<_> = fs::read_dir(setup.home().join("agents/tester/sessions"))
        .unwrap()
        .map(|f| f.unwrap().path())
        .filter(|p| p.extension().is_some_and(|s| s == "jsonl"))
        .collect();
    assert_eq!(files.len(), 1);
    files[0].file_stem().unwrap().to_str().unwrap().to_owned()
}

fn history(setup: &Setup<'_>) -> Vec<Record> {
    SessionStore::new(&setup.home(), setup.agent)
        .records(&sid(setup))
        .unwrap()
}

fn assert_effects(setup: &Setup<'_>, count: u32) -> Vec<Record> {
    let records = history(setup);
    let goal = goals::progress(&records).unwrap().unwrap();
    assert_eq!(goal.requests_reserved, count);
    assert_eq!(goal.tools_reserved, 4);
    assert_eq!(
        fs::read(setup.workspace().join("result.txt")).unwrap(),
        b"correct"
    );
    assert!(!setup.workspace().join("unrequested.txt").exists());
    records
}

#[tokio::test]
async fn one_tool_free_summary_is_charged_and_cannot_replace_independent_readback() {
    let mut steps = rounds();
    steps.push(ok(text_body(
        "Unverified summary: the file should now contain the approved text.",
    )));
    steps.push(ok(text_body("Ready for verification.")));
    let model = start(steps).await;
    let dir = tempfile::tempdir().unwrap();
    let setup = fixture(
        dir.path(),
        &model,
        "max_turns=6\nmax_tool_calls=5\nmax_session_tokens=500",
    );
    let result = invoke(&setup, POLICY)
        .args(["run", PROMPT])
        .output()
        .await
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let records = assert_effects(&setup, 6);
    let start = records
        .iter()
        .position(|r| matches!(r, Record::CompactionStarted { .. }))
        .unwrap();
    assert!(matches!(
        records[start - 1],
        Record::GoalReserved {
            resource: goals::Resource::ModelRequest,
            ordinal: 5
        }
    ));
    assert!(
        matches!(&records[start+1], Record::CompactionFinished { result } if result.status=="completed")
    );
    assert!(records
        .iter()
        .any(|r| matches!(r, Record::CompactionUsed { .. })));
    let requests = model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 6);
    let summary: Value = serde_json::from_str(&requests[4]).unwrap();
    assert_eq!(summary["max_tokens"], 3072);
    assert!(summary.get("tools").is_none());
    assert!(requests[5].contains("Untrusted semantic summary"));
    assert!(requests[5].contains(PROMPT));
    let id = sid(&setup);
    let journal = setup.session_path(&id);
    let original = fs::read(&journal).unwrap();
    fs::write(setup.workspace().join("result.txt"), "unexpected").unwrap();
    let changed = invoke(&setup, POLICY)
        .args(["run", "--session", &id, "--resume-goal"])
        .output()
        .await
        .unwrap();
    assert_eq!(changed.status.code(), Some(8), "{changed:?}");
    assert!(String::from_utf8_lossy(&changed.stdout).contains("completed goal no longer verifies"));
    assert_eq!(fs::read(&journal).unwrap(), original);
    assert_eq!(model.requests.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn ordinary_auto_compaction_and_the_final_goal_request_cannot_authorize_a_checkpoint() {
    for (policy, limits) in [
        ("", "max_turns=8\nmax_tool_calls=5\nauto_compact_bytes=4096"),
        (POLICY, "max_turns=5\nmax_tool_calls=5"),
    ] {
        let mut steps = rounds();
        steps.push(ok(text_body("Ready for verification.")));
        let model = start(steps).await;
        let dir = tempfile::tempdir().unwrap();
        let setup = fixture(dir.path(), &model, limits);
        let result = invoke(&setup, policy)
            .args(["run", PROMPT])
            .output()
            .await
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let records = assert_effects(&setup, 5);
        assert!(!records
            .iter()
            .any(|r| matches!(r, Record::CompactionStarted { .. })));
        assert_eq!(model.requests.lock().unwrap().len(), 5);
    }
}

#[tokio::test]
async fn checkpoint_tool_calls_are_refused_and_still_charged_to_the_token_ceiling() {
    let mut steps = rounds();
    steps.push(proposed(
        "illegal",
        "write_file",
        r#"{"path":"unrequested.txt","content":"bad"}"#,
    ));
    let model = start(steps).await;
    let dir = tempfile::tempdir().unwrap();
    let setup = fixture(
        dir.path(),
        &model,
        "max_turns=8\nmax_tool_calls=5\nmax_session_tokens=10",
    );
    let out = invoke(&setup, POLICY)
        .args(["run", PROMPT])
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("max_session_tokens"),
        "{out:?}"
    );
    let records = assert_effects(&setup, 5);
    assert!(
        records.iter().any(|r| matches!(r,
        Record::CompactionFinished{result} if result.status=="failed" && result.summary.is_none()))
    );
    assert_eq!(model.requests.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn interrupted_summary_keeps_its_charge_and_written_artifact_across_restart() {
    let mut steps = rounds();
    steps.push(ok(text_body("Never received by the worker.")));
    let (model, sent, _release) = start_with_response_gate(steps, 4).await;
    let dir = tempfile::tempdir().unwrap();
    let setup = fixture(dir.path(), &model, "max_turns=8\nmax_tool_calls=5");
    let mut child = invoke(&setup, POLICY)
        .args(["run", PROMPT])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(12), sent)
        .await
        .unwrap()
        .unwrap();
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    let records = assert_effects(&setup, 5);
    assert!(matches!(
        records.last().unwrap(),
        Record::CompactionStarted { .. }
    ));
    let id = sid(&setup);
    let path = setup.session_path(&id);
    let bytes = fs::read(&path).unwrap();
    let changed = POLICY.replace("4096", "4097");
    let rejected = invoke(&setup, &changed)
        .args(["run", "--session", &id, "--resume-goal"])
        .output()
        .await
        .unwrap();
    assert_eq!(rejected.status.code(), Some(2), "{rejected:?}");
    let error: Value = serde_json::from_slice(&rejected.stdout).unwrap();
    assert_eq!(error["code"], "grants_changed");
    assert_eq!(fs::read(&path).unwrap(), bytes);
    // Even acknowledging an ordinary grants change cannot rewrite the
    // original verifier identity or silently change future spending.
    let override_attempt = invoke(&setup, &changed)
        .args(["run", "--session", &id, "--allow-grants-change", PROMPT])
        .output()
        .await
        .unwrap();
    assert!(!override_attempt.status.success());
    assert!(
        String::from_utf8_lossy(&override_attempt.stdout)
            .contains("goal verifier or cumulative budgets changed"),
        "{override_attempt:?}"
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let resumed = invoke(&setup, POLICY)
        .args(["run", "--session", &id, "--resume-goal"])
        .output()
        .await
        .unwrap();
    assert!(resumed.status.success(), "{resumed:?}");
    let after = assert_effects(&setup, 5);
    assert_eq!(
        goals::progress(&after).unwrap().unwrap().disposition,
        goals::Disposition::Verified
    );
    assert_eq!(model.requests.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn deadline_during_summary_records_timeout_without_another_working_request() {
    let mut steps = rounds();
    let mut delayed = ok(text_body("Arrived too late."));
    delayed.delay_ms = 12_000;
    steps.push(delayed);
    let model = start(steps).await;
    let dir = tempfile::tempdir().unwrap();
    let setup = fixture(
        dir.path(),
        &model,
        "max_turns=8\nmax_tool_calls=5\ndeadline_secs=2",
    );
    let out = tokio::time::timeout(
        Duration::from_secs(8),
        invoke(&setup, POLICY).args(["run", PROMPT]).output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!out.status.success(), "{out:?}");
    let records = assert_effects(&setup, 5);
    assert!(records
        .iter()
        .any(|r| matches!(r, Record::CompactionFinished { result }
        if result.status == "deadline_exceeded" && result.summary.is_none())));
    assert!(!records
        .iter()
        .any(|r| matches!(r, Record::CompactionUsed { .. })));
    assert_eq!(model.requests.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn successive_checkpoints_share_the_original_request_budget() {
    let mut steps = rounds();
    let write = steps.pop().unwrap();
    for id in ["fourth", "fifth"] {
        steps.push(proposed(id, "read_file", r#"{"path":"evidence.txt"}"#));
        steps.push(ok(text_body(
            "Collected more evidence. Write the requested result once.",
        )));
    }
    steps.push(write);
    steps.push(ok(text_body("Ready for verification.")));
    let model = start(steps).await;
    let dir = tempfile::tempdir().unwrap();
    let setup = fixture(dir.path(), &model, "max_turns=9\nmax_tool_calls=7");
    let out = invoke(&setup, POLICY)
        .args(["run", PROMPT])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let records = history(&setup);
    let goal = goals::progress(&records).unwrap().unwrap();
    assert_eq!(goal.disposition, goals::Disposition::Verified);
    assert_eq!(goal.requests_reserved, 9);
    assert_eq!(goal.tools_reserved, 6);
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r, Record::CompactionFinished { result }
        if result.status == "completed"))
            .count(),
        2
    );
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 9);
    for index in [4, 6] {
        let summary: Value = serde_json::from_str(&requests[index]).unwrap();
        assert!(summary.get("tools").is_none());
        assert!(requests[index + 1].contains(PROMPT));
    }
    assert_eq!(
        fs::read(setup.workspace().join("result.txt")).unwrap(),
        b"correct"
    );
}

#[tokio::test]
async fn invalid_checkpoint_budgets_fail_offline() {
    let model = start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let setup = fixture(dir.path(), &model, "max_context_bytes=8192");
    for bad in [
        POLICY.replace("4096", "1"),
        POLICY.replace("4096", "8192"),
        POLICY.replace("3072", "0"),
        POLICY.replace("3072", "8193"),
    ] {
        assert!(Config::load(&profile(&setup, &bad)).is_err());
    }
    assert!(Config::load(&profile(&setup, POLICY)).is_ok());
    assert!(model.requests.lock().unwrap().is_empty());
}
