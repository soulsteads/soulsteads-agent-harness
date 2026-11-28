//! Background command jobs (`[commands.jobs]`): explicit default-off grant,
//! same argv/sandbox/env/cwd policy as run_command, run-owned handles,
//! status/wait/cancel, timeout and owner-close process-group kill, durable
//! records and crash reconciliation without relaunch. The scripted fake
//! provider only drives tool admission; every process actually runs.
mod common;

use common::*;
use serde_json::{json, Value};
use soulsteads_harness::config::Config;
use soulsteads_harness::error::HarnessError;
use soulsteads_harness::events::{Event, VecSink};
use soulsteads_harness::policy::{ApprovalDecision, ApprovalRequest, Approver};
use soulsteads_harness::{build_engine_with, Engine, EngineOptions, RunRequest, RunStatus};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

const TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "list_dir",
    "job_start",
    "job_status",
    "job_wait",
    "job_cancel",
];
const ALLOW: &str = "approval = { job_start = \"allow\", write_file = \"allow\" }";

fn jobs_cfg(extra: &str) -> String {
    format!(
        "[commands]\nsandbox = \"none\"\nallow = [[\"sh\"], [\"python3\"]]\nenv_pass = [\"PATH\"]\n[commands.jobs]\nenabled = true\nallow = [[\"sh\"]]\ntimeout_secs = 30\nmax_starts = 2\nmax_active = 1\nmax_wait_secs = 20\n{extra}"
    )
}

fn setup<'a>(dir: &'a Path, url: &'a str, cmds: &'a str) -> Setup<'a> {
    let mut s = Setup::new(dir, url);
    s.tools = TOOLS;
    s.grants_extra = ALLOW;
    s.extra_toml = cmds;
    s
}

fn req(session: Option<String>, ack: Vec<String>) -> RunRequest {
    RunRequest {
        task: "go".into(),
        session_id: session,
        ack_interrupted: ack,
        allow_instruction_change: false,
        allow_grants_change: false,
    }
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

fn job_records(s: &Setup, sid: &str) -> Vec<Value> {
    std::fs::read_to_string(s.session_path(sid))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|v| v["kind"] == "command_job")
        .collect()
}

fn pid_alive(pid: i64) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => {
            let st = s.rsplit(')').next().unwrap_or("").trim_start();
            !st.starts_with('Z') && !st.starts_with('X')
        }
        Err(_) => false,
    }
}

fn start_args(script: &str) -> String {
    json!({"argv": ["sh", "-c", script]}).to_string()
}

#[test]
fn grants_are_explicit_and_cannot_widen_command_policy() {
    let d = tempfile::tempdir().unwrap();
    let load = |tools: &'static [&'static str], extra: String| {
        let mut s = Setup::new(d.path(), "http://127.0.0.1:9/v1");
        s.tools = tools;
        let extra: &'static str = Box::leak(extra.into_boxed_str());
        s.extra_toml = extra;
        let p = d.path().join("c.toml");
        std::fs::write(&p, s.toml()).unwrap();
        Config::load(&p)
    };
    // Granted without [commands.jobs]: refused.
    let base = "[commands]\nsandbox = \"none\"\nallow = [[\"sh\"]]\n".to_string();
    assert!(load(TOOLS, base.clone()).is_err());
    // Disabled table: refused (default-off cannot be granted around).
    assert!(load(
        TOOLS,
        format!("{base}[commands.jobs]\nenabled = false\nallow = [[\"sh\"]]\n")
    )
    .is_err());
    // A job allowlist entry that [commands].allow does not contain: refused.
    let e = load(
        TOOLS,
        format!("{base}[commands.jobs]\nenabled = true\nallow = [[\"python3\"]]\n"),
    )
    .err()
    .unwrap();
    assert!(e.to_string().contains("cannot widen"), "{e}");
    // Partial grant: refused.
    assert!(load(
        &["read_file", "job_start"],
        format!("{base}[commands.jobs]\nenabled = true\nallow = [[\"sh\"]]\n")
    )
    .is_err());
    // Out-of-range bounds: refused.
    assert!(load(
        TOOLS,
        format!("{base}[commands.jobs]\nenabled = true\nallow = [[\"sh\"]]\ntimeout_secs = 0\n")
    )
    .is_err());
    // Valid; run_command is NOT implied.
    let ok = load(
        TOOLS,
        format!("{base}[commands.jobs]\nenabled = true\nallow = [[\"sh\"]]\n"),
    )
    .unwrap();
    assert!(ok.config.grants_commands());
    assert!(!ok.config.grants.tools.iter().any(|t| t == "run_command"));
}

#[tokio::test]
async fn job_runs_in_background_while_agent_works_then_joins_exact_result() {
    let d = tempfile::tempdir().unwrap();
    let script = "for i in 1 2 3 4; do echo tick $i; sleep 0.4; done; echo built > artifact.txt; echo finished";
    let srv = PatchingServer::start(vec![
        calls_body(&[("c1", "job_start", &start_args(script))]),
        calls_body(&[
            ("c2", "job_status", r#"{"job_id":"$JOB"}"#),
            (
                "c3",
                "write_file",
                r#"{"path":"notes.txt","content":"independent work"}"#,
            ),
        ]),
        calls_body(&[("c4", "job_wait", r#"{"job_id":"$JOB","wait_secs":20}"#)]),
        text_body("done"),
    ])
    .await;
    let cmds = jobs_cfg("");
    let s = setup(d.path(), &srv.url, &cmds);
    let (e, sink) = s.engine();
    let out = e
        .run(req(None, vec![]), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{:?}", out.reason);
    let r = results(&sink);
    assert_eq!(r[0].0, "ok", "{}", r[0].1);
    let status: Value = serde_json::from_str(&r[1].1).unwrap();
    assert_eq!(status["status"], "running", "{status}");
    assert_eq!(r[2].0, "ok", "independent write ran while job ran");
    assert_eq!(
        std::fs::read_to_string(s.workspace().join("notes.txt")).unwrap(),
        "independent work"
    );
    let waited: Value = serde_json::from_str(&r[3].1).unwrap();
    let res = &waited["result"];
    assert_eq!(res["status"], "succeeded", "{waited}");
    assert_eq!(res["exit_code"], 0);
    let expected = "tick 1\ntick 2\ntick 3\ntick 4\nfinished\n";
    assert_eq!(res["stdout"]["text"], expected);
    assert_eq!(res["stdout"]["bytes"], expected.len());
    assert_eq!(
        res["stdout"]["sha256"],
        soulsteads_harness::instructions::sha256_hex(expected.as_bytes())
    );
    assert_eq!(res["persisted"], true);
    assert_eq!(
        std::fs::read_to_string(s.workspace().join("artifact.txt")).unwrap(),
        "built\n"
    );
    let states: Vec<String> = job_records(&s, &out.session_id)
        .iter()
        .map(|v| v["state"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(states, ["started", "exited", "joined", "owner_closed"]);
    // Read-only inspection shares the same records.
    let store = soulsteads_harness::journal::SessionStore::new(&s.home(), "tester");
    let v = soulsteads_harness::journal::jobs::inspect(&store, &out.session_id, None, true, 4096)
        .unwrap();
    assert_eq!(v["jobs"][0]["state"], "exited");
    assert_eq!(v["jobs"][0]["result"]["stdout"]["text"], expected);
}

#[tokio::test]
async fn argv_outside_job_allowlist_is_denied_without_running() {
    let d = tempfile::tempdir().unwrap();
    // python3 is in [commands].allow but NOT in [commands.jobs].allow.
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "job_start",
            r#"{"argv":["python3","-c","open('x','w')"]}"#,
        )])),
        ok(calls_body(&[(
            "c2",
            "job_start",
            r#"{"argv":["sh","-c","true"],"cwd":"../outside"}"#,
        )])),
        ok(text_body("done")),
    ])
    .await;
    let cmds = jobs_cfg("");
    let s = setup(d.path(), &srv.url, &cmds);
    let (e, sink) = s.engine();
    let out = e
        .run(req(None, vec![]), CancellationToken::new())
        .await
        .unwrap();
    let r = results(&sink);
    assert_eq!(r[0].0, "denied", "{}", r[0].1);
    assert!(r[0].1.contains("[commands.jobs].allow"));
    assert_ne!(r[1].0, "ok", "{}", r[1].1);
    assert!(!s.workspace().join("x").exists());
    assert!(job_records(&s, &out.session_id).is_empty());
}

#[tokio::test]
async fn timeout_and_cancel_kill_the_process_group() {
    let d = tempfile::tempdir().unwrap();
    let srv = PatchingServer::start(vec![
        calls_body(&[(
            "c1",
            "job_start",
            r#"{"argv":["sh","-c","sleep 60 & sleep 60"],"timeout_secs":1}"#,
        )]),
        calls_body(&[("c2", "job_wait", r#"{"job_id":"$JOB","wait_secs":10}"#)]),
        calls_body(&[(
            "c3",
            "job_start",
            r#"{"argv":["sh","-c","sleep 60 & sleep 60"]}"#,
        )]),
        calls_body(&[("c4", "job_cancel", r#"{"job_id":"$JOB"}"#)]),
        text_body("done"),
    ])
    .await;
    let cmds = jobs_cfg("");
    let s = setup(d.path(), &srv.url, &cmds);
    let (e, sink) = s.engine();
    let out = e
        .run(req(None, vec![]), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{:?}", out.reason);
    let r = results(&sink);
    let first: Value = serde_json::from_str(&r[0].1).unwrap();
    let waited: Value = serde_json::from_str(r[1].1.trim_start_matches("ERROR: ")).unwrap();
    assert_eq!(r[1].0, "error");
    assert_eq!(waited["result"]["status"], "timed_out", "{waited}");
    let second: Value = serde_json::from_str(&r[2].1).unwrap();
    let cancelled: Value = serde_json::from_str(&r[3].1).unwrap();
    assert_eq!(cancelled["result"]["status"], "cancelled", "{cancelled}");
    assert_eq!(cancelled["result"]["cancelled_by"], "agent");
    for pgid in [
        first["pid"].as_i64().unwrap(),
        second["pid"].as_i64().unwrap(),
    ] {
        assert!(!pid_alive(pgid));
        // No member of either group survives.
        let members = std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
            .filter(|p| {
                std::fs::read_to_string(format!("/proc/{p}/stat"))
                    .ok()
                    .and_then(|s| {
                        let f: Vec<String> = s
                            .rsplit_once(')')?
                            .1
                            .split_whitespace()
                            .map(str::to_string)
                            .collect();
                        Some(f[2] == pgid.to_string() && f[0] != "Z")
                    })
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(members, 0, "group {pgid} still has members");
    }
    let states: Vec<String> = job_records(&s, &out.session_id)
        .iter()
        .map(|v| v["state"].as_str().unwrap().to_string())
        .collect();
    assert!(
        states.contains(&"cancel_requested".to_string()),
        "{states:?}"
    );
}

#[tokio::test]
async fn run_end_closes_running_job_and_reports_uncertain() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "job_start",
            r#"{"argv":["sh","-c","sleep 60"]}"#,
        )])),
        ok(calls_body(&[(
            "c2",
            "job_start",
            r#"{"argv":["sh","-c","sleep 60"]}"#,
        )])),
        ok(text_body("done")),
    ])
    .await;
    let cmds = jobs_cfg("");
    let s = setup(d.path(), &srv.url, &cmds);
    let (e, sink) = s.engine();
    let out = e
        .run(req(None, vec![]), CancellationToken::new())
        .await
        .unwrap();
    let r = results(&sink);
    let first: Value = serde_json::from_str(&r[0].1).unwrap();
    assert_eq!(r[1].0, "denied", "max_active enforced: {}", r[1].1);
    assert_eq!(out.status, RunStatus::Uncertain, "{:?}", out.reason);
    assert!(!pid_alive(first["pid"].as_i64().unwrap()));
    let recs = job_records(&s, &out.session_id);
    let exited = recs.iter().find(|v| v["state"] == "exited").unwrap();
    assert_eq!(exited["details"]["status"], "killed_at_close");
    let closed = recs.iter().find(|v| v["state"] == "owner_closed").unwrap();
    assert_eq!(closed["details"]["running_at_close"], true);
}

#[tokio::test]
async fn lost_job_is_refused_until_acknowledged_and_never_relaunched() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("resumed")), ok(text_body("again"))]).await;
    let cmds = jobs_cfg("");
    let s = setup(d.path(), &srv.url, &cmds);
    let sid = "lostjob-0001";
    let marker = s.workspace().join("relaunch-marker");
    let args = start_args("echo x >> relaunch-marker");
    s.seed(
        sid,
        &[
            rec("run_admitted", json!({"run_id":"r1"})),
            rec("run_started", json!({"run_id":"r1","system_sha256":"x"})),
            rec("user_message", json!({"run_id":"r1","content":"go"})),
            rec("assistant_message", json!({"run_id":"r1","content":null,
                "tool_calls":[{"id":"c1","name":"job_start","arguments":args}],"attempt_ids":["a1"]})),
            rec("tool_attempt", json!({"run_id":"r1","attempt_id":"a1","call_id":"c1","name":"job_start","arguments":args,"effect":"mutating"})),
            rec("command_job", json!({"run_id":"r1","job_id":"job-0000-lost","state":"started",
                "details":{"start_attempt":"a1","pid":999999999,"proc_starttime":1,"boot_id":"other-boot"}})),
            rec("tool_result", json!({"run_id":"r1","attempt_id":"a1","call_id":"c1","status":"ok","content":"{\"job_id\":\"job-0000-lost\"}","truncated":false})),
        ],
    );
    let (e, _) = s.engine();
    let err = e
        .run(req(Some(sid.into()), vec![]), CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&err, HarnessError::InterruptedEffect(ids) if ids == &vec!["a1".to_string()]),
        "{err:?}"
    );
    let store = soulsteads_harness::journal::SessionStore::new(&s.home(), "tester");
    let v = soulsteads_harness::journal::jobs::inspect(&store, sid, None, false, 0).unwrap();
    assert_eq!(v["jobs"][0]["state"], "unknown_unowned");
    assert_eq!(v["jobs"][0]["observation_now"]["observed"], "unknown");
    let out = e
        .run(
            req(Some(sid.into()), vec!["a1".into()]),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed);
    assert!(!marker.exists(), "never relaunched");
    let recs = job_records(&s, sid);
    assert!(recs.iter().any(|v| v["state"] == "reconciled_unknown"));
    // Reconciled once; later runs need no acknowledgement and still nothing relaunches.
    let out = e
        .run(req(Some(sid.into()), vec![]), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed);
    assert!(!marker.exists());
    let v = soulsteads_harness::journal::jobs::inspect(&store, sid, None, false, 0).unwrap();
    assert_eq!(v["jobs"][0]["state"], "reconciled_unknown");
}

#[tokio::test]
async fn handles_never_cross_runs() {
    let d = tempfile::tempdir().unwrap();
    let srv = PatchingServer::start(vec![
        calls_body(&[("c1", "job_start", r#"{"argv":["sh","-c","echo hi"]}"#)]),
        calls_body(&[("c2", "job_wait", r#"{"job_id":"$JOB"}"#)]),
        text_body("one"),
        calls_body(&[("c3", "job_status", r#"{"job_id":"$JOB"}"#)]),
        text_body("two"),
    ])
    .await;
    let cmds = jobs_cfg("");
    let s = setup(d.path(), &srv.url, &cmds);
    let (e, sink) = s.engine();
    let out = e
        .run(req(None, vec![]), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed);
    let out2 = e
        .run(req(Some(out.session_id), vec![]), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out2.status, RunStatus::Completed);
    let r = results(&sink);
    assert_eq!(r[2].0, "denied", "{}", r[2].1);
}

// ---- job_start under `ask` (offline; the approver is scripted, the process is real) ----

const ASK: &str = "approval = { job_start = \"ask\", write_file = \"allow\" }";

enum Script {
    Allow,
    Deny,
    Cancel,
    Hang,
}

struct Scripted(
    Script,
    Mutex<Vec<ApprovalRequest>>,
    Arc<tokio::sync::Notify>,
);

impl Scripted {
    fn new(s: Script) -> Arc<Self> {
        Arc::new(Self(
            s,
            Mutex::new(vec![]),
            Arc::new(tokio::sync::Notify::new()),
        ))
    }
}

#[async_trait::async_trait]
impl Approver for Scripted {
    async fn approve(&self, r: &ApprovalRequest, _: &CancellationToken) -> ApprovalDecision {
        self.1.lock().unwrap().push(r.clone());
        // Signal that approval has been entered (a permit is stored if nobody
        // is waiting yet).
        self.2.notify_one();
        match self.0 {
            Script::Allow => ApprovalDecision::Allow {
                source: "test_allow".into(),
            },
            Script::Deny => ApprovalDecision::Deny {
                source: "test_deny".into(),
                reason: "operator said no to this job".into(),
            },
            Script::Cancel => ApprovalDecision::Cancelled {
                source: "test_cancel".into(),
            },
            Script::Hang => std::future::pending().await,
        }
    }
}

fn ask_engine(s: &Setup, a: Option<Arc<dyn Approver>>) -> (Engine, Arc<VecSink>) {
    let sink = Arc::new(VecSink::default());
    let e = build_engine_with(
        &s.loaded(),
        &s.home(),
        sink.clone(),
        EngineOptions {
            workspace: None,
            approver: a,
            ..Default::default()
        },
    )
    .unwrap();
    (e, sink)
}

fn ask_setup<'a>(dir: &'a Path, url: &'a str, cmds: &'a str) -> Setup<'a> {
    let mut s = setup(dir, url, cmds);
    s.grants_extra = ASK;
    s
}

fn journal_kinds(s: &Setup, sid: &str) -> Vec<String> {
    std::fs::read_to_string(s.session_path(sid))
        .unwrap()
        .lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            let k = v["kind"].as_str().unwrap().to_string();
            match v["state"].as_str() {
                Some(st) if k == "command_job" => format!("job:{st}"),
                _ => k,
            }
        })
        .collect()
}

/// Live processes whose command line contains `needle` (a unique sleep length).
fn procs_with(needle: &str) -> usize {
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.parse::<u32>().is_ok())
        })
        .filter(|e| {
            std::fs::read(e.path().join("cmdline"))
                .map(|c| String::from_utf8_lossy(&c).contains(needle))
                .unwrap_or(false)
        })
        .count()
}

fn assert_no_job_handle(s: &Setup, sid: &str) {
    assert!(job_records(s, sid).is_empty(), "no command_job record");
    let store = soulsteads_harness::journal::SessionStore::new(&s.home(), "tester");
    let v = soulsteads_harness::journal::jobs::inspect(&store, sid, None, false, 0).unwrap();
    assert_eq!(
        v["jobs"].as_array().map(|a| a.len()).unwrap_or(0),
        0,
        "no job handle in status: {v}"
    );
}

#[tokio::test]
async fn ask_approved_job_starts_after_durable_approval_then_normal_lifecycle() {
    let d = tempfile::tempdir().unwrap();
    let srv = PatchingServer::start(vec![
        calls_body(&[(
            "c1",
            "job_start",
            &start_args("echo hi; echo x >> launched"),
        )]),
        calls_body(&[("c2", "job_wait", r#"{"job_id":"$JOB","wait_secs":20}"#)]),
        text_body("done"),
    ])
    .await;
    let cmds = jobs_cfg("");
    let s = ask_setup(d.path(), &srv.url, &cmds);
    let ap = Scripted::new(Script::Allow);
    let (e, sink) = ask_engine(&s, Some(ap.clone()));
    assert_eq!(e.policy.approval_mode("job_start").as_str(), "ask");
    let out = e
        .run(req(None, vec![]), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{:?}", out.reason);
    {
        let seen = ap.1.lock().unwrap();
        assert_eq!(seen.len(), 1, "exactly one approval request");
        assert_eq!(seen[0].tool, "job_start");
        assert_eq!(seen[0].effect, "mutating");
        assert_eq!(seen[0].arguments["argv"][0], "sh");
    }
    let r = results(&sink);
    assert_eq!(r[0].0, "ok", "{}", r[0].1);
    let waited: Value = serde_json::from_str(&r[1].1).unwrap();
    assert_eq!(waited["result"]["status"], "succeeded", "{waited}");
    assert_eq!(
        std::fs::read_to_string(s.workspace().join("launched")).unwrap(),
        "x\n"
    );
    let k = journal_kinds(&s, &out.session_id);
    let pos = |n: &str| {
        k.iter()
            .position(|x| x == n)
            .unwrap_or_else(|| panic!("{n} in {k:?}"))
    };
    assert!(pos("approval_decision") < pos("tool_attempt"), "{k:?}");
    assert!(pos("tool_attempt") < pos("job:started"), "{k:?}");
    let j: Vec<Value> = std::fs::read_to_string(s.session_path(&out.session_id))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let d0 = j.iter().find(|v| v["kind"] == "approval_decision").unwrap();
    assert_eq!(d0["decision"], "allow");
    assert_eq!(d0["source"], "test_allow");
    let states: Vec<String> = job_records(&s, &out.session_id)
        .iter()
        .map(|v| v["state"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(states, ["started", "exited", "joined", "owner_closed"]);
}

#[tokio::test]
async fn ask_denied_job_never_spawns_and_model_gets_truthful_denial() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "job_start",
            &start_args("echo x >> launched; sleep 61 # nh3b05a-deny"),
        )])),
        ok(text_body("understood, not run")),
    ])
    .await;
    let cmds = jobs_cfg("");
    let s = ask_setup(d.path(), &srv.url, &cmds);
    let ap = Scripted::new(Script::Deny);
    let (e, sink) = ask_engine(&s, Some(ap.clone()));
    let out = e
        .run(req(None, vec![]), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{:?}", out.reason);
    assert_eq!(ap.1.lock().unwrap().len(), 1);
    let r = results(&sink);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].0, "denied");
    assert!(
        r[0].1.starts_with("DENIED:") && r[0].1.contains("operator said no"),
        "{}",
        r[0].1
    );
    // The model's next request carries exactly that denial as the tool result.
    let reqs = srv.requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert!(
        reqs[1].contains("DENIED: operator said no to this job"),
        "{}",
        reqs[1]
    );
    assert!(!reqs[1].contains("\"pid\""), "no pid reported to the model");
    drop(reqs);
    // Nothing was spawned.
    assert!(!s.workspace().join("launched").exists(), "no launch line");
    assert_eq!(procs_with("nh3b05a-deny"), 0, "no process");
    let k = journal_kinds(&s, &out.session_id);
    assert!(!k.contains(&"tool_attempt".to_string()), "{k:?}");
    assert!(!k.iter().any(|x| x == "job:started"), "no started record");
    assert_no_job_handle(&s, &out.session_id);
    let j: Vec<Value> = std::fs::read_to_string(s.session_path(&out.session_id))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let d0 = j.iter().find(|v| v["kind"] == "approval_decision").unwrap();
    assert_eq!(d0["decision"], "deny");
    assert_eq!(d0["source"], "test_deny");
    assert!(d0["reason"].as_str().unwrap().contains("operator said no"));
    assert!(sink
        .events()
        .iter()
        .any(|e| matches!(e.event, Event::ToolDenied { .. })));
}

#[tokio::test]
async fn ask_without_an_approver_fails_closed_for_job_start() {
    // Existing coverage: tests/policy.rs (write_file) and tests/commands.rs
    // (run_command) only; none for job_start.
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "job_start",
            &start_args("echo x >> launched; sleep 61 # nh3b05a-noappr"),
        )])),
        ok(text_body("ok")),
    ])
    .await;
    let cmds = jobs_cfg("");
    let s = ask_setup(d.path(), &srv.url, &cmds);
    let (e, sink) = s.engine(); // build_engine: default approver = DenyAsk
    let out = e
        .run(req(None, vec![]), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{:?}", out.reason);
    assert_eq!(results(&sink)[0].0, "denied");
    assert!(!s.workspace().join("launched").exists());
    assert_eq!(procs_with("nh3b05a-noappr"), 0);
    let j: Vec<Value> = std::fs::read_to_string(s.session_path(&out.session_id))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let d0 = j.iter().find(|v| v["kind"] == "approval_decision").unwrap();
    assert_eq!(d0["decision"], "deny");
    assert_eq!(d0["source"], "no_approver");
    assert_no_job_handle(&s, &out.session_id);
}

#[tokio::test]
async fn ask_cancelled_or_interrupted_during_approval_spawns_nothing() {
    for (i, hang) in [false, true].into_iter().enumerate() {
        let d = tempfile::tempdir().unwrap();
        let needle = format!("nh3b05a-cancel-{i}");
        let srv = start(vec![ok(calls_body(&[(
            "c1",
            "job_start",
            &start_args(&format!("echo x >> launched; sleep 61 # {needle}")),
        )]))])
        .await;
        let cmds = jobs_cfg("");
        let s = ask_setup(d.path(), &srv.url, &cmds);
        let cancel = CancellationToken::new();
        let (script, label) = if hang {
            (Script::Hang, "run cancel token while waiting")
        } else {
            (Script::Cancel, "approver cancelled")
        };
        let ap = Scripted::new(script);
        let (e, sink) = ask_engine(&s, Some(ap.clone()));
        if hang {
            let c = cancel.clone();
            let entered = ap.2.clone();
            tokio::spawn(async move {
                // Cancel only once the approver is actually pending.
                entered.notified().await;
                c.cancel();
            });
        }
        let t = std::time::Instant::now();
        let out = e.run(req(None, vec![]), cancel).await.unwrap();
        assert!(t.elapsed().as_secs() < 5, "{label}: ended promptly");
        assert_eq!(
            out.status,
            RunStatus::Cancelled,
            "{label}: {:?}",
            out.reason
        );
        assert!(!s.workspace().join("launched").exists(), "{label}");
        assert_eq!(procs_with(&needle), 0, "{label}: no orphan process");
        let k = journal_kinds(&s, &out.session_id);
        assert!(!k.contains(&"tool_attempt".to_string()), "{label}: {k:?}");
        assert!(
            k.contains(&"approval_decision".to_string()),
            "{label}: {k:?}"
        );
        let j: Vec<Value> = std::fs::read_to_string(s.session_path(&out.session_id))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            j.iter().find(|v| v["kind"] == "approval_decision").unwrap()["decision"],
            "cancelled",
            "{label}"
        );
        let res = j.iter().find(|v| v["kind"] == "tool_result").unwrap();
        assert_eq!(res["status"], "cancelled", "{label}");
        assert!(
            res["content"].as_str().unwrap().contains("not executed"),
            "{label}: truthful result"
        );
        assert!(results(&sink).iter().all(|(st, _)| st == "cancelled"));
        assert_no_job_handle(&s, &out.session_id);
    }
}

/// The existing `timeout_and_cancel_kill_the_process_group` runs under
/// `job_start = "allow"` only, so timeout after an approved `ask` is added here.
#[tokio::test]
async fn ask_approved_job_times_out_and_group_is_reaped() {
    let d = tempfile::tempdir().unwrap();
    let srv = PatchingServer::start(vec![
        calls_body(&[(
            "c1",
            "job_start",
            r#"{"argv":["sh","-c","sleep 61 & sleep 61 # nh3b05a-timeout"],"timeout_secs":1}"#,
        )]),
        calls_body(&[("c2", "job_wait", r#"{"job_id":"$JOB","wait_secs":10}"#)]),
        text_body("done"),
    ])
    .await;
    let cmds = jobs_cfg("");
    let s = ask_setup(d.path(), &srv.url, &cmds);
    let ap = Scripted::new(Script::Allow);
    let (e, sink) = ask_engine(&s, Some(ap.clone()));
    let out = e
        .run(req(None, vec![]), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{:?}", out.reason);
    assert_eq!(ap.1.lock().unwrap().len(), 1, "only job_start asked");
    let r = results(&sink);
    let first: Value = serde_json::from_str(&r[0].1).unwrap();
    let waited: Value = serde_json::from_str(r[1].1.trim_start_matches("ERROR: ")).unwrap();
    assert_eq!(waited["result"]["status"], "timed_out", "{waited}");
    let pgid = first["pid"].as_i64().unwrap();
    assert!(!pid_alive(pgid));
    assert_eq!(procs_with("nh3b05a-timeout"), 0, "whole group reaped");
    let k = journal_kinds(&s, &out.session_id);
    let pos = |n: &str| k.iter().position(|x| x == n).unwrap();
    assert!(pos("approval_decision") < pos("job:started"), "{k:?}");
    let recs = job_records(&s, &out.session_id);
    let exited = recs.iter().find(|v| v["state"] == "exited").unwrap();
    assert_eq!(exited["details"]["status"], "timed_out", "{exited}");
}

/// A scripted provider that substitutes `$JOB` with the most recent job id
/// returned by a `job_start` tool result in the request it answers.
struct PatchingServer {
    url: String,
}

impl PatchingServer {
    async fn start(bodies: Vec<String>) -> Self {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        soulsteads_harness::tls::ensure_provider();
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", l.local_addr().unwrap());
        let q = Arc::new(Mutex::new(std::collections::VecDeque::from(bodies)));
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = l.accept().await else {
                    return;
                };
                let q = q.clone();
                tokio::spawn(async move {
                    let mut buf = vec![];
                    let mut tmp = [0u8; 8192];
                    let (he, cl) = loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let h = String::from_utf8_lossy(&buf[..p]).to_lowercase();
                            let cl = h
                                .lines()
                                .find_map(|l| {
                                    l.strip_prefix("content-length:")
                                        .map(|v| v.trim().parse().unwrap_or(0))
                                })
                                .unwrap_or(0usize);
                            break (p + 4, cl);
                        }
                    };
                    while buf.len() < he + cl {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = String::from_utf8_lossy(&buf[he..]).into_owned();
                    let job = last_job_id(&body);
                    let step = q.lock().unwrap().pop_front().unwrap_or_default();
                    let step = step.replace("$JOB", &job);
                    let resp = format!(
                        "HTTP/1.1 200 X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        step.len(),
                        step
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        Self { url }
    }
}

fn last_job_id(request: &str) -> String {
    let v: Value = serde_json::from_str(request).unwrap_or(Value::Null);
    let mut id = String::new();
    for m in v["messages"].as_array().into_iter().flatten() {
        if m["role"] == "tool" {
            if let Some(c) = m["content"].as_str() {
                if let Ok(t) = serde_json::from_str::<Value>(c) {
                    if t["status"] == "running" && t["pid"].is_number() && t["argv"].is_array() {
                        id = t["job_id"].as_str().unwrap_or("").to_string();
                    }
                }
            }
        }
    }
    id
}
