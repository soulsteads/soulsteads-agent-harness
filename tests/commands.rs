//! `run_command`: operator-granted subprocess execution (formatter, compiler,
//! tests). Explicit grant + `[commands]` table + a DECLARED sandbox mode
//! (`landlock` = kernel-enforced write/TCP boundary, `none` = trusted and
//! unconfined); argv allowlist (no shell); default approval `ask`; cleared
//! environment; bounded output; deadline and cancellation kill the process
//! group. Driven through the real engine with the scripted fake provider.
mod common;

use common::*;
use soulsteads_harness::config::Config;
use soulsteads_harness::events::{Event, VecSink};
use soulsteads_harness::{build_engine, Engine, RunOutcome, RunRequest, RunStatus};
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn req(task: &str) -> RunRequest {
    RunRequest {
        task: task.into(),
        session_id: None,
        ack_interrupted: vec![],
        allow_instruction_change: false,
        allow_grants_change: false,
    }
}

async fn run(e: &Engine) -> RunOutcome {
    e.run(req("go"), CancellationToken::new()).await.unwrap()
}

fn results(sink: &VecSink) -> Vec<(String, String)> {
    sink.events()
        .into_iter()
        .filter_map(|e| match e.event {
            Event::ToolResult { status, output, .. } => Some((status, output)),
            _ => None,
        })
        .collect()
}

fn cmd(argv: &[&str]) -> String {
    serde_json::json!({ "argv": argv }).to_string()
}

const TOOLS: &[&str] = &["read_file", "write_file", "list_dir", "run_command"];

/// A setup granting run_command with the given `[commands]` body and
/// `run_command` approval `allow` unless `approval` overrides it.
fn setup<'a>(dir: &'a Path, url: &'a str, commands: &'a str, grants_extra: &'a str) -> Setup<'a> {
    let mut s = Setup::new(dir, url);
    s.tools = TOOLS;
    s.grants_extra = grants_extra;
    s.extra_toml = commands;
    s
}

const ALLOW: &str = "approval = { run_command = \"allow\" }";

fn none_cfg(extra: &str) -> String {
    format!("[commands]\nsandbox = \"none\"\nallow = [[\"sh\"], [\"python3\"]]\nenv_pass = [\"PATH\"]\n{extra}")
}

fn pid_alive(pid: i32) -> bool {
    // A zombie is not "alive" for our purpose (it has exited).
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => {
            let state = s.rsplit(')').next().unwrap_or("").trim_start();
            !state.starts_with('Z') && !state.starts_with('X')
        }
        Err(_) => false,
    }
}

#[test]
fn config_requires_commands_table_and_explicit_sandbox() {
    let d = tempfile::tempdir().unwrap();
    let load = |extra: &str| {
        let mut s = Setup::new(d.path(), "http://127.0.0.1:9/v1");
        s.tools = TOOLS;
        s.extra_toml = extra;
        let p = d.path().join("c.toml");
        std::fs::write(&p, s.toml()).unwrap();
        Config::load(&p)
    };
    let e = load("").unwrap_err();
    assert!(e.to_string().contains("[commands]"), "{e}");
    let e = load("[commands]\nallow = [[\"sh\"]]\n").unwrap_err();
    assert!(e.to_string().contains("sandbox"), "{e}");
    assert!(load("[commands]\nsandbox = \"bogus\"\nallow = [[\"sh\"]]\n").is_err());
    let e = load("[commands]\nsandbox = \"none\"\nallow = []\n").unwrap_err();
    assert!(e.to_string().contains("allow"), "{e}");
    assert!(load("[commands]\nsandbox = \"none\"\nallow = [[\"\"]]\n").is_err());
    load(&none_cfg("")).unwrap();
}

#[tokio::test]
async fn default_approval_is_ask_so_without_an_approver_nothing_runs() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "run_command",
            &cmd(&["sh", "-c", "touch ran"]),
        )])),
        ok(text_body("done")),
    ])
    .await;
    let cfg = none_cfg("");
    let s = setup(d.path(), &srv.url, &cfg, "");
    let ws = s.workspace();
    let (e, sink) = s.engine();
    assert_eq!(e.policy.approval_mode("run_command").as_str(), "ask");
    run(&e).await;
    assert_eq!(results(&sink)[0].0, "denied");
    assert!(!ws.join("ran").exists());
}

#[tokio::test]
async fn runs_allowed_argv_reports_exit_code_and_both_streams() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            (
                "c1",
                "run_command",
                &cmd(&["sh", "-c", "echo out-line; echo err-line >&2; exit 3"]),
            ),
            ("c2", "run_command", &cmd(&["sh", "-c", "pwd"])),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let cfg = none_cfg("");
    let s = setup(d.path(), &srv.url, &cfg, ALLOW);
    let ws = s.workspace().canonicalize().unwrap();
    let (e, sink) = s.engine();
    let o = run(&e).await;
    assert_eq!(o.status, RunStatus::Completed);
    let r = results(&sink);
    assert_eq!(r[0].0, "error", "{r:?}");
    assert!(r[0].1.contains("exit: 3"), "{r:?}");
    assert!(r[0].1.contains("out-line"), "{r:?}");
    assert!(r[0].1.contains("err-line"), "{r:?}");
    assert!(r[0].1.contains("sandbox: none"), "{r:?}");
    assert_eq!(r[1].0, "ok", "{r:?}");
    assert!(r[1].1.contains("exit: 0"), "{r:?}");
    assert!(r[1].1.contains(&ws.display().to_string()), "{r:?}");
}

#[tokio::test]
async fn argv_outside_the_allowlist_and_bad_cwd_are_refused_without_running() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            ("c1", "run_command", &cmd(&["touch", "ran1"])),
            (
                "c2",
                "run_command",
                r#"{"argv":["sh","-c","touch ran2"],"cwd":"../"}"#,
            ),
            (
                "c3",
                "run_command",
                r#"{"argv":["sh","-c","touch ran3"],"cwd":"link"}"#,
            ),
            ("c4", "run_command", r#"{"argv":[]}"#),
            (
                "c5",
                "run_command",
                r#"{"argv":["sh","-c","touch ran5"],"cwd":"sub"}"#,
            ),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let cfg = "[commands]\nsandbox = \"none\"\nallow = [[\"sh\", \"-c\"]]\nenv_pass = [\"PATH\"]\n";
    let s = setup(d.path(), &srv.url, cfg, ALLOW);
    let ws = s.workspace();
    std::fs::create_dir_all(ws.join("sub")).unwrap();
    let elsewhere = d.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, ws.join("link")).unwrap();
    let (e, sink) = s.engine();
    run(&e).await;
    let r = results(&sink);
    assert_eq!(r[0].0, "denied", "{r:?}");
    assert!(r[0].1.contains("allow"), "{r:?}");
    assert_eq!(r[1].0, "denied", "{r:?}");
    assert_eq!(r[2].0, "denied", "{r:?}");
    assert_ne!(r[3].0, "ok", "{r:?}");
    assert_eq!(r[4].0, "ok", "{r:?}");
    assert!(!ws.join("ran1").exists());
    assert!(!d.path().join("ran2").exists());
    assert!(!elsewhere.join("ran3").exists());
    assert!(ws.join("sub/ran5").exists());
}

#[tokio::test]
async fn environment_is_cleared_except_declared_variables() {
    std::env::set_var("SOULSTEADS_TEST_SECRET_X", "leak-me");
    std::env::set_var("SOULSTEADS_TEST_PASS_Y", "passed-y");
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "run_command",
            &cmd(&[
                "sh",
                "-c",
                "echo \"[$SOULSTEADS_TEST_SECRET_X][$SOULSTEADS_TEST_PASS_Y][$LIT]\"",
            ]),
        )])),
        ok(text_body("done")),
    ])
    .await;
    let cfg = "[commands]\nsandbox = \"none\"\nallow = [[\"sh\"]]\nenv_pass = [\"PATH\", \"SOULSTEADS_TEST_PASS_Y\"]\nenv = { LIT = \"lit-z\" }\n";
    let s = setup(d.path(), &srv.url, cfg, ALLOW);
    let (e, sink) = s.engine();
    run(&e).await;
    let r = results(&sink);
    assert!(r[0].1.contains("[][passed-y][lit-z]"), "{r:?}");
    assert!(!r[0].1.contains("leak-me"), "{r:?}");
}

#[tokio::test]
async fn command_timeout_kills_the_whole_process_group() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "run_command",
            &cmd(&[
                "sh",
                "-c",
                "sleep 30 & echo $! > bg.pid; echo started; sleep 30",
            ]),
        )])),
        ok(text_body("done")),
    ])
    .await;
    let cfg = none_cfg("timeout_secs = 1\n");
    let s = setup(d.path(), &srv.url, &cfg, ALLOW);
    let ws = s.workspace();
    let (e, sink) = s.engine();
    let t0 = std::time::Instant::now();
    let o = run(&e).await;
    assert!(t0.elapsed().as_secs() < 15, "{:?}", t0.elapsed());
    assert_eq!(o.status, RunStatus::Completed);
    let r = results(&sink);
    assert_eq!(r[0].0, "error", "{r:?}");
    assert!(r[0].1.contains("timed out"), "{r:?}");
    assert!(r[0].1.contains("started"), "{r:?}");
    let bg: i32 = std::fs::read_to_string(ws.join("bg.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!pid_alive(bg), "background child {bg} survived the timeout");
}

#[tokio::test]
async fn cancellation_mid_command_kills_the_group_and_leaves_the_attempt_unknown() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(calls_body(&[(
        "c1",
        "run_command",
        &cmd(&["sh", "-c", "sleep 30 & echo $! > bg.pid; sleep 30"]),
    )]))])
    .await;
    let cfg = none_cfg("");
    let s = setup(d.path(), &srv.url, &cfg, ALLOW);
    let ws = s.workspace();
    let (e, sink) = s.engine();
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    let pidfile = ws.join("bg.pid");
    let p2 = pidfile.clone();
    tokio::spawn(async move {
        for _ in 0..100 {
            if std::fs::read_to_string(&p2).is_ok_and(|s| s.ends_with('\n')) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        c2.cancel();
    });
    let o = e.run(req("go"), cancel).await.unwrap();
    assert_eq!(o.status, RunStatus::Cancelled, "{o:?}");
    assert!(sink
        .events()
        .iter()
        .any(|e| matches!(e.event, Event::ToolInterrupted { .. })));
    let bg: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(
        !pid_alive(bg),
        "background child {bg} survived cancellation"
    );
    // The attempt has no result: a resume must refuse until acknowledged.
    let shown = e.store.inspect(&o.session_id).unwrap();
    assert_eq!(shown.dangling.len(), 1);
}

#[tokio::test]
async fn large_output_is_bounded_keeping_head_and_tail() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "run_command",
            &cmd(&[
                "sh",
                "-c",
                "echo FIRST-LINE; i=0; while [ $i -lt 20000 ]; do echo filler-$i; i=$((i+1)); done; echo LAST-LINE",
            ]),
        )])),
        ok(text_body("done")),
    ])
    .await;
    let cfg = none_cfg("max_output_bytes = 4096\n");
    let s = setup(d.path(), &srv.url, &cfg, ALLOW);
    let (e, sink) = s.engine();
    run(&e).await;
    let r = results(&sink);
    assert_eq!(r[0].0, "ok", "{r:?}");
    assert!(r[0].1.contains("FIRST-LINE"));
    assert!(r[0].1.contains("LAST-LINE"));
    assert!(r[0].1.contains("omitted"));
    assert!(r[0].1.len() < 6000, "{}", r[0].1.len());
}

fn landlock_cfg(writable: &Path, network: bool) -> String {
    format!(
        "[commands]\nsandbox = \"landlock\"\nallow = [[\"sh\"], [\"python3\"]]\nenv_pass = [\"PATH\"]\nwritable = [\"{}\"]\nnetwork = {network}\n",
        writable.display()
    )
}

#[tokio::test]
async fn landlock_confines_writes_to_the_workspace_and_declared_paths() {
    if soulsteads_harness::sandbox::landlock_abi().is_none() {
        // Fail closed: a landlock config must be refused where unavailable.
        let d = tempfile::tempdir().unwrap();
        let w = d.path().join("w");
        std::fs::create_dir_all(&w).unwrap();
        let cfg = landlock_cfg(&w, false);
        let s = setup(d.path(), "http://127.0.0.1:9/v1", &cfg, ALLOW);
        let p = s.config_path();
        let loaded = Config::load(&p).unwrap();
        assert!(build_engine(&loaded, &s.home(), Arc::new(VecSink::default())).is_err());
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let outside = d.path().join("outside");
    let extra = d.path().join("extra");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(&extra).unwrap();
    let script = format!(
        "echo in > inside.txt; echo x > {o}/escape.txt; echo e > {x}/extra.txt; echo done",
        o = outside.display(),
        x = extra.display()
    );
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "run_command",
            &cmd(&["sh", "-c", &script]),
        )])),
        ok(text_body("done")),
    ])
    .await;
    let cfg = landlock_cfg(&extra, false);
    let s = setup(d.path(), &srv.url, &cfg, ALLOW);
    let ws = s.workspace();
    let (e, sink) = s.engine();
    run(&e).await;
    let r = results(&sink);
    assert!(r[0].1.contains("sandbox: landlock"), "{r:?}");
    assert!(ws.join("inside.txt").exists(), "{r:?}");
    assert!(extra.join("extra.txt").exists(), "{r:?}");
    assert!(!outside.join("escape.txt").exists(), "{r:?}");
    assert!(r[0].1.contains("Permission denied"), "{r:?}");
}

#[tokio::test]
async fn landlock_denies_tcp_unless_network_is_enabled() {
    if soulsteads_harness::sandbox::landlock_abi().is_none_or(|a| a < 4) {
        return; // covered by the fail-closed branch of the test above
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let py = format!(
        "import socket\ntry:\n    socket.create_connection(('127.0.0.1',{port}),timeout=3); print('CONNECTED')\nexcept OSError as e:\n    print('REFUSED', e.errno)\n"
    );
    for network in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let srv = start(vec![
            ok(calls_body(&[(
                "c1",
                "run_command",
                &cmd(&["python3", "-I", "-c", &py]),
            )])),
            ok(text_body("done")),
        ])
        .await;
        let w = d.path().join("w");
        std::fs::create_dir_all(&w).unwrap();
        let cfg = landlock_cfg(&w, network);
        let s = setup(d.path(), &srv.url, &cfg, ALLOW);
        let (e, sink) = s.engine();
        run(&e).await;
        let r = results(&sink);
        // Match the stdout LINE: the echoed argv header contains both words.
        if network {
            assert!(r[0].1.contains("\nCONNECTED\n"), "{r:?}");
        } else {
            assert!(r[0].1.contains("\nREFUSED 13\n"), "{r:?}");
            assert!(!r[0].1.contains("\nCONNECTED\n"), "{r:?}");
        }
    }
}

#[tokio::test]
async fn command_config_is_pinned_in_the_session_grants() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("a")), ok(text_body("b"))]).await;
    let cfg1 = none_cfg("");
    let s = setup(d.path(), &srv.url, &cfg1, ALLOW);
    let (e, _) = s.engine();
    let o = run(&e).await;
    assert!(e
        .grants
        .tools
        .iter()
        .any(|t| t.starts_with("run_command:none@")));
    // A different allowlist is a grants change: refused on resume.
    let cfg2 = "[commands]\nsandbox = \"none\"\nallow = [[\"sh\"], [\"python3\"], [\"rm\"]]\nenv_pass = [\"PATH\"]\n";
    let s2 = setup(d.path(), &srv.url, cfg2, ALLOW);
    let (e2, _) = s2.engine();
    let mut r = req("again");
    r.session_id = Some(o.session_id.clone());
    let err = e2.run(r, CancellationToken::new()).await.unwrap_err();
    assert_eq!(err.code(), "grants_changed", "{err}");
}

/// A command the allowlist refuses is refused BEFORE the approver is asked:
/// a human is never asked to approve something that cannot run.
#[tokio::test]
async fn non_allowlisted_argv_is_refused_before_asking_the_approver() {
    use soulsteads_harness::policy::{ApprovalDecision, ApprovalRequest, Approver};
    struct Counting(std::sync::atomic::AtomicUsize);
    #[async_trait::async_trait]
    impl Approver for Counting {
        async fn approve(&self, _: &ApprovalRequest, _: &CancellationToken) -> ApprovalDecision {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ApprovalDecision::Allow {
                source: "test".into(),
            }
        }
    }
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            ("c1", "run_command", &cmd(&["rm", "-rf", "x"])),
            (
                "c2",
                "run_command",
                r#"{"argv":["sh","-c","true"],"cwd":"../"}"#,
            ),
            (
                "c3",
                "run_command",
                &cmd(&["sh", "-c", "echo approved-and-ran"]),
            ),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let cfg = none_cfg("");
    let s = setup(d.path(), &srv.url, &cfg, "");
    let counting = Arc::new(Counting(Default::default()));
    let loaded = s.loaded();
    let sink = Arc::new(VecSink::default());
    let e = soulsteads_harness::build_engine_with(
        &loaded,
        &s.home(),
        sink.clone(),
        soulsteads_harness::EngineOptions {
            approver: Some(counting.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    run(&e).await;
    let r = results(&sink);
    assert_eq!(r[0].0, "denied", "{r:?}");
    assert_eq!(r[1].0, "denied", "{r:?}");
    assert_eq!(r[2].0, "ok", "{r:?}");
    assert_eq!(
        counting.0.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "approver asked for refused commands"
    );
    // The refused calls never became attempts.
    let j = std::fs::read_to_string(s.session_path(&e.store.list().unwrap()[0])).unwrap();
    assert_eq!(j.matches("\"kind\":\"tool_attempt\"").count(), 1);
}
