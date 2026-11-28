//! The interactive terminal surface (`chat`) and explicit per-invocation
//! selection (`--model`, `--workspace`). The binary is driven as a real
//! process; the model is the scripted fake provider (supplements live proof).
mod common;

use common::*;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
}

/// Run the binary in a NEW session (no controlling terminal), feeding `stdin`.
fn run_detached(args: &[&str], stdin: &str) -> std::process::Output {
    let mut c = bin();
    c.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = c.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn journal(s: &Setup, sid: &str) -> Vec<serde_json::Value> {
    std::fs::read_to_string(s.session_path(sid))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn session_from_stderr(stderr: &str) -> String {
    stderr
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("session: "))
        .expect("session line")
        .trim()
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_runs_several_turns_on_one_session_with_readable_progress() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "edit_file",
            r#"{"path":"a.txt","old_string":"one","new_string":"two"}"#,
        )])),
        ok(text_body("first answer")),
        ok(text_body("second answer")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["read_file", "edit_file"];
    let ws = s.workspace();
    std::fs::write(ws.join("a.txt"), "one\n").unwrap();
    let cfg = s.config_path();
    let out = run_detached(
        &[
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "chat",
        ],
        "change one to two\n/session\nwhat did you change?\n/exit\n",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stdout.contains("first answer"), "{stdout}");
    assert!(stdout.contains("second answer"), "{stdout}");
    assert!(stderr.contains("[tool] edit_file a.txt"), "{stderr}");
    assert!(
        stderr.contains("[result] edit_file ok: replaced 1 occurrence"),
        "{stderr}"
    );
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "two\n");
    let sid = session_from_stderr(&stderr);
    let j = journal(&s, &sid);
    let users: Vec<_> = j
        .iter()
        .filter(|r| r["kind"] == "user_message")
        .map(|r| r["content"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(users, vec!["change one to two", "what did you change?"]);
    // The second turn's model request carried the first turn's history.
    let reqs = srv.requests.lock().unwrap().clone();
    assert!(reqs[2].contains("first answer"), "{}", reqs[2]);
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_compact_checkpoints_existing_history_without_starting_a_turn() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "read",
            "read_file",
            r#"{"path":"notes.txt"}"#,
        )])),
        ok(text_body("first answer")),
        ok(calls_body(&[(
            "recent",
            "read_file",
            r#"{"path":"recent.txt"}"#,
        )])),
        ok(text_body("second answer")),
        ok(text_body(
            "Checkpoint canary: the source outlined the earlier decision.",
        )),
        ok(text_body("continued answer")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let ws = s.workspace();
    let source = "old-only-marker\n".repeat(300);
    std::fs::write(ws.join("notes.txt"), &source).unwrap();
    std::fs::write(ws.join("recent.txt"), "recent note").unwrap();
    let cfg = s.config_path();
    let home = s.home();
    let base = [
        "--config",
        cfg.to_str().unwrap(),
        "--home",
        home.to_str().unwrap(),
    ];
    let out = run_detached(
        &[&base[..], &["chat"]].concat(),
        "/compact\nRead the notes.\n/compact\nThe decision is still pending.\n/compact extra\n/compact\n/exit\n",
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("[context] no session yet"), "{stderr}");
    assert!(stderr.contains("usage: /compact"), "{stderr}");
    assert!(stderr.contains("no useful complete prefix"), "{stderr}");
    assert!(stderr.contains("[context] compacted"), "{stderr}");
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "first answer\nsecond answer\n"
    );
    let sid = session_from_stderr(&stderr);
    let before = std::fs::read(s.session_path(&sid)).unwrap();
    let out = run_detached(
        &[&base[..], &["chat", "--session", &sid]].concat(),
        "Continue the same task.\n/exit\n",
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(std::fs::read(s.session_path(&sid))
        .unwrap()
        .starts_with(&before));
    assert_eq!(
        std::fs::read_to_string(ws.join("notes.txt")).unwrap(),
        source
    );
    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 6, "only one tool-free compaction request");
    let request: serde_json::Value = serde_json::from_str(&requests[4]).unwrap();
    assert!(request.get("tools").is_none());
    assert_eq!(request["max_tokens"], 1024);
    assert!(requests[4].contains("old-only-marker"));
    assert!(requests[5].contains("Checkpoint canary"));
    assert!(!requests[5].contains("old-only-marker"));
    let j = journal(&s, &sid);
    let finished: Vec<_> = j
        .iter()
        .filter(|r| r["kind"] == "compaction_finished")
        .collect();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0]["result"]["status"], "completed");
    assert_eq!(j.iter().filter(|r| r["kind"] == "run_started").count(), 3);
    assert!(j.iter().all(
        |r| r["kind"] != "user_message" || !r["content"].as_str().unwrap().contains("/compact")
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_compact_refusal_leaves_acknowledgement_for_the_next_turn() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "read",
            "read_file",
            r#"{"path":"note.txt"}"#,
        )])),
        ok(text_body("first answer")),
        ok(text_body("resumed answer")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    std::fs::write(s.workspace().join("note.txt"), "untouched").unwrap();
    let cfg = s.config_path();
    let home = s.home();
    let base = [
        "--config",
        cfg.to_str().unwrap(),
        "--home",
        home.to_str().unwrap(),
        "chat",
    ];
    let first = run_detached(&base, "Read the note.\n/exit\n");
    assert!(first.status.success(), "{first:?}");
    let sid = session_from_stderr(&String::from_utf8_lossy(&first.stderr));
    let mut rows = journal(&s, &sid);
    let result = rows
        .iter()
        .position(|r| r["kind"] == "tool_result")
        .unwrap();
    let attempt = rows[result]["attempt_id"].as_str().unwrap().to_owned();
    // Reproduce an interruption after the attempt was recorded, before its result.
    rows.truncate(result);
    let before = rows.iter().map(|r| format!("{r}\n")).collect::<String>();
    std::fs::write(s.session_path(&sid), &before).unwrap();
    let out = run_detached(
        &[&base[..], &["--session", &sid]].concat(),
        &format!("/ack {attempt}\n/compact\nContinue without replay.\n/exit\n"),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("[context] session_invalid:")
                && line.contains("context compact refuses interrupted")),
        "{stderr}"
    );
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(out.stdout, b"resumed answer\n");
    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].contains("Continue without replay."));
    let rows = journal(&s, &sid);
    assert!(rows
        .iter()
        .all(|r| !r["kind"].as_str().unwrap().starts_with("compaction_")));
    let attempts = rows.iter().filter(|r| r["kind"] == "tool_attempt").count();
    assert_eq!(attempts, 1, "acknowledgement never replays the attempt");
    assert!(rows.iter().any(|r| r["kind"] == "tool_result"
        && r["attempt_id"] == attempt
        && r["status"] == "uncertain"));
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_without_a_terminal_denies_ask_tools_fail_closed() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "run_command",
            r#"{"argv":["sh","-c","touch ran"]}"#,
        )])),
        ok(text_body("could not run it")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["read_file", "run_command"];
    s.extra_toml = "[commands]\nsandbox = \"none\"\nallow = [[\"sh\"]]\nenv_pass = [\"PATH\"]\n";
    let ws = s.workspace();
    let cfg = s.config_path();
    let out = run_detached(
        &[
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "chat",
        ],
        "run it\n",
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("[approval] run_command: deny (no_tty)"),
        "{stderr}"
    );
    assert!(!ws.join("ran").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_continues_an_existing_session_in_a_fresh_process() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("remembered A")), ok(text_body("B"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let cfg = s.config_path();
    let home = s.home();
    let base = [
        "--config",
        cfg.to_str().unwrap(),
        "--home",
        home.to_str().unwrap(),
    ];
    let out1 = run_detached(&[&base[..], &["chat"]].concat(), "the word is ZEBRA-41\n");
    let sid = session_from_stderr(&String::from_utf8_lossy(&out1.stderr));
    let out2 = run_detached(
        &[&base[..], &["chat", "--session", &sid]].concat(),
        "what was the word?\n",
    );
    assert_eq!(out2.status.code(), Some(0));
    let reqs = srv.requests.lock().unwrap().clone();
    assert!(reqs[1].contains("ZEBRA-41"), "{}", reqs[1]);
    assert_eq!(
        session_from_stderr(&String::from_utf8_lossy(&out2.stderr)),
        sid
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn model_and_workspace_selection_are_explicit_and_only_narrow() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "write_file",
            r#"{"path":"x.txt","content":"in sub"}"#,
        )])),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let ws = s.workspace();
    std::fs::create_dir_all(ws.join("sub")).unwrap();
    let cfg = s.config_path();
    let sub = ws.join("sub");
    let out = run_detached(
        &[
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "run",
            "--model",
            "other-model",
            "--workspace",
            sub.to_str().unwrap(),
            "write it",
        ],
        "",
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(sub.join("x.txt").exists());
    assert!(!ws.join("x.txt").exists());
    let req0 = srv.requests.lock().unwrap()[0].clone();
    assert!(req0.contains("\"model\":\"other-model\""), "{req0}");
    // Outside the granted workspace: refused before anything runs.
    let out = run_detached(
        &[
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "run",
            "--workspace",
            d.path().to_str().unwrap(),
            "write it",
        ],
        "",
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stdout).contains("outside the workspace"));
}

/// `run --format text` keeps its contract with `provider.stream = true`: the
/// final answer is on stdout (streamed fragments are progress on stderr), and
/// a failing command's progress line shows its exit status, not the argv.
#[tokio::test(flavor = "multi_thread")]
async fn text_format_with_streaming_prints_the_answer_on_stdout_and_exit_status() {
    let d = tempfile::tempdir().unwrap();
    let chunk = |delta: serde_json::Value, fin: Option<&str>| serde_json::json!({"choices":[{"index":0,"delta":delta,"finish_reason":fin}]});
    let srv = start(vec![
        ok(sse(&[
            chunk(
                serde_json::json!({"tool_calls":[{"index":0,"id":"c1","function":{"name":"run_command","arguments":"{\"argv\":[\"sh\",\"-c\",\"echo boom; exit 3\"]}"}}]}),
                Some("tool_calls"),
            ),
        ])),
        ok(sse(&[
            chunk(serde_json::json!({"content":"Final "}), None),
            chunk(serde_json::json!({"content":"answer."}), Some("stop")),
        ])),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["read_file", "run_command"];
    s.grants_extra = "approval = { run_command = \"allow\" }";
    s.extra_toml = "[commands]\nsandbox = \"none\"\nallow = [[\"sh\"]]\nenv_pass = [\"PATH\"]\n";
    let cfg = s.config_path();
    let t = std::fs::read_to_string(&cfg).unwrap().replacen(
        "[provider]\n",
        "[provider]\nstream = true\n",
        1,
    );
    std::fs::write(&cfg, t).unwrap();
    let out = run_detached(
        &[
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "run",
            "--format",
            "text",
            "go",
        ],
        "",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(stdout.trim(), "Final answer.", "stdout={stdout:?}");
    assert!(
        stderr.contains("[result] run_command error: exit: 3"),
        "{stderr}"
    );
}
