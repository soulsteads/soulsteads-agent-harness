mod common;

use common::*;
use std::process::{Command, Stdio};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
}

#[cfg(target_os = "linux")]
#[test]
fn capabilities_explains_missing_ca_roots_for_chat_completions() {
    let dir = tempfile::tempdir().unwrap();
    let setup = Setup::new(dir.path(), "http://127.0.0.1:8638/v1");
    let config = dir.path().join("agent.toml");
    std::fs::write(&config, setup.toml()).unwrap();
    let empty_bundle = dir.path().join("empty.pem");
    let empty_directory = dir.path().join("empty");
    std::fs::write(&empty_bundle, "").unwrap();
    std::fs::create_dir(&empty_directory).unwrap();
    let out = bin()
        .env_clear()
        .env("HOME", dir.path())
        .env("SSL_CERT_FILE", &empty_bundle)
        .env("SSL_CERT_DIR", &empty_directory)
        .arg("--config")
        .arg(config)
        .arg("--home")
        .arg(setup.home())
        .arg("capabilities")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stderr.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(error["type"], "error");
    assert_eq!(error["code"], "provider_error");
    assert_eq!(
        error["message"],
        "provider error (client_build): no trusted CA certificates were loaded; install the system CA bundle or set SSL_CERT_FILE to a readable CA bundle"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn sigint_cancels_the_run_with_distinct_status_and_exit_code() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![Step {
        delay_ms: 8000,
        status: 200,
        body: text_body("late"),
    }])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let cfg = d.path().join("c.toml");
    std::fs::write(&cfg, s.toml()).unwrap();
    let child = bin()
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "run",
            "slow task",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    assert!(Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .unwrap()
        .success());
    let out = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
        .await
        .unwrap();
    assert_eq!(out.status.code(), Some(4));
    let stdout = String::from_utf8(out.stdout).unwrap();
    let last: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(last["type"], "run_finished");
    assert_eq!(last["status"], "cancelled");
}

/// `ask` with no interactive approver fails closed in the CLI unless the
/// explicit `--approve-ask` flag grants it.
#[tokio::test(flavor = "multi_thread")]
async fn cli_ask_tools_are_denied_unless_approve_ask_is_given() {
    let d = tempfile::tempdir().unwrap();
    let args = r#"{"path":"a.txt","content":"hello"}"#;
    let srv = start(vec![
        ok(calls_body(&[("c1", "write_file", args)])),
        ok(text_body("denied, ok")),
        ok(calls_body(&[("c2", "write_file", args)])),
        ok(text_body("written")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.grants_extra = r#"approval = { write_file = "ask" }"#;
    let cfg = d.path().join("c.toml");
    std::fs::write(&cfg, s.toml()).unwrap();
    let run = |extra: Vec<&'static str>, task: &'static str| {
        let (c, h) = (
            cfg.to_str().unwrap().to_string(),
            s.home().to_str().unwrap().to_string(),
        );
        tokio::task::spawn_blocking(move || {
            bin()
                .args(["--config", &c, "--home", &h, "run"])
                .args(extra)
                .arg(task)
                .output()
                .unwrap()
        })
    };
    let o1 = run(vec![], "write it").await.unwrap();
    assert_eq!(o1.status.code(), Some(0));
    assert!(
        !s.workspace().join("a.txt").exists(),
        "ask must fail closed"
    );
    let out1 = String::from_utf8(o1.stdout).unwrap();
    assert!(out1.contains("\"decision\":\"deny\"") && out1.contains("no_approver"));
    let o2 = run(vec!["--approve-ask"], "write it").await.unwrap();
    assert_eq!(o2.status.code(), Some(0));
    assert_eq!(
        std::fs::read_to_string(s.workspace().join("a.txt")).unwrap(),
        "hello"
    );
    let out2 = String::from_utf8(o2.stdout).unwrap();
    assert!(out2.contains("cli_flag_approve_ask"));
}

#[test]
fn show_on_a_torn_journal_reports_it_and_leaves_the_file_byte_identical() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    let s = Setup::new(d.path(), "http://127.0.0.1:9/v1");
    let sid = "bbbbbbbb-0000-0000-0000-000000000001";
    let p = s.seed(
        sid,
        &[
            rec("run_started", json!({"run_id":"r0","system_sha256":"x"})),
            rec(
                "assistant_message",
                json!({"run_id":"r0","content":null,
                       "tool_calls":[{"id":"c","name":"write_file","arguments":"{}"}],
                       "attempt_ids":["att-9"]}),
            ),
        ],
    );
    {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"{\"ts_ms\":1,\"kind\":\"tool_attempt\",\"run")
            .unwrap();
    }
    let before = std::fs::read(&p).unwrap();
    let cfg = d.path().join("c.toml");
    std::fs::write(&cfg, s.toml()).unwrap();
    let out = bin()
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
    assert_eq!(out.status.code(), Some(0));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["torn_tail"]["possible_tool_attempt"], true);
    assert_eq!(v["interrupted_attempts"][0]["attempt_id"], "att-9");
    assert_eq!(
        v["interrupted_attempts"][0]["inferred_from_torn_tail"],
        true
    );
    assert_eq!(std::fs::read(&p).unwrap(), before);
}

/// Skills through the CLI binary: same engine path as ACP. The event stream
/// carries the discovery provenance and the structured activation, and
/// `capabilities` reports Agent Skills honestly (and still no script execution).
#[tokio::test(flavor = "multi_thread")]
async fn cli_skill_run_streams_provenance_and_activation_and_capabilities_report_skills() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("skills");
    let sk = root.join("pk");
    std::fs::create_dir_all(&sk).unwrap();
    std::fs::write(
        sk.join("SKILL.md"),
        "---\nname: pk\ndescription: CLI pkg.\n---\nCLI-BODY-MARKER\n",
    )
    .unwrap();
    let srv = start(vec![
        ok(calls_body(&[("c1", "skill_activate", r#"{"name":"pk"}"#)])),
        ok(text_body("used")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    let extra = format!("[skills]\nroots = [\"{}\"]\n", root.display());
    s.extra_toml = &extra;
    let cfg = d.path().join("c.toml");
    std::fs::write(&cfg, s.toml()).unwrap();
    let (c, h) = (
        cfg.to_str().unwrap().to_string(),
        s.home().to_str().unwrap().to_string(),
    );
    let out = tokio::task::spawn_blocking({
        let (c, h) = (c.clone(), h.clone());
        move || {
            bin()
                .args(["--config", &c, "--home", &h, "run", "use the skill"])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let events: Vec<serde_json::Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let types: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert!(types.contains(&"skills_discovered"), "{types:?}");
    let att = events
        .iter()
        .find(|e| e["type"] == "tool_attempt")
        .expect("attempt");
    assert_eq!(att["name"], "skill_activate");
    let res = events.iter().find(|e| e["type"] == "tool_result").unwrap();
    assert!(res["output"].as_str().unwrap().contains("CLI-BODY-MARKER"));
    let reqs = srv.requests.lock().unwrap().clone();
    assert!(!reqs[0].contains("CLI-BODY-MARKER") && reqs[1].contains("CLI-BODY-MARKER"));
    let caps = bin()
        .args(["--config", &c, "--home", &h, "capabilities"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&caps.stdout).unwrap();
    assert_eq!(v["protocols"]["agent_skills"]["supported"], true);
    assert_eq!(v["protocols"]["agent_skills"]["script_execution"], false);
    assert_eq!(
        v["protocols"]["agent_skills"]["allowed_tools_is_a_grant"],
        false
    );
    assert_eq!(v["protocols"]["agent_skills"]["skills_found"], 1);
}

#[test]
fn missing_model_prints_structured_error_and_exits_2() {
    let d = tempfile::tempdir().unwrap();
    let cfg = d.path().join("c.toml");
    std::fs::write(
        &cfg,
        "[agent]\nid=\"a\"\n[provider]\nbase_url=\"http://127.0.0.1:1/v1\"\n",
    )
    .unwrap();
    let out = bin()
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            d.path().to_str().unwrap(),
            "run",
            "x",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["type"], "error");
    assert_eq!(v["code"], "missing_model");
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_run_then_resume_and_capabilities() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("one")), ok(text_body("two"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let cfg = d.path().join("c.toml");
    std::fs::write(&cfg, s.toml()).unwrap();
    let (c, h) = (
        cfg.to_str().unwrap().to_string(),
        s.home().to_str().unwrap().to_string(),
    );
    let run1 = tokio::task::spawn_blocking({
        let (c, h) = (c.clone(), h.clone());
        move || {
            bin()
                .args(["--config", &c, "--home", &h, "run", "first"])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert_eq!(run1.status.code(), Some(0));
    let sid = String::from_utf8(run1.stdout)
        .unwrap()
        .lines()
        .next()
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).unwrap()["session_id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .unwrap();
    let run2 = tokio::task::spawn_blocking({
        let (c, h, sid) = (c.clone(), h.clone(), sid.clone());
        move || {
            bin()
                .args([
                    "--config",
                    &c,
                    "--home",
                    &h,
                    "run",
                    "--session",
                    &sid,
                    "--format",
                    "text",
                    "second",
                ])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert_eq!(run2.status.code(), Some(0));
    assert_eq!(String::from_utf8(run2.stdout).unwrap().trim(), "two");
    let caps = bin()
        .args(["--config", &c, "--home", &h, "capabilities"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&caps.stdout).unwrap();
    assert_eq!(v["protocols"]["acp"], true);
    assert_eq!(v["protocols"]["mcp"]["client"], true);
    assert_eq!(v["protocols"]["mcp"]["server"], false);
    assert_eq!(
        v["context"]["auto_compaction"],
        "opt-in before a resumed run and after eligible tool rounds; excluded for A2A and delegated sessions"
    );

    assert!(v["sandbox"].as_str().unwrap().starts_with("none"));
}

/// `before_stop`: a checker that says continue and then blocked ends the CLI run
/// with the distinct `blocked` status and exit code 8 (never 0).
#[tokio::test(flavor = "multi_thread")]
async fn cli_before_stop_blocked_has_its_own_status_and_exit_code() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(text_body("done?")),
        ok(text_body(
            r#"{"decision":"continue","reason":"r","unmet_criteria":["u"],"next_action":"n"}"#,
        )),
        ok(text_body("cannot go on")),
        ok(text_body(
            r#"{"decision":"blocked","reason":"r","blocker":"needs a deploy token"}"#,
        )),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.extra_toml = "[hooks.before_stop]\nenabled = true\nprompt = \"Check the criteria.\"\n";
    let cfg = d.path().join("c.toml");
    std::fs::write(&cfg, s.toml()).unwrap();
    let (c, h) = (
        cfg.to_str().unwrap().to_string(),
        s.home().to_str().unwrap().to_string(),
    );
    let out = tokio::task::spawn_blocking(move || {
        bin()
            .args(["--config", &c, "--home", &h, "run", "deploy it"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(
        out.status.code(),
        Some(8),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let last: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(last["type"], "run_finished");
    assert_eq!(last["status"], "blocked");
    assert!(last["reason"].as_str().unwrap().contains("deploy token"));
    for ty in [
        "hook_configured",
        "before_stop_check",
        "before_stop_decision",
    ] {
        assert!(stdout.contains(&format!("\"type\":\"{ty}\"")), "{ty}");
    }
}

/// A checker that cannot be understood fails the run closed (exit 3, not 0).
#[tokio::test(flavor = "multi_thread")]
async fn cli_before_stop_invalid_checker_fails_closed_with_exit_3() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(text_body("done")),
        ok(text_body("sure, looks complete")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.extra_toml = "[hooks.before_stop]\nenabled = true\nprompt = \"Check the criteria.\"\n";
    let cfg = d.path().join("c.toml");
    std::fs::write(&cfg, s.toml()).unwrap();
    let (c, h) = (
        cfg.to_str().unwrap().to_string(),
        s.home().to_str().unwrap().to_string(),
    );
    let out = tokio::task::spawn_blocking(move || {
        bin()
            .args(["--config", &c, "--home", &h, "run", "t"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("\"status\":\"failed\"") && stdout.contains("before_stop_check_invalid")
    );
}

/// `show --human`: the recorded truncated flag, attempt/provider-call
/// correlation, unknown-effect warning and only the kind of a legacy provider
/// error; terminal-safe; journal byte-identical; default JSON unchanged.
#[test]
fn show_human_renders_recorded_truncation_correlation_and_warnings_safely() {
    use serde_json::json;
    let d = tempfile::tempdir().unwrap();
    let s = Setup::new(d.path(), "http://127.0.0.1:9/v1");
    let sid = "11111111-1111-4111-8111-111111111111";
    let (r1, r2) = (
        "22222222-2222-4222-8222-222222222222",
        "55555555-5555-4555-8555-555555555555",
    );
    let (a1, a2, a3) = (
        "33333333-3333-4333-8333-333333333333",
        "44444444-4444-4444-8444-444444444444",
        "66666666-6666-4666-8666-666666666666",
    );
    let jp = s.seed(sid, &[
        rec("run_admitted", json!({"run_id": r1})),
        rec("run_started", json!({"run_id": r1, "system_sha256": "x"})),
        rec("user_message", json!({"run_id": r1, "content": "SECRET-PROMPT"})),
        rec("assistant_message", json!({"run_id": r1, "content": null, "attempt_ids": [a1, a2],
            "tool_calls": [{"id": "call-\u{1b}[31mRED", "name": "read_file", "arguments": "{\"path\":\"SECRET-ARG\"}"},
                           {"id": "c2", "name": "read_file", "arguments": "{}"}]})),
        rec("tool_attempt", json!({"run_id": r1, "attempt_id": a1, "call_id": "call-\u{1b}[31mRED", "name": "read_file", "arguments": "{}", "effect": "read_only"})),
        rec("tool_result", json!({"run_id": r1, "attempt_id": a1, "call_id": "call-\u{1b}[31mRED", "status": "ok", "content": "SECRET-OUTPUT", "truncated": true})),
        rec("tool_attempt", json!({"run_id": r1, "attempt_id": a2, "call_id": "c2", "name": "read_file", "arguments": "{}", "effect": "read_only"})),
        rec("tool_result", json!({"run_id": r1, "attempt_id": a2, "call_id": "c2", "status": "ok", "content": "fine", "truncated": false})),
        rec("run_finished", json!({"run_id": r1, "status": "failed", "reason": "provider error (http_status): SERVER-BODY-SECRET"})),
        rec("run_admitted", json!({"run_id": r2})),
        rec("run_started", json!({"run_id": r2, "system_sha256": "x"})),
        rec("assistant_message", json!({"run_id": r2, "content": null, "attempt_ids": [a3],
            "tool_calls": [{"id": "c3", "name": "write_file", "arguments": "{}"}]})),
        rec("tool_attempt", json!({"run_id": r2, "attempt_id": a3, "call_id": "c3", "name": "write_file", "arguments": "{}", "effect": "write"})),
    ]);
    let before = std::fs::read(&jp).unwrap();
    let cfg = d.path().join("c.toml");
    std::fs::write(&cfg, s.toml()).unwrap();
    let home = s.home();
    let show = |extra: &[&str]| {
        let mut a = vec![
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            home.to_str().unwrap(),
            "show",
        ];
        a.extend_from_slice(extra);
        bin().args(a).output().unwrap()
    };
    let h = show(&["--human", sid]);
    assert!(
        h.status.success(),
        "{:?} {} {}",
        h.status,
        String::from_utf8_lossy(&h.stderr),
        String::from_utf8_lossy(&h.stdout)
    );
    let out = String::from_utf8(h.stdout).unwrap();
    assert!(out.contains("1 TRUNCATED at the output limit"), "{out}");
    assert!(out.contains(a1) && out.contains("call-\\x1b[31mRED") && !out.contains('\u{1b}'));
    let row1 = out.lines().find(|l| l.contains(a1)).unwrap();
    assert!(row1.contains("read_file") && row1.trim_end().ends_with("TRUNCATED"));
    let row2 = out.lines().find(|l| l.contains(a2)).unwrap();
    assert!(row2.trim_end().ends_with("no"));
    assert!(out.contains("provider error (http_status)") && !out.contains("SERVER-BODY-SECRET"));
    assert!(out.contains("UNKNOWN effect") && out.contains(a3));
    for secret in ["SECRET-PROMPT", "SECRET-ARG", "SECRET-OUTPUT"] {
        assert!(!out.contains(secret), "{secret} leaked");
    }
    // Default JSON is unchanged and still parses; the journal was not touched.
    let j = show(&[sid]);
    let v: serde_json::Value = serde_json::from_slice(&j.stdout).unwrap();
    assert_eq!(v["runs"][0]["tool_outcomes"][0]["truncated"], true);
    assert_eq!(std::fs::read(&jp).unwrap(), before);
    // Human-mode errors go to stderr, stdout stays empty.
    let e = show(&["--human", "../bad"]);
    assert_eq!(e.status.code(), Some(2));
    assert!(e.stdout.is_empty() && String::from_utf8_lossy(&e.stderr).contains("session_invalid"));
}

#[test]
fn live_result_line_uses_the_recorded_truncated_flag() {
    use soulsteads_harness::interactive::tool_result_line;
    let t = tool_result_line("read_file", "ok", "a\nb", true).unwrap();
    assert!(t.contains("[TRUNCATED at the output limit]"), "{t}");
    let n = tool_result_line("read_file", "ok", "…[truncated]", false).unwrap();
    assert!(!n.contains("TRUNCATED"), "inferred from text: {n}");
    assert!(tool_result_line("write_file", "denied", "x", false).is_none());
}
