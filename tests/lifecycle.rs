//! B3/B5: explicit durable lifecycle records and one derived status per run.
mod common;
use common::*;
use serde_json::{json, Value};
use soulsteads_harness::{RunRequest, RunStatus};
use std::process::Command;
use tokio_util::sync::CancellationToken;

const BIN: &str = env!("CARGO_BIN_EXE_soulsteads-harness");

fn show(s: &Setup, sid: &str) -> Value {
    let cfg = s.config_path();
    let out = Command::new(BIN)
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "show",
            sid,
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn kinds(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["kind"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect()
}

fn req(task: &str) -> RunRequest {
    RunRequest {
        task: task.into(),
        session_id: None,
        ack_interrupted: vec![],
        allow_instruction_change: false,
        allow_grants_change: false,
    }
}

/// Admission and start are explicit, durable and ordered: `run_admitted`,
/// the user message, then `run_started`, all BEFORE the first model request.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_journals_admission_then_start_before_the_first_model_request() {
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![Step {
        delay_ms: 1500,
        status: 200,
        body: text_body("late"),
    }])
    .await;
    let s = Setup::new(d.path(), &fake.url);
    let (engine, _) = s.engine();
    let engine = std::sync::Arc::new(engine);
    let e2 = engine.clone();
    let h = tokio::spawn(async move { e2.run(req("hello"), CancellationToken::new()).await });
    // wait until the (slow) model request is in flight
    for _ in 0..100 {
        if !fake.requests.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
    let sid = std::fs::read_dir(s.home().join("agents/tester/sessions"))
        .unwrap()
        .flatten()
        .find_map(|e| {
            e.file_name()
                .to_string_lossy()
                .strip_suffix(".jsonl")
                .map(str::to_string)
        })
        .unwrap();
    let p = s.session_path(&sid);
    assert_eq!(
        kinds(&p),
        [
            "session_started",
            "run_admitted",
            "user_message",
            "run_started"
        ],
        "while the first model request is in flight"
    );
    let out = h.await.unwrap().unwrap();
    assert_eq!(out.status, RunStatus::Completed);
    assert_eq!(
        kinds(&p),
        [
            "session_started",
            "run_admitted",
            "user_message",
            "run_started",
            // provider-reported usage is journaled before the response is acted on
            "model_usage",
            "assistant_message",
            "run_finished"
        ]
    );
}

/// B5: while another process holds the session lock, `show` reports a live
/// writer and a tail in flux, not a torn tail; it never creates the lock file;
/// the run is `running`. Released, the same bytes are reported as torn.
#[test]
fn show_during_a_live_run_reports_the_writer_not_a_torn_tail() {
    use soulsteads_harness::journal::SessionStore;
    let d = tempfile::tempdir().unwrap();
    let s = Setup::new(d.path(), "http://127.0.0.1:9/v1");
    let sid = "b0000000-0000-0000-0000-000000000001";
    let p = s.seed(
        sid,
        &[
            rec("run_admitted", json!({"run_id": "r"})),
            rec("user_message", json!({"run_id": "r", "content": "t"})),
            rec("run_started", json!({"run_id": "r", "system_sha256": "x"})),
        ],
    );
    {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"{\"ts_ms\":1,\"kind\":\"assistant_mess")
            .unwrap();
    }
    let lock_path = p.with_extension("lock");
    let v = show(&s, sid);
    assert!(!lock_path.exists(), "show must not create the lock file");
    assert_eq!(v["writer_live"], false);
    assert_eq!(v["status"], "uncertain", "{v}");
    assert!(
        v["torn_tail"].is_object(),
        "no writer: it is a torn tail: {v}"
    );
    let before = std::fs::read(&p).unwrap();
    // a live writer: hold the real session lock (flock conflicts across processes)
    let store = SessionStore::new(&s.home(), "tester");
    let guard = store.lock(sid).unwrap();
    let v = show(&s, sid);
    assert_eq!(v["writer_live"], true, "{v}");
    assert_eq!(v["status"], "running", "{v}");
    assert_eq!(v["tail_in_flux"], true, "{v}");
    assert!(v["torn_tail"].is_null(), "must not report a torn tail: {v}");
    assert!(v["note"].as_str().unwrap().contains("in flux"), "{v}");
    assert_eq!(std::fs::read(&p).unwrap(), before, "show is read-only");
    drop(guard);
    let v = show(&s, sid);
    assert_eq!(v["writer_live"], false);
    assert!(v["torn_tail"].is_object(), "{v}");
}

/// `show` derives ONE status per run from the journal.
#[test]
fn show_derives_one_status_per_run_and_never_calls_an_unfinished_run_running_or_completed() {
    let d = tempfile::tempdir().unwrap();
    let s = Setup::new(d.path(), "http://127.0.0.1:9/v1");
    let user = |r: &str| rec("user_message", json!({"run_id": r, "content": "t"}));
    let admitted = |r: &str| rec("run_admitted", json!({"run_id": r}));
    let started = |r: &str| rec("run_started", json!({"run_id": r, "system_sha256": "x"}));
    let fin = |r: &str, st: &str, why: Value| {
        rec(
            "run_finished",
            json!({"run_id": r, "status": st, "reason": why}),
        )
    };
    let cases: Vec<(&str, Vec<Value>, &str, &str)> = vec![
        // (session id, records, expected status, expected engine_status)
        (
            "a0000000-0000-0000-0000-000000000001",
            vec![
                admitted("r"),
                user("r"),
                started("r"),
                fin("r", "completed", json!(null)),
            ],
            "completed",
            "completed",
        ),
        (
            "a0000000-0000-0000-0000-000000000002",
            vec![
                admitted("r"),
                user("r"),
                started("r"),
                fin("r", "failed", json!("provider error (x)")),
            ],
            "failed",
            "failed",
        ),
        (
            "a0000000-0000-0000-0000-000000000003",
            vec![
                admitted("r"),
                user("r"),
                started("r"),
                fin("r", "cancelled", json!("cancelled")),
            ],
            "cancelled",
            "cancelled",
        ),
        (
            "a0000000-0000-0000-0000-000000000004",
            vec![
                admitted("r"),
                user("r"),
                started("r"),
                fin("r", "timed_out", json!("deadline_exceeded")),
            ],
            "failed",
            "timed_out",
        ),
        (
            "a0000000-0000-0000-0000-000000000005",
            vec![
                admitted("r"),
                user("r"),
                started("r"),
                fin("r", "uncertain", json!("x")),
            ],
            "uncertain",
            "uncertain",
        ),
        // admission, no terminal record, no live process: UNCERTAIN (interrupted)
        (
            "a0000000-0000-0000-0000-000000000006",
            vec![admitted("r"), user("r"), started("r")],
            "uncertain",
            "none",
        ),
        // admitted but never started, no live process: also uncertain
        (
            "a0000000-0000-0000-0000-000000000007",
            vec![admitted("r"), user("r")],
            "uncertain",
            "none",
        ),
        // LEGACY (0.1.0 builds up to 9e5a80c): no run_admitted record
        (
            "a0000000-0000-0000-0000-000000000008",
            vec![started("r"), user("r"), fin("r", "completed", json!(null))],
            "completed",
            "completed",
        ),
        (
            "a0000000-0000-0000-0000-000000000009",
            vec![started("r"), user("r")],
            "uncertain",
            "none",
        ),
    ];
    for (sid, recs, want, want_engine) in cases {
        s.seed(sid, &recs);
        let v = show(&s, sid);
        assert_eq!(v["status"], want, "{sid}: {v}");
        assert_eq!(v["runs"][0]["status"], want, "{sid}: {v}");
        assert_eq!(v["runs"][0]["engine_status"], want_engine, "{sid}: {v}");
        assert_eq!(v["writer_live"], false);
        let legacy = !recs.iter().any(|r| r["kind"] == "run_admitted");
        assert_eq!(v["runs"][0]["legacy_no_admission_record"], legacy, "{sid}");
    }
    // an unresolved attempt: interrupted with unknown effect
    let sid = "a0000000-0000-0000-0000-000000000010";
    s.seed(
        sid,
        &[
            admitted("r"),
            user("r"),
            started("r"),
            rec(
                "assistant_message",
                json!({"run_id":"r","content":null,"tool_calls":[{"id":"c","name":"write_file","arguments":"{}"}],"attempt_ids":["att-1"]}),
            ),
            rec(
                "tool_attempt",
                json!({"run_id":"r","attempt_id":"att-1","call_id":"c","name":"write_file","arguments":"{}","effect":"mutating"}),
            ),
        ],
    );
    let v = show(&s, sid);
    assert_eq!(v["status"], "uncertain", "{v}");
    assert_eq!(v["runs"][0]["unknown_effect_attempts"], json!(["att-1"]));
    assert_eq!(v["interrupted_attempts"][0]["attempt_id"], "att-1");
}

/// A lock file that exists but cannot be opened (mode 000): `show` exits with a
/// structured error that names the cause and the path's role; it neither crashes
/// nor reports a status it could not establish.
#[test]
fn show_with_an_unreadable_lock_file_is_a_structured_error_naming_the_cause() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let s = Setup::new(d.path(), "http://127.0.0.1:9/v1");
    let sid = "b0000000-0000-0000-0000-000000000077";
    let p = s.seed(sid, &[]);
    let lock = p.with_extension("lock");
    std::fs::write(&lock, "123").unwrap();
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o000)).unwrap();
    let cfg = s.config_path();
    let out = Command::new(BIN)
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "show",
            sid,
        ])
        .output()
        .unwrap();
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_ne!(out.status.code(), Some(0), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON object ({e}): {out:?}"));
    assert_eq!(v["code"], "lock_unreadable", "{v}");
    let msg = v["message"].as_str().unwrap();
    assert!(
        msg.contains("Permission denied") || msg.contains("permission"),
        "{msg}"
    );
    assert!(msg.contains("lock"), "{msg}");
}
