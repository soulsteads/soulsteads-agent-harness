//! Q3 (M7 review): graceful termination of `chat`. SIGTERM must stop the
//! chat (cancel the running turn, never start another, shut owned MCP
//! servers down, exit 143); Ctrl-C at the prompt exits 130 the same way;
//! Ctrl-C DURING a turn still only cancels that turn. Real binary, scripted
//! non-LLM provider; the MCP server is the repository's test server wrapped
//! in a shell that leaves a long `sleep` behind unless its process group is
//! shut down.
mod common;

use common::*;
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn mcp_example_bin() -> std::path::PathBuf {
    static ONCE: std::sync::Once = std::sync::Once::new();
    let bin = std::path::PathBuf::from(env!("CARGO_BIN_EXE_soulsteads-harness"));
    let debug = bin.parent().unwrap().to_path_buf();
    let target = debug.parent().unwrap().to_path_buf();
    ONCE.call_once(|| {
        let st = Command::new(env!("CARGO"))
            .args(["build", "--example", "mcp_test_server", "--target-dir"])
            .arg(&target)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .status()
            .unwrap();
        assert!(st.success());
    });
    debug.join("examples/mcp_test_server")
}

fn spawn(cfg: &std::path::Path, home: &std::path::Path, input: &[u8]) -> Child {
    let mut c = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .arg("--config")
        .arg(cfg)
        .arg("--home")
        .arg(home)
        .arg("chat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The pipe stays OPEN: end of input must not be what stops the chat.
    c.stdin.as_mut().unwrap().write_all(input).unwrap();
    c
}

fn signal(c: &Child, sig: &str) {
    assert!(Command::new("kill")
        .args([sig, &c.id().to_string()])
        .status()
        .unwrap()
        .success());
}

fn wait_exit(mut c: Child, secs: u64) -> (Option<i32>, String) {
    let t = Instant::now();
    loop {
        if let Some(st) = c.try_wait().unwrap() {
            let mut err = String::new();
            use std::io::Read;
            c.stderr.take().unwrap().read_to_string(&mut err).unwrap();
            return (st.code(), err);
        }
        if t.elapsed() > Duration::from_secs(secs) {
            let _ = c.kill();
            let _ = c.wait();
            panic!("chat did not exit within {secs}s of the signal");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_requests(srv: &FakeServer, n: usize) {
    let t = Instant::now();
    while srv.requests.lock().unwrap().len() < n {
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "request {n} never came"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn pid_alive(pid: i32) -> bool {
    common::process_state(pid as i32).is_some_and(common::live_state)
}
fn slow(body: String, ms: u64) -> Step {
    Step {
        delay_ms: ms,
        status: 200,
        body,
    }
}

/// An MCP server whose wrapper shell records its pid and, once the server
/// exits (stdin EOF when the harness disappears), sleeps for 5 minutes.
fn mcp_toml(pidfile: &std::path::Path) -> String {
    format!(
        "[[mcp_servers]]\nname = \"t\"\ntransport = \"stdio\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo $$ > {}; {}; sleep 300\"]\nenv_pass = [\"PATH\"]\n",
        pidfile.display(),
        mcp_example_bin().display()
    )
}

fn read_pid(p: &std::path::Path) -> i32 {
    let t = Instant::now();
    loop {
        if let Ok(s) = std::fs::read_to_string(p) {
            if let Ok(n) = s.trim().parse() {
                return n;
            }
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "mcp wrapper never started"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_during_compaction_keeps_checkpoint_for_fresh_process_and_starts_no_turn() {
    const GOOD_SUMMARY: &str = "Last good checkpoint: original notes read.";
    let d = tempfile::tempdir().unwrap();
    let report = |id| ok(calls_body(&[(id, "read_file", r#"{"path":"notes.txt"}"#)]));
    let srv = start(vec![
        report("old"),
        ok(text_body("first answer")),
        report("new"),
        ok(text_body("second answer")),
        ok(text_body(GOOD_SUMMARY)),
        report("third"),
        ok(text_body("third answer")),
        slow(text_body("late checkpoint"), 30_000),
        ok(text_body("Resumed from the saved checkpoint.")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    std::fs::write(s.workspace().join("notes.txt"), "evidence\n".repeat(300)).unwrap();
    let mut child = spawn(
        &s.config_path(),
        &s.home(),
        b"Read notes\nRead more\n/compact\nRecheck the notes\n/compact\nThis turn must not run\n",
    );
    let observed = Instant::now();
    while srv.requests.lock().unwrap().len() < 8 {
        if let Some(st) = child.try_wait().unwrap() {
            panic!("chat exited before compaction request: {st}");
        }
        if observed.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("compaction request never came");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    signal(&child, "-TERM");
    let (code, err) = wait_exit(child, 10);
    assert_eq!(code, Some(143), "{err}");
    {
        let requests = srv.requests.lock().unwrap();
        assert_eq!(requests.len(), 8);
        let req: serde_json::Value = serde_json::from_str(&requests[7]).unwrap();
        assert_eq!(req["max_tokens"], 1024);
        assert!(req.get("tools").is_none());
    }
    let path = std::fs::read_dir(s.home().join("agents/tester/sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("This turn must not run"));
    let records: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let results: Vec<_> = records
        .iter()
        .filter(|r| r["kind"] == "compaction_finished")
        .collect();
    assert_eq!(results.len(), 2);
    let good = &results[0]["result"];
    let cancelled = &results[1]["result"];
    assert_eq!(good["status"], "completed");
    assert_eq!(good["summary"], GOOD_SUMMARY);
    assert_eq!(cancelled["status"], "cancelled");
    assert!(cancelled["summary"].is_null());
    assert!(cancelled["summary_sha256"].is_null());
    let reservation = &records[records.len() - 2];
    assert_eq!(reservation["kind"], "compaction_started");
    assert_eq!(reservation["request"]["base"]["id"], good["id"]);
    assert_eq!(
        reservation["request"]["base"]["summary_sha256"],
        good["summary_sha256"]
    );
    assert_eq!(reservation["request"]["id"], cancelled["id"]);

    let resumed = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .arg("--config")
        .arg(s.config_path())
        .arg("--home")
        .arg(s.home())
        .args(["run", "--session"])
        .arg(path.file_stem().unwrap())
        .args(["--format", "text", "Resume the review"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (code, err) = wait_exit(resumed, 10);
    assert_eq!(code, Some(0), "{err}");
    let resumed_text = std::fs::read_to_string(&path).unwrap();
    let added = resumed_text.strip_prefix(&text).unwrap();
    assert!(!added.contains("This turn must not run"));
    let selections: Vec<_> = added
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|record| record["kind"] == "compaction_used")
        .collect();
    assert_eq!(selections.len(), 1);
    assert_eq!(selections[0]["selection"]["id"], good["id"]);
    assert_eq!(
        selections[0]["selection"]["summary_sha256"],
        good["summary_sha256"]
    );
    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 9);
    assert!(requests[8].contains(GOOD_SUMMARY));
    assert!(!requests[8].contains("late checkpoint"));
    assert!(!requests[8].contains("This turn must not run"));
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_during_a_turn_stops_the_chat_without_sending_the_next_queued_turn() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        slow(text_body("first (late)"), 6000),
        ok(text_body("second must never be requested")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let child = spawn(&s.config_path(), &s.home(), b"turn one\nturn two\n");
    wait_requests(&srv, 1);
    signal(&child, "-TERM");
    let (code, err) = wait_exit(child, 10);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(code, Some(143), "{err}");
    assert_eq!(
        srv.requests.lock().unwrap().len(),
        1,
        "a queued turn was sent after SIGTERM: {err}"
    );
    let sid = std::fs::read_dir(s.home().join("agents/tester/sessions"))
        .unwrap()
        .flatten()
        .find(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
        .unwrap()
        .path();
    let j = std::fs::read_to_string(sid).unwrap();
    assert_eq!(j.matches("\"kind\":\"user_message\"").count(), 1, "{j}");
    assert!(j.contains("\"status\":\"cancelled\""), "{j}");
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_at_the_prompt_shuts_owned_mcp_servers_down_and_exits_143() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let pidfile = d.path().join("mcp.pid");
    let mcp = mcp_toml(&pidfile);
    let mut s = Setup::new(d.path(), &srv.url);
    s.extra_toml = &mcp;
    let child = spawn(&s.config_path(), &s.home(), b"");
    let pid = read_pid(&pidfile);
    std::thread::sleep(Duration::from_millis(500));
    signal(&child, "-TERM");
    let (code, err) = wait_exit(child, 10);
    assert_eq!(code, Some(143), "{err}");
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !pid_alive(pid),
        "owned MCP server group survived the chat ({pid})"
    );
    assert_eq!(srv.requests.lock().unwrap().len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_at_the_prompt_shuts_down_and_exits_130() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let pidfile = d.path().join("mcp.pid");
    let mcp = mcp_toml(&pidfile);
    let mut s = Setup::new(d.path(), &srv.url);
    s.extra_toml = &mcp;
    let child = spawn(&s.config_path(), &s.home(), b"");
    let pid = read_pid(&pidfile);
    std::thread::sleep(Duration::from_millis(500));
    signal(&child, "-INT");
    let (code, err) = wait_exit(child, 10);
    assert_eq!(code, Some(130), "{err}");
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !pid_alive(pid),
        "owned MCP server group survived the chat ({pid})"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_during_a_turn_cancels_only_that_turn_and_the_chat_continues() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        slow(text_body("first (late)"), 6000),
        ok(text_body("second answer")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let mut child = spawn(&s.config_path(), &s.home(), b"turn one\nturn two\n");
    wait_requests(&srv, 1);
    signal(&child, "-INT");
    wait_requests(&srv, 2);
    drop(child.stdin.take()); // end of input after the second turn
    let (code, err) = wait_exit(child, 10);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("[cancelled]"), "{err}");
    assert!(err.contains("[completed]"), "{err}");
}

// ---- QB2 (M7 repair-1 review): signals during chat STARTUP ----

/// A stdio "server" that never answers `initialize` and ignores stdin EOF
/// (`sleep`), recording its pid; its process group is the harness's to kill.
fn slow_mcp_toml(name: &str, pidfile: &std::path::Path) -> String {
    format!(
        "[[mcp_servers]]\nname = \"{name}\"\ntransport = \"stdio\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo $$ > {}; exec sleep 301\"]\nenv_pass = [\"PATH\"]\n",
        pidfile.display()
    )
}

fn group_alive(pgid: i32) -> bool {
    common::live_group_members(pgid) > 0
}
/// Kill ONLY a fixture group the test owns (after the assertions recorded
/// the adverse result), so a failing run leaves nothing behind.
fn reap_fixture_group(pgid: i32) {
    // SAFETY: plain syscall on a process group created by this test's fixture.
    unsafe { libc::killpg(pgid, libc::SIGKILL) };
}

async fn startup_signal(sig: &str, expected: i32, two_servers: bool) {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let first = d.path().join("first.pid");
    let slow = d.path().join("slow.pid");
    let mut toml = String::new();
    if two_servers {
        // An earlier peer that connects fully, then the slow one.
        toml.push_str(&mcp_toml(&first).replace("name = \"t\"", "name = \"fast\""));
    }
    toml.push_str(&slow_mcp_toml("slow", &slow));
    let mut s = Setup::new(d.path(), &srv.url);
    s.extra_toml = &toml;
    let child = spawn(&s.config_path(), &s.home(), b"turn one\n");
    let slow_pid = read_pid(&slow);
    let first_pid = two_servers.then(|| read_pid(&first));
    std::thread::sleep(Duration::from_millis(300));
    signal(&child, sig);
    let (code, err) = match std::panic::catch_unwind(|| wait_exit(child, 15)) {
        Ok(x) => x,
        Err(p) => {
            reap_fixture_group(slow_pid);
            if let Some(p) = first_pid {
                reap_fixture_group(p);
            }
            std::panic::resume_unwind(p)
        }
    };
    std::thread::sleep(Duration::from_millis(500));
    let slow_left = group_alive(slow_pid);
    let first_left = first_pid.is_some_and(group_alive);
    reap_fixture_group(slow_pid);
    if let Some(p) = first_pid {
        reap_fixture_group(p);
    }
    eprintln!(
        "startup {sig}: exit={code:?} slow_group_survived={slow_left} earlier_group_survived={first_left} provider_requests={}",
        srv.requests.lock().unwrap().len()
    );
    assert_eq!(code, Some(expected), "{err}");
    assert!(
        !slow_left,
        "the slow MCP server group survived ({slow_pid}): {err}"
    );
    assert!(
        !first_left,
        "the earlier, connected MCP server group survived: {err}"
    );
    assert_eq!(srv.requests.lock().unwrap().len(), 0, "a turn was started");
    assert!(
        !s.home().join("agents/tester/sessions").exists()
            || std::fs::read_dir(s.home().join("agents/tester/sessions"))
                .unwrap()
                .count()
                == 0,
        "a session was created"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_during_startup_cleans_up_the_connecting_mcp_server_and_exits_143() {
    startup_signal("-TERM", 143, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_during_startup_cleans_up_the_connecting_mcp_server_and_exits_130() {
    startup_signal("-INT", 130, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_during_startup_also_cleans_up_an_already_connected_earlier_server() {
    startup_signal("-TERM", 143, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_kills_later_stdio_groups_when_graceful_shutdown_times_out() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![slow(text_body("late"), 30_000)]).await;
    let pidfiles: Vec<_> = (0..4).map(|n| d.path().join(format!("{n}.pid"))).collect();
    let toml = pidfiles
        .iter()
        .enumerate()
        .map(|(n, path)| {
            // After protocol stdin closes, the wrapper still refuses to exit.
            mcp_toml(path)
                .replace("name = \"t\"", &format!("name = \"stubborn{n}\""))
                .replace("echo $$", "trap '' TERM; echo $$")
        })
        .collect::<String>();
    let mut setup = Setup::new(d.path(), &srv.url);
    setup.extra_toml = &toml;
    let child = spawn(&setup.config_path(), &setup.home(), b"turn one\n");
    let groups: Vec<_> = pidfiles.iter().map(|path| read_pid(path)).collect();
    let result = std::panic::catch_unwind(|| {
        wait_requests(&srv, 1);
        signal(&child, "-TERM");
        let (code, err) = wait_exit(child, 16);
        let deadline = Instant::now() + Duration::from_secs(2);
        while groups.iter().copied().any(group_alive) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let survivors: Vec<_> = groups
            .iter()
            .copied()
            .filter(|&pid| group_alive(pid))
            .collect();
        assert_eq!(code, Some(143), "{err}");
        assert!(
            err.contains("MCP shutdown did not finish within 10s"),
            "{err}"
        );
        assert!(
            survivors.is_empty(),
            "live MCP groups after exit: {survivors:?}"
        );
    });
    for group in groups {
        reap_fixture_group(group);
    }
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn slash_stop_cancels_only_current_turn_and_never_reaches_model_or_journal() {
    let d = tempfile::tempdir().unwrap();
    let (srv, started, _release) = start_with_response_gate(
        vec![
            ok(text_body("late cancelled answer")),
            ok(text_body("second answer")),
        ],
        0,
    )
    .await;
    let s = Setup::new(d.path(), &srv.url);
    // Idle /stop is harmless, and sending /stop while the model is gated
    // must unblock the second turn without the provider releasing the first.
    let mut child = spawn(&s.config_path(), &s.home(), b"/stop\nturn one\n");
    tokio::time::timeout(Duration::from_secs(10), started)
        .await
        .unwrap()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/stop\nturn two\n")
        .unwrap();
    wait_requests(&srv, 2);
    child.stdin.as_mut().unwrap().write_all(b"/exit\n").unwrap();
    let (code, err) = wait_exit(child, 10);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("[stop] no turn is running"), "{err}");
    assert!(
        err.contains("[cancelled]") && err.contains("[completed]"),
        "{err}"
    );
    assert!(srv
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|r| !r.contains("/stop")));
    let sid = err
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("session: "))
        .unwrap();
    let raw = std::fs::read_to_string(s.session_path(sid)).unwrap();
    assert!(!raw.contains("/stop"), "{raw}");
    assert!(raw.contains("turn one") && raw.contains("turn two"));
}

#[tokio::test(flavor = "multi_thread")]
async fn slash_stop_cancels_when_typeahead_is_full() {
    let d = tempfile::tempdir().unwrap();
    let mut steps = vec![ok(text_body("first response stays gated"))];
    steps.extend((0..8).map(|_| ok(text_body("followup response"))));
    let (srv, started, release) = start_with_response_gate(steps, 0).await;
    let s = Setup::new(d.path(), &srv.url);
    let mut child = spawn(&s.config_path(), &s.home(), b"first prompt\n");
    tokio::time::timeout(Duration::from_secs(10), started)
        .await
        .unwrap()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"queued-0\nqueued-1\nqueued-2\nqueued-3\nqueued-4\nqueued-5\nqueued-6\nqueued-7\noverflow-marker\n/stop\n")
        .unwrap();

    // The initial provider response stays gated even as the queued turns run.
    // Each request shows progress through cancellation and the
    // eight queued turns. The first request has already reached its gate.
    let mut observed = 1;
    let mut last_progress = Instant::now();
    while observed < 9 && last_progress.elapsed() < Duration::from_secs(8) {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let count = srv.requests.lock().unwrap().len();
        if count > observed {
            observed = count;
            last_progress = Instant::now();
        }
    }
    if observed != 9 {
        let _ = child.kill();
        let _ = child.wait();
        panic!(
            "the active turn did not cancel and drain its eight queued lines: {observed} requests"
        );
    }
    child.stdin.as_mut().unwrap().write_all(b"/exit\n").unwrap();
    let (code, err) = wait_exit(child, 10);
    drop(release);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(err.matches("[cancelled]").count(), 1, "{err}");
    assert_eq!(err.matches("[completed]").count(), 8, "{err}");
    assert!(err.contains("input queue full"), "{err}");
    let wire = srv.requests.lock().unwrap();
    for (i, req) in wire.iter().enumerate().skip(1) {
        let req: serde_json::Value = serde_json::from_str(req).unwrap();
        assert_eq!(
            req["messages"].as_array().unwrap().last().unwrap()["content"],
            format!("queued-{}", i - 1)
        );
    }
    assert!(wire
        .iter()
        .all(|r| !r.contains("/stop") && !r.contains("overflow-marker")));
    let sid = err
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("session: "))
        .unwrap();
    let journal = std::fs::read_to_string(s.session_path(sid)).unwrap();
    assert!(!journal.contains("/stop") && !journal.contains("overflow-marker"));
}
