//! Black-box tests for local observation of recorded lifecycle events.
mod common;

use common::*;
use serde_json::{json, Value};
use soulsteads_harness::{RunRequest, RunStatus};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::symlink;
use std::process::{Command, Output, Stdio};
use tokio_util::sync::CancellationToken;

fn cli(s: &Setup, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .arg("--config")
        .arg(s.config_path())
        .arg("--home")
        .arg(s.home())
        .args(args)
        .output()
        .unwrap()
}

fn page(s: &Setup, args: &[&str]) -> Value {
    let out = cli(s, args);
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[tokio::test]
async fn recorded_lifecycle_can_be_paged_without_exposing_model_or_tool_content() {
    let temp = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(calls_body(&[(
            "RAW_MODEL_CALL_ID",
            "read_file",
            r#"{"path":"PRIVATE_FILENAME"}"#,
        )])),
        ok(text_body("PRIVATE_FINAL_ANSWER")),
    ])
    .await;
    let mut s = Setup::new(temp.path(), &server.url);
    std::fs::write(
        s.workspace().join("PRIVATE_FILENAME"),
        "PRIVATE_TOOL_CONTENT",
    )
    .unwrap();
    let (engine, _) = s.engine();
    let outcome = engine
        .run(
            RunRequest {
                task: "PRIVATE_PROMPT".into(),
                session_id: None,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(outcome.status, RunStatus::Completed);
    let sid = &outcome.session_id;
    let journal = s.session_path(sid);
    let prior = std::fs::read(&journal).unwrap();
    let provider_extra = [
        "api_k", "ey_en", "v = '", "SOULS", "TEADS", "_OBSE", "RVE_T", "EST_A", "BSENT", "_8501",
        "'",
    ]
    .concat();
    s.provider_extra = &provider_extra;

    let first = page(&s, &["observe", sid, "--limit", "1"]);
    assert_eq!(first["version"], 1);
    assert_eq!(first["session_id"], sid.as_str());
    assert_eq!(first["stop"], "limit");
    assert_eq!(first["events"].as_array().unwrap().len(), 1);
    assert_eq!(first["events"][0]["kind"], "tool_result");
    assert_eq!(first["events"][0]["recorded_status"], "ok");
    assert_eq!(first["events"][0]["run_id"], outcome.run_id);
    assert!(first["events"][0]["attempt_id"].is_string());
    assert_eq!(first["events"][0]["checker"], false);
    let cursor = first["next_offset"].as_u64().unwrap().to_string();
    let second = page(&s, &["observe", sid, "--from-offset", &cursor]);
    assert_eq!(second["events"].as_array().unwrap().len(), 1);
    assert_eq!(second["events"][0]["kind"], "run_finished");
    assert_eq!(second["events"][0]["recorded_status"], "completed");
    assert_eq!(second["stop"], "end");
    let runs = page(&s, &["observe", sid, "--event", "run-finished"]);
    assert_eq!(runs["events"], second["events"]);
    for snapshot in [first, second, runs] {
        let view = snapshot.to_string();
        for prohibited in [
            "RAW_MODEL_CALL_ID",
            "PRIVATE_FILENAME",
            "PRIVATE_TOOL_CONTENT",
            "PRIVATE_PROMPT",
            "PRIVATE_FINAL_ANSWER",
        ] {
            assert!(!view.contains(prohibited));
        }
    }
    let end = prior.len().to_string();
    assert_eq!(
        page(&s, &["observe", sid, "--from-offset", &end])["events"],
        json!([])
    );
    let watch = cli(&s, &["watch", sid, "--run", &outcome.run_id]);
    assert!(watch.status.success(), "{watch:?}");
    let text = String::from_utf8(watch.stdout).unwrap();
    assert!(text.contains("Tool result: ok"));
    assert!(text.contains("Run finished: completed"));
    for prohibited in [
        "RAW_MODEL_CALL_ID",
        "PRIVATE_FILENAME",
        "PRIVATE_TOOL_CONTENT",
        "PRIVATE_PROMPT",
        "PRIVATE_FINAL_ANSWER",
    ] {
        assert!(!text.contains(prohibited));
    }
    assert_eq!(std::fs::read(journal).unwrap(), prior);
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

const SID: &str = "observe-session";
const UNUSED_PROVIDER: &str = "http://127.0.0.1:1/v1";

#[test]
fn observe_can_follow_one_run_in_a_multi_run_session() {
    let temp = tempfile::tempdir().unwrap();
    let s = Setup::new(temp.path(), UNUSED_PROVIDER);
    let a = "01234567-89ab-4cde-8123-456789abcdef";
    let b = "01234567-89ab-4cde-8123-456789abcdee";
    let tool = |run_id, attempt_id| {
        rec(
            "tool_result",
            json!({"run_id": run_id,
        "attempt_id": attempt_id, "call_id": "private",
        "status": "ok", "content": "private", "truncated": false}),
        )
    };
    let end = |run_id| {
        rec(
            "run_finished",
            json!({"run_id": run_id, "status": "completed"}),
        )
    };
    let journal = s.seed(
        SID,
        &[
            tool(a, "01234567-89ab-4cde-8123-456789abcdea"),
            end(a),
            tool(b, "01234567-89ab-4cde-8123-456789abcdeb"),
            end(b),
        ],
    );
    let prior = fs::read(&journal).unwrap();
    let first = page(&s, &["observe", SID, "--run", b, "--limit", "1"]);
    assert_eq!(first["events"].as_array().unwrap().len(), 1);
    assert_eq!(first["events"][0]["run_id"], b);
    assert_eq!(first["events"][0]["kind"], "tool_result");
    assert_eq!(first["stop"], "limit");
    let cursor = first["next_offset"].as_u64().unwrap().to_string();
    let rest = page(&s, &["observe", SID, "--run", b, "--from-offset", &cursor]);
    assert_eq!(rest["events"].as_array().unwrap().len(), 1);
    assert_eq!(rest["events"][0]["run_id"], b);
    assert_eq!(rest["events"][0]["kind"], "run_finished");
    let ending = page(&s, &["observe", SID, "--run", b, "--event", "run-finished"]);
    assert_eq!(ending, rest);
    assert_eq!(rest["next_offset"], prior.len());
    assert_eq!(rest["stop"], "end");
    assert_eq!(
        page(&s, &["observe", SID])["events"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    let absent = page(
        &s,
        &[
            "observe",
            SID,
            "--run",
            "01234567-89ab-4cde-8123-456789abcdff",
        ],
    );
    assert_eq!(absent["events"], json!([]));
    assert_eq!(absent["next_offset"], prior.len());
    assert_eq!(absent["stop"], "end");
    for malformed in [
        &b[..8],
        "01234567-89ab-4cde-0123-456789abcdee",
        "01234567-89AB-4CDE-8123-456789ABCDEE",
    ] {
        let e = assert_rejected(cli(&s, &["observe", "missing-session", "--run", malformed]));
        assert!(e.to_string().contains("canonical UUIDv4"));
    }
    assert_eq!(fs::read(journal).unwrap(), prior);
}

#[test]
fn malformed_run_filter_is_not_echoed_as_a_cli_option() {
    let temp = tempfile::tempdir().unwrap();
    let s = Setup::new(temp.path(), UNUSED_PROVIDER);
    let sentinel = "--private-non-uuid";
    let out = cli(&s, &["observe", SID, "--run", sentinel]);
    for stream in [&out.stdout, &out.stderr] {
        assert!(
            !String::from_utf8_lossy(stream).contains(sentinel),
            "{out:?}"
        );
    }
    assert!(assert_rejected(out)
        .to_string()
        .contains("canonical UUIDv4"));
    assert!(!s.home().exists());
}

fn append(path: &std::path::Path, bytes: &[u8]) {
    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

fn assert_rejected(out: Output) -> Value {
    assert!(!out.status.success(), "{out:?}");
    let error: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(error["events"].is_null(), "{error}");
    error
}

#[test]
fn incomplete_tail_is_not_consumed_and_complete_corrupt_rows_are_redacted() {
    let temp = tempfile::tempdir().unwrap();
    let s = Setup::new(temp.path(), UNUSED_PROVIDER);
    let journal = s.seed(SID, &[]);
    let before_tail = fs::metadata(&journal).unwrap().len();
    let row = rec(
        "run_finished",
        json!({
            "run_id": "PRIVATE_NONCANONICAL_ID", "status": "PRIVATE_UNKNOWN_STATUS",
            "reason": "PRIVATE_RUN_REASON"
        }),
    )
    .to_string();
    append(&journal, row.as_bytes());
    let pending = page(&s, &["observe", SID]);
    assert_eq!(pending["next_offset"], before_tail);
    assert_eq!(pending["stop"], "pending_tail");
    assert_eq!(pending["events"], json!([]));
    append(&journal, b"\n");
    let from = before_tail.to_string();
    let finished = page(&s, &["observe", SID, "--from-offset", &from]);
    assert_eq!(finished["events"].as_array().unwrap().len(), 1);
    assert_eq!(finished["events"][0]["run_id"], Value::Null);
    assert_eq!(finished["events"][0]["recorded_status"], "other");
    assert!(!finished.to_string().contains("PRIVATE_"));
    assert_eq!(finished["stop"], "end");
    assert_rejected(cli(
        &s,
        &[
            "observe",
            SID,
            "--from-offset",
            &(before_tail + 1).to_string(),
        ],
    ));
    for n in ["0", "101"] {
        assert_rejected(cli(&s, &["observe", SID, "--limit", n]));
    }
    append(&journal, b"{\"kind\":\"PRIVATE_BAD_RECORD\",\"ts_ms\":1}\n");
    let original = fs::read(&journal).unwrap();
    let error = assert_rejected(cli(&s, &["observe", SID, "--from-offset", &from]));
    assert!(error
        .to_string()
        .contains("invalid complete observation record"));
    assert!(!error.to_string().contains("PRIVATE_"));
    assert_eq!(fs::read(&journal).unwrap(), original);
    assert_eq!(fs::read_dir(journal.parent().unwrap()).unwrap().count(), 1);
}

#[test]
fn non_rfc_uuid_variant_is_not_exported_as_a_harness_id() {
    let temp = tempfile::tempdir().unwrap();
    let s = Setup::new(temp.path(), UNUSED_PROVIDER);
    let invalid = "01234567-89ab-4cde-0123-456789abcdef";
    s.seed(
        SID,
        &[rec(
            "tool_result",
            json!({
                "run_id": invalid, "attempt_id": invalid, "call_id": "PRIVATE_CALL",
                "status": "denied", "content": "PRIVATE_OUTPUT", "truncated": false
            }),
        )],
    );
    let seen = page(&s, &["observe", SID, "--event", "tool-result"]);
    let event = &seen["events"][0];
    assert_eq!(event["kind"], "tool_result");
    assert_eq!(event["recorded_status"], "denied");
    assert_eq!(event["run_id"], Value::Null);
    assert!(!event.as_object().unwrap().contains_key("attempt_id"));
}

#[test]
fn observation_refuses_links_and_foreign_headers() {
    let temp = tempfile::tempdir().unwrap();
    let s = Setup::new(temp.path(), UNUSED_PROVIDER);
    let journal = s.seed(SID, &[]);
    let external = temp.path().join("external-journal");
    fs::rename(&journal, &external).unwrap();
    let original = fs::read(&external).unwrap();
    symlink(&external, &journal).unwrap();
    assert_rejected(cli(&s, &["observe", SID]));
    fs::remove_file(&journal).unwrap();
    fs::hard_link(&external, &journal).unwrap();
    assert_rejected(cli(&s, &["observe", SID]));
    fs::remove_file(&journal).unwrap();
    assert_eq!(fs::read(&external).unwrap(), original);
    for mismatch in [
        json!({"session_id":"different-session"}),
        json!({"agent_id":"another-agent"}),
    ] {
        s.seed_with(SID, mismatch, &[]);
        assert_rejected(cli(&s, &["observe", SID]));
    }
    assert_rejected(cli(&s, &["observe", "../observe-session"]));
}

#[test]
fn scan_budget_advances_to_next_complete_record_boundary() {
    const MIB: usize = 1024 * 1024;
    let temp = tempfile::tempdir().unwrap();
    let s = Setup::new(temp.path(), UNUSED_PROVIDER);
    let journal = s.seed(SID, &[]);
    let large = rec(
        "run_finished",
        json!({"run_id": "legacy", "status": "failed", "reason": "x".repeat(5*MIB)}),
    );
    append(&journal, format!("{large}\n").as_bytes());
    let second_at = fs::metadata(&journal).unwrap().len();
    append(&journal, format!("{large}\n").as_bytes());
    let first = page(&s, &["observe", SID, "--event", "tool-result"]);
    assert_eq!(first["stop"], "scan_budget");
    assert_eq!(first["next_offset"], second_at);
    assert_eq!(first["events"], json!([]));
    let second = page(
        &s,
        &["observe", SID, "--from-offset", &second_at.to_string()],
    );
    assert_eq!(second["stop"], "end");
    assert_eq!(second["events"][0]["record_offset"], second_at);
    let over = fs::metadata(&journal).unwrap().len();
    append(&journal, &vec![b'x'; 8 * MIB + 1]);
    let out = assert_rejected(cli(
        &s,
        &["observe", SID, "--from-offset", &over.to_string()],
    ));
    assert!(out.to_string().contains("exceeds the 8 MiB window"));
}

#[test]
fn reconnectable_exact_run_catches_up_without_losing_or_repeating_terminal() {
    let temp = tempfile::tempdir().unwrap();
    let s = Setup::new(temp.path(), UNUSED_PROVIDER);
    let run = "01234567-89ab-4cde-8123-456789abcdef";
    let foreign = "01234567-89ab-4cde-8123-456789abcdee";
    let result = rec(
        "tool_result",
        json!({"run_id":run,"attempt_id":"01234567-89ab-4cde-8123-456789abcdea",
            "call_id":"private","status":"ok","content":"private","truncated":false}),
    );
    let journal = s.seed(SID, &[result]);
    let first = page(&s, &["observe", SID, "--run", run, "--reconnectable"]);
    assert_eq!(first["events"][0]["kind"], "tool_result");
    let cursor = first["next_cursor"].to_string();
    let good = || {
        [
            "observe",
            SID,
            "--run",
            run,
            "--reconnectable",
            "--cursor",
            &cursor,
        ]
    };
    let line = rec("run_finished", json!({"run_id":run,"status":"completed"}));
    let wire = serde_json::to_vec(&line).unwrap();
    let midpoint = wire.len() / 2;
    {
        let mut f = fs::OpenOptions::new().append(true).open(&journal).unwrap();
        f.write_all(&wire[..midpoint]).unwrap();
    }
    let paused = page(&s, &good());
    assert_eq!(paused["next_cursor"], first["next_cursor"]);
    assert_eq!(paused["events"], json!([]));
    assert_eq!(paused["stop"], "pending_tail");

    {
        let mut f = fs::OpenOptions::new().append(true).open(&journal).unwrap();
        f.write_all(&wire[midpoint..]).unwrap();
        f.write_all(b"\n").unwrap();
    }
    let terminal = page(&s, &good());
    assert_eq!(terminal["events"].as_array().unwrap().len(), 1);
    assert_eq!(terminal["events"][0]["kind"], "run_finished");
    assert_eq!(terminal["events"][0]["recorded_status"], "completed");
    let terminal_cursor = terminal["next_cursor"].to_string();
    let caught = page(
        &s,
        &[
            "observe",
            SID,
            "--run",
            run,
            "--reconnectable",
            "--cursor",
            &terminal_cursor,
        ],
    );
    assert_eq!(caught["events"], json!([]));
    assert!(!cli(
        &s,
        &[
            "observe",
            SID,
            "--run",
            foreign,
            "--reconnectable",
            "--cursor",
            &cursor
        ]
    )
    .status
    .success());
    assert!(!cli(
        &s,
        &[
            "observe",
            SID,
            "--run",
            run,
            "--reconnectable",
            "--cursor",
            "{}"
        ]
    )
    .status
    .success());
    let replacement = journal.with_extension("replacement");
    fs::copy(&journal, &replacement).unwrap();
    fs::rename(replacement, journal).unwrap();
    assert!(
        !cli(&s, &good()).status.success(),
        "a replaced journal expires the cursor"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_operator_can_cancel_only_the_selected_live_opted_in_run() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let d = tempfile::tempdir().unwrap();
    let (fake, other_received, release_other) = start_with_response_gate(
        vec![
            Step {
                status: 200,
                delay_ms: 30_000,
                body: text_body("too late"),
            },
            Step {
                status: 200,
                delay_ms: 0,
                body: text_body("other run completed"),
            },
        ],
        1,
    )
    .await;
    let mut setup = Setup::new(d.path(), &fake.url);
    setup.limits = "local_run_control = true";
    let conf = setup.config_path();
    let home = setup.home();
    async fn start_run(
        conf: &std::path::Path,
        home: &std::path::Path,
    ) -> (
        tokio::process::Child,
        tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        String,
        String,
    ) {
        let mut p = tokio::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        let mut child = p
            .arg("--config")
            .arg(conf)
            .arg("--home")
            .arg(home)
            .args(["run", "read-only fixture"])
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let started = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let line = lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("run ended before start");
                let event: Value = serde_json::from_str(&line).unwrap();
                if event["type"] == "run_started" {
                    return (
                        event["session_id"].as_str().unwrap().to_owned(),
                        event["run_id"].as_str().unwrap().to_owned(),
                    );
                }
            }
        })
        .await
        .unwrap();
        (child, lines, started.0, started.1)
    }
    let (mut selected, mut lines, sid, run) = start_run(&conf, &home).await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while fake.requests.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let (mut other, mut other_lines, other_sid, other_run) = start_run(&conf, &home).await;
    tokio::time::timeout(std::time::Duration::from_secs(3), other_received)
        .await
        .unwrap()
        .unwrap();
    let selected_journal = setup.session_path(&sid);
    let other_journal = setup.session_path(&other_sid);
    let selected_before = fs::read(&selected_journal).unwrap();
    let other_before = fs::read(&other_journal).unwrap();

    // Opening and closing a watcher leaves the admitted run and its journal alone.
    let watch = cli(&setup, &["watch", &sid, "--run", &run]);
    assert!(watch.status.success(), "{watch:?}");
    let watch_text = String::from_utf8(watch.stdout).unwrap();
    let cursor = watch_text
        .lines()
        .find_map(|line| line.strip_prefix("Reconnect cursor: "))
        .unwrap();
    assert!(!watch_text.contains("Run finished:"));
    assert!(!cli(&setup, &["cancel-run", &other_sid, &run])
        .status
        .success());
    assert!(!cli(&setup, &["cancel-run", &sid, &other_run])
        .status
        .success());
    assert_eq!(fs::read(&selected_journal).unwrap(), selected_before);
    assert_eq!(fs::read(&other_journal).unwrap(), other_before);
    assert!(other.try_wait().unwrap().is_none());
    assert!(cli(&setup, &["cancel-run", &sid, &run]).status.success());
    let a = tokio::time::timeout(std::time::Duration::from_secs(3), selected.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a.code(), Some(4));
    let mut tail = vec![];
    while let Some(line) = lines.next_line().await.unwrap() {
        tail.push(line);
    }
    assert!(tail
        .iter()
        .any(|line| line.contains("\"status\":\"cancelled\"")));
    assert!(!cli(&setup, &["cancel-run", &sid, &run]).status.success());
    let terminal_journal = fs::read(&selected_journal).unwrap();
    assert!(terminal_journal.starts_with(&selected_before));
    let followed = cli(&setup, &["watch", &sid, "--run", &run, "--cursor", cursor]);
    assert!(followed.status.success(), "{followed:?}");
    let followed_text = String::from_utf8(followed.stdout).unwrap();
    assert_eq!(followed_text.matches("Run finished: cancelled").count(), 1);
    assert!(!followed_text.contains("Reconnect cursor:"));
    assert_eq!(fs::read(&selected_journal).unwrap(), terminal_journal);
    assert_eq!(fs::read(&other_journal).unwrap(), other_before);
    assert!(other.try_wait().unwrap().is_none());
    assert_eq!(fake.requests.lock().unwrap().len(), 2);

    release_other.send(()).unwrap();
    assert!(other.wait().await.unwrap().success());
    let mut tail = vec![];
    while let Some(line) = other_lines.next_line().await.unwrap() {
        tail.push(line);
    }
    assert!(tail.iter().any(|line| line.contains("other run completed")));
}

#[test]
fn consumer_needs_private_explicit_scope_and_cannot_attach_elsewhere() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let s = Setup::new(temp.path(), UNUSED_PROVIDER);
    let path = temp.path().join("consumer.toml");
    let arg = path.to_str().unwrap();
    let run = "01234567-89ab-4cde-8123-456789abcdef";
    let other = "01234567-89ab-4cde-8123-456789abcdee";
    let journal = s.seed(
        SID,
        &[
            rec("run_finished", json!({"run_id": other, "status": "failed"})),
            rec(
                "run_finished",
                json!({"run_id": run, "status": "completed", "final_text": "PRIVATE_DATA"}),
            ),
        ],
    );
    let prior = fs::read(&journal).unwrap();
    let manifest = format!(
        "contract = 'soulsteads-harness/lifecycle'\nversion = 1\nagent_id = '{}'\nsession_id = '{SID}'\nrun_id = '{run}'\n",
        s.agent
    );
    let args = ["observe-consumer", "--declaration", arg];
    let no_arg = cli(&s, &["observe-consumer"]);
    assert!(!no_arg.status.success());
    assert!(no_arg.stdout.is_empty());
    assert_rejected(cli(&s, &args)); // no auto-discovery or undeclared attachment

    let write_manifest = |text: &str| {
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    };
    for bad in [
        manifest.replace("version = 1", "version = 2"),
        manifest.replace(&format!("agent_id = '{}'", s.agent), "agent_id = 'other'"),
        format!("{manifest}approval = true\n"),
        format!("{manifest}tools = ['exec']\n"),
        format!("{manifest}completion_evidence = 'claimed'\n"),
    ] {
        write_manifest(&bad);
        assert_rejected(cli(&s, &args));
    }
    write_manifest(&manifest);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert_rejected(cli(&s, &args));
    write_manifest(&manifest);
    let alias = temp.path().join("symlink.toml");
    symlink(&path, &alias).unwrap();
    assert_rejected(cli(
        &s,
        &["observe-consumer", "--declaration", alias.to_str().unwrap()],
    ));
    let page1 = page(&s, &args);
    assert_eq!(page1["version"], 1);
    assert_eq!(page1["events"].as_array().unwrap().len(), 1);
    assert_eq!(page1["events"][0]["run_id"], run);
    assert_eq!(page1["events"][0]["recorded_status"], "completed");
    assert!(!page1.to_string().contains("PRIVATE_DATA"));
    // Optional qualification of the separately executed example. Standard
    // Cargo tests do not acquire a dependency on a Python installation.
    if let Some(python) = std::env::var_os("HARNESS_LIFECYCLE_TEST_PYTHON") {
        use std::process::Stdio;
        let mut reader = Command::new(python)
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/examples/lifecycle_consumer.py"
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        serde_json::to_writer(reader.stdin.take().unwrap(), &page1).unwrap();
        let summary = reader.wait_with_output().unwrap();
        assert!(summary.status.success(), "{summary:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&summary.stdout).unwrap(),
            json!({"run_finished": 1})
        );
    }

    let cursor = page1["next_cursor"].to_string();
    write_manifest(&manifest.replace(run, other));
    assert_rejected(cli(&s, &[args[0], args[1], args[2], "--cursor", &cursor]));
    write_manifest(&manifest);
    assert_eq!(
        page(&s, &[args[0], args[1], args[2], "--cursor", &cursor])["events"],
        json!([])
    );
    let override_scope = cli(&s, &[args[0], args[1], args[2], "--run", other]);
    assert!(!override_scope.status.success());
    assert!(override_scope.stdout.is_empty());
    assert_eq!(fs::read(journal).unwrap(), prior);
}

#[test]
fn watch_reconnects_to_exact_run_without_replaying_rows_or_losing_its_terminal() {
    let temp = tempfile::tempdir().unwrap();
    let s = Setup::new(temp.path(), UNUSED_PROVIDER);
    let run = "01234567-89ab-4cde-8123-456789abcdef";
    let other = "01234567-89ab-4cde-8123-456789abcdee";
    let tool = rec(
        "tool_result",
        json!({"run_id":run, "attempt_id":"01234567-89ab-4cde-8123-456789abcdea",
               "call_id":"private", "status":"ok", "content":"private", "truncated":true}),
    );
    let journal = s.seed(SID, &[tool]);
    let first = cli(&s, &["watch", SID, "--run", run]);
    assert!(first.status.success(), "{first:?}");
    let first = String::from_utf8(first.stdout).unwrap();
    assert!(first.contains("Tool result: ok"));
    assert!(first.contains("truncated in journal"));
    assert!(first.contains("does not establish that the run is active or waiting"));
    let cursor = first
        .lines()
        .find_map(|line| line.strip_prefix("Reconnect cursor: "))
        .unwrap();
    assert!(
        !cli(&s, &["watch", SID, "--run", other, "--cursor", cursor])
            .status
            .success()
    );
    assert!(!cli(&s, &["watch", SID, "--run", run, "--wait-secs", "16"])
        .status
        .success());

    let foreign_finish = rec("run_finished", json!({"run_id":other,"status":"failed"}));
    append(&journal, &serde_json::to_vec(&foreign_finish).unwrap());
    append(&journal, b"\n");
    let terminal = rec(
        "run_finished",
        json!({"run_id":run, "status":"cancelled", "reason":"CONTROL_SENTINEL\u{1b}[2J"}),
    );
    let terminal = serde_json::to_vec(&terminal).unwrap();
    let midpoint = terminal.len() / 2;
    append(&journal, &terminal[..midpoint]);

    let resumed_args = ["watch", SID, "--run", run, "--cursor", cursor];
    let waiting = cli(&s, &resumed_args);
    assert!(waiting.status.success(), "{waiting:?}");
    let waiting = String::from_utf8(waiting.stdout).unwrap();
    assert!(!waiting.contains("Tool result:"));
    assert!(!waiting.contains("Run finished:"));

    let mut follower = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .arg("--config")
        .arg(s.config_path())
        .arg("--home")
        .arg(s.home())
        .args(resumed_args)
        .args(["--wait-secs", "3"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut follower_out = BufReader::new(follower.stdout.take().unwrap());
    let mut line = String::new();
    follower_out.read_line(&mut line).unwrap();
    assert!(line.contains("Watching run"));
    line.clear();
    follower_out.read_line(&mut line).unwrap();
    assert!(line.starts_with("Reconnect cursor: "));
    append(&journal, &terminal[midpoint..]);
    append(&journal, b"\n");
    let mut followed = String::new();
    follower_out.read_to_string(&mut followed).unwrap();
    assert!(follower.wait().unwrap().success());
    assert!(followed.contains("Run finished: cancelled"), "{followed}");
    let before = fs::read(&journal).unwrap();
    let complete = cli(&s, &resumed_args);
    assert!(complete.status.success(), "{complete:?}");
    let complete = String::from_utf8(complete.stdout).unwrap();
    assert!(complete.contains("Run finished: cancelled"));
    for hidden in [
        "Run finished: failed",
        "CONTROL_SENTINEL",
        "Reconnect cursor:",
        "Tool result:",
    ] {
        assert!(!complete.contains(hidden), "{complete}");
    }
    let fresh = cli(&s, &["watch", SID, "--run", run, "--wait-secs", "1"]);
    assert!(fresh.status.success(), "{fresh:?}");
    assert!(String::from_utf8(fresh.stdout)
        .unwrap()
        .contains("Run finished: cancelled"));
    assert_eq!(fs::read(journal).unwrap(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn approval_observation_resume_reports_owner_cancellation_without_execution() {
    use soulsteads_harness::policy::{ApprovalDecision, ApprovalRequest, Approver};
    use soulsteads_harness::{build_engine_with, EngineOptions};
    use std::sync::{Arc, Mutex};
    use tokio::sync::oneshot;

    struct Waiting(Mutex<Option<oneshot::Sender<ApprovalRequest>>>);
    #[async_trait::async_trait]
    impl Approver for Waiting {
        async fn approve(
            &self,
            request: &ApprovalRequest,
            _: &CancellationToken,
        ) -> ApprovalDecision {
            self.0
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(request.clone())
                .unwrap();
            std::future::pending().await
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let provider = start(vec![ok(calls_body(&[(
        "private-provider-call",
        "write_file",
        r#"{"path":"PRIVATE_CANCEL_PATH","content":"PRIVATE_CANCEL_CONTENT"}"#,
    )]))])
    .await;
    let mut setup = Setup::new(tmp.path(), &provider.url);
    setup.tools = &["write_file"];
    setup.grants_extra = "approval = {write_file = \"ask\"}";
    setup.extra_toml = "[observation]\napproval_waits = true";
    let (tx, rx) = oneshot::channel();
    let sink = Arc::new(soulsteads_harness::events::VecSink::default());
    let engine = build_engine_with(
        &setup.loaded(),
        &setup.home(),
        sink,
        EngineOptions {
            approver: Some(Arc::new(Waiting(Mutex::new(Some(tx))))),
            ..Default::default()
        },
    )
    .unwrap();
    let token = CancellationToken::new();
    let owner_token = token.clone();
    let owner = tokio::spawn(async move {
        engine
            .run(
                RunRequest {
                    task: "do not print this".into(),
                    session_id: None,
                    ack_interrupted: vec![],
                    allow_instruction_change: false,
                    allow_grants_change: false,
                },
                owner_token,
            )
            .await
            .unwrap()
    });
    let request = tokio::time::timeout(std::time::Duration::from_secs(8), rx)
        .await
        .unwrap()
        .unwrap();
    let sid = &request.session_id;
    let run = &request.run_id;
    let first = page(
        &setup,
        &[
            "observe",
            sid,
            "--run",
            run,
            "--reconnectable",
            "--include-approvals",
        ],
    );
    assert_eq!(first["approval_writer_sample"], "unknown");
    let events = first["events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "{first}");
    assert_eq!(events[0]["kind"], "approval_requested");
    assert_eq!(events[0]["attempt_id"], request.attempt_id);
    assert_eq!(events[0]["effect"], "mutating");
    for private in [
        "PRIVATE_CANCEL_PATH",
        "PRIVATE_CANCEL_CONTENT",
        "private-provider-call",
        "write_file",
    ] {
        assert!(!first.to_string().contains(private));
    }
    let ordinary = page(&setup, &["observe", sid, "--run", run, "--reconnectable"]);
    assert_eq!(ordinary["events"], json!([]));
    assert!(ordinary.get("approval_writer_sample").is_none());
    let cursor = first["next_cursor"].to_string();
    assert!(!cli(
        &setup,
        &[
            "observe",
            sid,
            "--run",
            run,
            "--reconnectable",
            "--cursor",
            &cursor
        ]
    )
    .status
    .success());
    token.cancel();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(8), owner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, RunStatus::Cancelled);
    let terminal = page(
        &setup,
        &[
            "observe",
            sid,
            "--run",
            run,
            "--reconnectable",
            "--include-approvals",
            "--cursor",
            &cursor,
        ],
    );
    assert_eq!(terminal["approval_writer_sample"], "unknown");
    let events = terminal["events"].as_array().unwrap();
    assert_eq!(events.len(), 3, "{terminal}");
    assert_eq!(events[0]["kind"], "approval_decision");
    assert_eq!(events[0]["attempt_id"], request.attempt_id);
    assert_eq!(events[0]["recorded_status"], "cancelled");
    let stats = page(&setup, &["stats", "--json"]);
    assert_eq!(stats["approval_waits"]["requests"], 1);
    assert_eq!(stats["approval_waits"]["measured"], 1);
    assert!(stats["approval_waits"]["total_ms"].is_number());
    assert!(!stats.to_string().contains(&request.attempt_id));
    assert!(!stats.to_string().contains("PRIVATE_CANCEL"));
    assert_eq!(events[2]["kind"], "run_finished");
    assert_eq!(events[2]["recorded_status"], "cancelled");
    assert!(!setup.workspace().join("PRIVATE_CANCEL_PATH").exists());
    let records = std::fs::read_to_string(setup.session_path(sid)).unwrap();
    assert!(!records.contains("\"kind\":\"tool_attempt\""));
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
}

#[test]
fn an_approval_request_without_a_writer_is_metadata_not_active_authority() {
    let tmp = tempfile::tempdir().unwrap();
    let setup = Setup::new(tmp.path(), UNUSED_PROVIDER);
    let run = "01234567-89ab-4cde-8123-456789abcdef";
    let attempt = "01234567-89ab-4cde-8123-456789abcdea";
    let source = setup.seed(
        SID,
        &[rec(
            "approval_requested",
            json!({"run_id":run,"attempt_id":attempt,"effect":"untrusted-control"}),
        )],
    );
    let before = fs::read(&source).unwrap();
    let result = page(
        &setup,
        &[
            "observe",
            SID,
            "--run",
            run,
            "--reconnectable",
            "--include-approvals",
        ],
    );
    assert_eq!(result["approval_writer_sample"], "unknown");
    assert_eq!(result["events"][0]["effect"], "unknown");
    let text = cli(&setup, &["watch", SID, "--run", run, "--include-approvals"]);
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("do not assume a live prompt"));
    assert!(!text.contains("untrusted-control"));
    assert!(!text.contains("Approval decision"));
    assert_eq!(fs::read(source).unwrap(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn approval_watch_does_not_contend_with_owner_admission() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command;
    let tmp = tempfile::tempdir().unwrap();
    let provider = start(vec![ok(text_body("first")), ok(text_body("resumed"))]).await;
    let setup = Setup::new(tmp.path(), &provider.url);
    let (engine, _) = setup.engine();
    let first = engine
        .run(
            RunRequest {
                task: "establish a real session".into(),
                session_id: None,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(first.status, RunStatus::Completed);
    let sid = &first.session_id;
    let journal = setup.session_path(sid);
    let before = fs::read(&journal).unwrap();
    let owner_lock = journal.with_extension("lock");
    let lock_before = fs::read(&owner_lock).unwrap();
    // An exact run without a finish keeps this reader polling, rather than
    // returning immediately on the prior completed run.
    let observed = "01234567-89ab-4cde-8123-456789abcdea";
    let mut watch = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .arg("--config")
        .arg(setup.config_path())
        .arg("--home")
        .arg(setup.home())
        .args([
            "watch",
            sid.as_str(),
            "--run",
            observed,
            "--include-approvals",
            "--wait-secs",
            "3",
        ])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(watch.stdout.take().unwrap()).lines();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(line) = reader.next_line().await.unwrap() {
            if line.starts_with("Reconnect cursor: ") {
                return;
            }
        }
        panic!("approval watch ended before catching up");
    })
    .await
    .unwrap();
    assert_eq!(fs::read(&journal).unwrap(), before);
    assert_eq!(fs::read(&owner_lock).unwrap(), lock_before);

    let resumed = engine
        .run(
            RunRequest {
                task: "resume while watch is polling".into(),
                session_id: Some(sid.clone()),
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(resumed.session_id, *sid);
    assert_eq!(resumed.status, RunStatus::Completed);
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
    while let Some(line) = reader.next_line().await.unwrap() {
        assert!(!line.contains("Run finished:"), "{line}");
    }
    assert!(watch.wait().await.unwrap().success());
}
