//! B4: kill-based crash injection against the REAL binary. The harness process
//! is SIGKILLed at controlled points (not a cooperative cancel), then the
//! journal is inspected with `show` and the session resumed. No exactly-once
//! claim: the guarantee tested is "no automatic replay of a recorded attempt
//! of unknown effect without an explicit acknowledgement".
mod common;
use common::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_soulsteads-harness");

fn example_bin() -> PathBuf {
    static LOCK: Mutex<()> = Mutex::new(());
    let debug = Path::new(BIN).parent().unwrap().to_path_buf();
    let target = debug.parent().unwrap().to_path_buf();
    let p = debug.join("examples").join("mcp_test_server");
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let st = Command::new(env!("CARGO"))
        .args(["build", "--example", "mcp_test_server", "--target-dir"])
        .arg(&target)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .expect("run cargo");
    assert!(st.success());
    p
}

fn wait_until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for: {what}");
}

fn alive(pid: i32) -> bool {
    // signal 0: existence check; a zombie still counts as present, so also
    // look at /proc/<pid>/stat state
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => !s.rsplit(") ").next().unwrap_or("").starts_with('Z'),
        Err(_) => false,
    }
}

struct Rig<'a> {
    s: &'a Setup<'a>,
    cfg: PathBuf,
}

impl Rig<'_> {
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args([
            "--config",
            self.cfg.to_str().unwrap(),
            "--home",
            self.s.home().to_str().unwrap(),
        ])
        .args(args);
        c
    }
    fn spawn_run(&self, args: &[&str]) -> Child {
        self.cmd(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }
    fn show(&self, sid: &str) -> Value {
        let out = self.cmd(&["show", sid]).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }
    fn try_sid(&self) -> Option<String> {
        std::fs::read_dir(self.s.home().join("agents/tester/sessions"))
            .ok()?
            .flatten()
            .find_map(|e| {
                e.file_name()
                    .to_string_lossy()
                    .strip_suffix(".jsonl")
                    .map(str::to_string)
            })
    }
    fn sid(&self) -> String {
        self.try_sid().expect("a session exists")
    }
    fn journal(&self, sid: &str) -> Vec<Value> {
        std::fs::read_to_string(self.s.session_path(sid))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

fn kill9(c: &mut Child) {
    c.kill().unwrap(); // SIGKILL
    c.wait().unwrap();
}

/// (a) SIGKILL after a `tool_attempt` is journaled but before its result.
#[tokio::test(flavor = "multi_thread")]
async fn kill_while_a_tool_is_in_flight_then_show_and_resume_refuse_replay() {
    let d = tempfile::tempdir().unwrap();
    let notes = d.path().join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    let fake = start(vec![
        ok(calls_body(&[
            (
                "c1",
                "mcp__srv__write_note",
                r#"{"name":"n.txt","content":"first"}"#,
            ),
            ("c2", "mcp__srv__spawn_child", r#"{"hold_ms":600000}"#),
        ])),
        ok(text_body("after ack")),
    ])
    .await;
    let s = Setup::new(d.path(), &fake.url);
    let toml = format!(
        "{}\n[[mcp_servers]]\nname = \"srv\"\ntransport = \"stdio\"\ncommand = \"{}\"\ndefault_approval = \"deny\"\n[mcp_servers.env]\nMCPT_DIR = \"{}\"\n[mcp_servers.tools]\nwrite_note = \"allow\"\nspawn_child = \"allow\"\n",
        s.toml(),
        example_bin().display(),
        notes.display()
    );
    let cfg = d.path().join("c.toml");
    std::fs::write(&cfg, toml).unwrap();
    let rig = Rig { s: &s, cfg };
    let mut child = rig.spawn_run(&["run", "do both"]);
    // deterministic: the second tool has journaled its attempt AND is running
    // (it wrote its pid files), so the kill lands exactly in that window
    wait_until("spawn_child in flight", 60, || {
        let Some(sid) = rig.try_sid() else {
            return false;
        };
        notes.join("grandchild.pid").exists()
            && std::fs::read_to_string(s.session_path(&sid))
                .map(|t| t.matches("\"kind\":\"tool_attempt\"").count() == 2)
                .unwrap_or(false)
    });
    let server_pid: i32 = std::fs::read_to_string(notes.join("server.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let grand_pid: i32 = std::fs::read_to_string(notes.join("grandchild.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    kill9(&mut child);
    let sid = rig.sid();
    let note_before = std::fs::read(notes.join("n.txt")).unwrap();
    assert_eq!(note_before, b"first");

    // show: the attempt is interrupted/unknown effect, the run is `uncertain`
    let v = rig.show(&sid);
    assert_eq!(v["writer_live"], false, "{v}");
    assert_eq!(v["status"], "uncertain", "{v}");
    let att = v["interrupted_attempts"][0]["attempt_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        v["interrupted_attempts"].as_array().unwrap().len(),
        1,
        "{v}"
    );
    assert_eq!(
        v["interrupted_attempts"][0]["tool"],
        "mcp__srv__spawn_child"
    );
    assert_eq!(v["runs"][0]["unknown_effect_attempts"], json!([att]));
    assert_eq!(
        v["runs"][0]["tool_results"]["ok"], 1,
        "write_note completed: {v}"
    );

    // resume without an acknowledgement: refused (exit 7), no model request,
    // no new effect
    let requests_before = fake.requests.lock().unwrap().len();
    let out = rig
        .cmd(&["run", "--session", &sid, "again"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("interrupted_effect"));
    assert_eq!(
        fake.requests.lock().unwrap().len(),
        requests_before,
        "no model call"
    );
    assert_eq!(std::fs::read(notes.join("n.txt")).unwrap(), note_before);
    let attempts = |j: &[Value], n: &str| {
        j.iter()
            .filter(|r| r["kind"] == "tool_attempt" && r["name"] == n)
            .count()
    };
    let j = rig.journal(&sid);
    assert_eq!(attempts(&j, "mcp__srv__write_note"), 1);
    assert_eq!(attempts(&j, "mcp__srv__spawn_child"), 1, "never replayed");

    // MCP child after a harness SIGKILL: the harness cannot run its cleanup,
    // so the tool's grandchild (a `sleep 300`) outlives it. DOCUMENTED
    // limitation, observed here; the server process itself may or may not
    // have exited on stdin EOF (observed, not asserted).
    let grandchild_survived = alive(grand_pid);
    let server_survived = alive(server_pid);
    eprintln!("observation: grandchild alive={grandchild_survived} server alive={server_survived}");
    assert!(
        grandchild_survived,
        "documented: children of an MCP server may survive a harness SIGKILL"
    );
    for p in [grand_pid, server_pid] {
        unsafe { libc::kill(p, libc::SIGKILL) };
    }

    // acknowledged resume: recorded as `uncertain`, never replayed
    let out = rig
        .cmd(&["run", "--session", &sid, "--ack-interrupted", &att, "again"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let j = rig.journal(&sid);
    assert_eq!(
        attempts(&j, "mcp__srv__spawn_child"),
        1,
        "still one attempt"
    );
    assert_eq!(attempts(&j, "mcp__srv__write_note"), 1);
    assert!(j.iter().any(|r| r["kind"] == "tool_result"
        && r["attempt_id"] == att.as_str()
        && r["status"] == "uncertain"));
    assert_eq!(std::fs::read(notes.join("n.txt")).unwrap(), note_before);
    let v = rig.show(&sid);
    assert_eq!(
        v["runs"][0]["status"], "uncertain",
        "the killed run stays uncertain: {v}"
    );
    assert_eq!(v["runs"][1]["status"], "completed", "{v}");
    assert_eq!(v["interrupted_attempts"], json!([]));
    for p in [grand_pid, server_pid] {
        unsafe { libc::kill(p, libc::SIGKILL) };
    }
}

/// (c) Kill-timing loop: SIGKILL the real binary at pseudo-random delays across
/// a short two-tool run, many iterations. After EVERY kill: the journal loads
/// (`show` exits 0), the status is honest (never `completed` without a recorded
/// completion, never `running` with no writer), a run with a result-less
/// attempt is `uncertain` and resume WITHOUT an acknowledgement is refused with
/// exit 7 and adds no attempt, and no `(run, call)` is ever attempted twice.
#[tokio::test(flavor = "multi_thread")]
async fn kill_timing_loop_never_loses_the_journal_or_replays_without_acknowledgement() {
    const N: u64 = 40;
    let mut seed = 0x2545F4914F6CDD1Du64;
    // An iteration is "skipped" when the kill landed before the session existed
    // (nothing to check). At most MAX_SKIPPED of N may be skipped, so the loop
    // cannot pass vacuously because every kill was too early.
    // Only the blind-kill quarter of the iterations can skip (the rest wait for
    // the session to exist), so the bound is half, still requiring at least 20
    // checked iterations whatever the machine load.
    const MAX_SKIPPED: u64 = N / 2;
    let mut skipped = 0u64;
    let mut checked = 0u64;
    let mut dangling = 0u64;
    let mut saw_dangling = false;
    for i in 0..N {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let delay = Duration::from_millis(seed % 45);
        let d = tempfile::tempdir().unwrap();
        let mut steps = vec![
            ok(calls_body(&[
                ("c1", "write_file", r#"{"path":"a.txt","content":"one"}"#),
                ("c2", "write_file", r#"{"path":"b.txt","content":"two"}"#),
            ])),
            ok(text_body("all done")),
        ];
        for _ in 0..6 {
            steps.push(ok(text_body("later")));
        }
        let fake = start(steps).await;
        let s = Setup::new(d.path(), &fake.url);
        let cfg = s.config_path();
        let rig = Rig { s: &s, cfg };
        let mut child = rig.spawn_run(&["run", "write two files"]);
        // Three of every four iterations time the kill from the moment the
        // session journal appears (journal creation is atomic: it is never
        // visible without its header), so CPU load cannot make every iteration
        // miss the session. The fourth is a blind kill at the raw delay, which
        // keeps the "killed before the session existed" path exercised.
        if i % 4 != 0 {
            let until = Instant::now() + Duration::from_secs(30);
            while rig.try_sid().is_none() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        std::thread::sleep(delay);
        kill9(&mut child);
        let Some(sid) = rig.try_sid() else {
            skipped += 1; // killed before the session existed: nothing to recover
            continue;
        };
        checked += 1;
        let jpath = s.session_path(&sid);
        let torn_possible = std::fs::read(&jpath)
            .map(|b| !b.ends_with(b"\n"))
            .unwrap_or(false);
        let v = rig.show(&sid);
        assert_eq!(v["writer_live"], false, "iter {i}: {v}");
        let status = v["status"].as_str().unwrap().to_string();
        assert!(
            ["no_runs", "completed", "failed", "cancelled", "uncertain"].contains(&status.as_str()),
            "iter {i}: dishonest status {status}: {v}"
        );
        let text = std::fs::read_to_string(&jpath).unwrap_or_default();
        let finished = text.contains("\"kind\":\"run_finished\"");
        if status == "completed" {
            assert!(finished, "iter {i}: completed without run_finished");
        }
        let unknown = v["interrupted_attempts"].as_array().unwrap().len();
        let out = rig
            .cmd(&["run", "--session", &sid, "continue"])
            .output()
            .unwrap();
        let attempts_after = |t: &str| t.matches("\"kind\":\"tool_attempt\"").count();
        let after = std::fs::read_to_string(&jpath).unwrap();
        if unknown > 0 {
            saw_dangling = true;
            dangling += 1;
            assert_eq!(status, "uncertain", "iter {i}: {v}");
            assert_eq!(out.status.code(), Some(7), "iter {i}: {out:?}");
            assert_eq!(
                attempts_after(&after),
                attempts_after(&text),
                "iter {i}: refused resume must not add attempts"
            );
        } else {
            assert!(
                matches!(out.status.code(), Some(0)),
                "iter {i} (torn={torn_possible}): {out:?} {v}"
            );
        }
        // never an attempt twice for the same (run, call)
        let mut seen = std::collections::HashSet::new();
        for line in after.lines() {
            let Ok(r) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if r["kind"] == "tool_attempt" {
                let key = (r["run_id"].to_string(), r["call_id"].to_string());
                assert!(seen.insert(key), "iter {i}: attempt replayed: {after}");
            }
        }
    }
    eprintln!(
        "kill-timing loop: {N} iterations, {checked} checked, {skipped} skipped, \
         {dangling} with a dangling (result-less) attempt, saw a dangling attempt: {saw_dangling}"
    );
    assert!(
        skipped <= MAX_SKIPPED,
        "{skipped} of {N} iterations were skipped (kill before the session existed); \
         at most {MAX_SKIPPED} are allowed, so the loop would pass vacuously"
    );
    // No minimum of dangling iterations is asserted: whether a SIGKILL lands in
    // the short window between a `tool_attempt` fsync and its `tool_result`
    // depends on process start-up and scheduling time on the machine, so a
    // minimum would make this test flaky. The invariants above are asserted on
    // EVERY checked iteration; the dangling-specific branch is exercised
    // deterministically by the separate tool-in-flight kill test in this file.
    // The counts are printed so a run can be inspected.
}

/// (b) SIGKILL during a model request, before any tool attempt: the run is
/// `uncertain` (interrupted, no unknown effect), resume is allowed and safe.
#[tokio::test(flavor = "multi_thread")]
async fn kill_during_a_model_request_leaves_an_honest_status_and_resume_is_allowed() {
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![
        Step {
            delay_ms: 600_000,
            status: 200,
            body: text_body("never delivered"),
        },
        ok(text_body("second try")),
    ])
    .await;
    let s = Setup::new(d.path(), &fake.url);
    let cfg = s.config_path();
    let rig = Rig { s: &s, cfg };
    let mut child = rig.spawn_run(&["run", "first task"]);
    wait_until("model request received", 30, || {
        !fake.requests.lock().unwrap().is_empty()
    });
    kill9(&mut child);
    let sid = rig.sid();
    let v = rig.show(&sid);
    assert_eq!(v["status"], "uncertain", "{v}");
    assert_eq!(v["runs"][0]["engine_status"], "none");
    assert_eq!(v["runs"][0]["unknown_effect_attempts"], json!([]));
    assert_eq!(v["interrupted_attempts"], json!([]));
    assert_eq!(v["writer_live"], false);
    // resume is allowed without any acknowledgement
    let out = rig
        .cmd(&["run", "--session", &sid, "second task"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v = rig.show(&sid);
    assert_eq!(v["runs"][0]["status"], "uncertain", "{v}");
    assert_eq!(v["runs"][0]["engine_status"], "failed");
    assert_eq!(v["runs"][1]["status"], "completed", "{v}");
    assert_eq!(v["status"], "completed");
}
