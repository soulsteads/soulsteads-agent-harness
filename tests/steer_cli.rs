//! NH3-B07b: `steer` / `steer-status` / `capabilities` through the REAL binary.
//! A scripted model server's per-request hook runs while the run (a real
//! `run` child process) holds the session lock, so no timing margins exist.
mod common;

use common::*;
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

const BIN: &str = env!("CARGO_BIN_EXE_soulsteads-harness");

fn cli(cfg: &Path, home: &Path, args: &[&str], stdin: Option<&str>) -> (i32, Value) {
    let mut c =
        Command::new(std::env::var_os("SOULSTEADS_STEER_TEST_BIN").unwrap_or_else(|| BIN.into()));
    c.args([
        "--config",
        cfg.to_str().unwrap(),
        "--home",
        home.to_str().unwrap(),
    ])
    .args(args)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    let mut ch = c.spawn().unwrap();
    drop(
        ch.stdin
            .take()
            .map(|mut i| i.write_all(stdin.unwrap_or("").as_bytes())),
    );
    let o = ch.wait_with_output().unwrap();
    let text = String::from_utf8(o.stdout).unwrap();
    let v = serde_json::from_str(text.lines().last().unwrap_or("null")).unwrap_or(Value::Null);
    (o.status.code().unwrap(), v)
}

fn sid_of(home: &Path) -> Option<String> {
    let d = home.join("agents/tester/sessions");
    std::fs::read_dir(d).ok()?.flatten().find_map(|e| {
        e.file_name()
            .to_string_lossy()
            .strip_suffix(".jsonl")
            .map(String::from)
    })
}

/// Fake model server; `hook(n)` runs when request `n` has arrived.
async fn serve(
    steps: Vec<String>,
    hook: impl Fn(usize) + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    serve_driver(move |n, _| {
        hook(n);
        steps
            .get(n - 1)
            .cloned()
            .unwrap_or_else(|| text_body("end"))
    })
    .await
}

async fn serve_driver(
    respond: impl Fn(usize, &str) -> String + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    soulsteads_harness::tls::ensure_provider();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", l.local_addr().unwrap());
    let reqs = Arc::new(Mutex::new(vec![]));
    let (r2, respond) = (reqs.clone(), Arc::new(respond));
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else {
                return;
            };
            let (reqs, respond) = (r2.clone(), respond.clone());
            tokio::spawn(async move {
                let mut buf = vec![];
                let mut tmp = [0u8; 8192];
                loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let h = String::from_utf8_lossy(&buf[..p]).to_lowercase();
                        let cl: usize = h
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("content-length:")
                                    .map(|v| v.trim().parse().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if buf.len() >= p + 4 + cl {
                            buf.drain(..p + 4);
                            break;
                        }
                    }
                }
                let request = String::from_utf8(buf).unwrap();
                let n = {
                    let mut r = reqs.lock().unwrap();
                    r.push(request.clone());
                    r.len()
                };
                let step = tokio::task::block_in_place(|| respond(n, &request));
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
    (url, reqs)
}

fn tool() -> String {
    calls_body(&[("c", "list_dir", r#"{"path":"."}"#)])
}

struct Env {
    cfg: PathBuf,
    home: PathBuf,
}

/// Run `hook` at request 1 of a real `run` process; returns env, session id,
/// the run's exit code and the recorded model requests.
async fn with_live_run(
    d: &Path,
    hook: impl Fn(&Env, &str) + Send + Sync + 'static,
) -> (Env, String, i32, Vec<String>) {
    let cfgp = d.join("tester.toml");
    let home = d.join("home");
    let (c2, h2) = (cfgp.clone(), home.clone());
    let (url, reqs) = serve(vec![tool(), text_body("done")], move |n| {
        if n == 1 {
            let sid = sid_of(&h2).expect("session exists while the run holds it");
            hook(
                &Env {
                    cfg: c2.clone(),
                    home: h2.clone(),
                },
                &sid,
            );
        }
    })
    .await;
    let s = Setup::new(d, &url);
    std::fs::write(&cfgp, s.toml()).unwrap();
    let env = Env {
        cfg: cfgp.clone(),
        home: home.clone(),
    };
    let code = tokio::task::spawn_blocking(move || cli(&cfgp, &home, &["run", "go"], None).0)
        .await
        .unwrap();
    let sid = sid_of(&env.home).unwrap();
    let r = reqs.lock().unwrap().clone();
    (env, sid, code, r)
}

fn steer(e: &Env, sid: &str, text: &str, stdin: Option<&str>) -> (i32, Value) {
    cli(&e.cfg, &e.home, &["steer", sid, text], stdin)
}

fn status(e: &Env, sid: &str, id: &str) -> (i32, Value) {
    cli(&e.cfg, &e.home, &["steer-status", sid, id], None)
}

#[tokio::test(flavor = "multi_thread")]
async fn steer_enqueues_then_run_drains_and_status_reads_the_journal() {
    let d = tempfile::tempdir().unwrap();
    type Seen = (i32, Value, Value, Value);
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let s2 = seen.clone();
    let (e, sid, code, reqs) = with_live_run(d.path(), move |e, sid| {
        let (c1, a) = steer(e, sid, "use the other file", None);
        let id = a["followup_id"].as_str().unwrap_or("").to_string();
        let before = status(e, sid, &id).1; // still only in the inbox
        let (bc, b) = steer(e, sid, "-", Some("")); // empty stdin is refused
        assert_eq!((bc, b["reason"].as_str()), (2, Some("empty_body")));
        let (_, c) = steer(e, sid, "-", Some("from stdin\nline two"));
        s2.lock().unwrap().push((c1, a, before, c));
    })
    .await;
    assert_eq!(code, 0);
    let (c1, a, before, c) = seen.lock().unwrap().remove(0);
    assert_eq!(c1, 0);
    assert_eq!(
        (a["state"].as_str(), a["seq"].as_u64()),
        (Some("queued"), Some(1)),
        "{a}"
    );
    assert_eq!(before["state"], "queued", "{before}");
    assert_eq!(before["source"], "inbox");
    assert_eq!(
        (c["state"].as_str(), c["seq"].as_u64()),
        (Some("queued"), Some(2)),
        "{c}"
    );
    // request 2 carried both follow-ups, FIFO, stdin text intact
    let r2 = &reqs[1];
    let (p1, p2) = (
        r2.find("use the other file").unwrap(),
        r2.find("from stdin").unwrap(),
    );
    assert!(p1 < p2 && r2.contains("line two"));
    for v in [&a, &c] {
        let id = v["followup_id"].as_str().unwrap();
        let (code, st) = status(&e, &sid, id);
        assert_eq!(
            (code, st["state"].as_str(), st["source"].as_str()),
            (0, Some("injected"), Some("journal")),
            "{st}"
        );
    }
    // a finished session takes no more steering; the earlier id stays injected
    let (code, v) = steer(&e, &sid, "too late", None);
    assert_eq!(
        (code, v["state"].as_str(), v["reason"].as_str()),
        (2, Some("rejected"), Some("session_not_running"))
    );
    // an id nobody ever saw is unknown, never guessed
    let (code, v) = status(&e, &sid, "nope");
    assert_eq!((code, v["state"].as_str()), (2, Some("unknown")));
}

#[tokio::test(flavor = "multi_thread")]
async fn rejections_are_nonzero_and_carry_a_stable_reason() {
    let d = tempfile::tempdir().unwrap();
    let out: Arc<Mutex<Vec<(i32, Value)>>> = Arc::default();
    let o2 = out.clone();
    let (e, _sid, _, _) = with_live_run(d.path(), move |e, sid| {
        let mut o = o2.lock().unwrap();
        o.push(steer(e, "no-such-session", "x", None));
        o.push(steer(e, sid, &"a".repeat(8 * 1024 + 1), None)); // argument over the cap
        o.push(steer(e, sid, "-", Some(&"b".repeat(1 << 20)))); // stdin is bounded
        o.push(steer(e, sid, "  ", None));
        let exact = "c".repeat(8 * 1024);
        o.push(steer(e, sid, &exact, None)); // exactly at the cap is accepted
        for _ in 0..7 {
            o.push(steer(e, sid, "fill", None));
        }
        o.push(steer(e, sid, "overflow", None));
    })
    .await;
    let o = out.lock().unwrap();
    let r = |i: usize| {
        (
            o[i].0,
            o[i].1["state"].as_str().unwrap_or("?").to_string(),
            o[i].1["reason"].as_str().unwrap_or("?").to_string(),
        )
    };
    assert_eq!(r(0), (2, "rejected".into(), "no_such_session".into()));
    assert_eq!(r(1), (2, "rejected".into(), "too_large".into()));
    assert_eq!(r(2), (2, "rejected".into(), "too_large".into()));
    assert_eq!(r(3), (2, "rejected".into(), "empty_body".into()));
    assert_eq!((o[4].0, o[4].1["state"].as_str()), (0, Some("queued")));
    assert_eq!(o[11].0, 0, "8th queued item is accepted");
    assert_eq!(r(12), (2, "rejected".into(), "queue_full".into()));
    assert!(o[12].1["followup_id"].is_null() && o[12].1["seq"].is_null());
    let _ = e;
}

#[tokio::test(flavor = "multi_thread")]
async fn status_reports_rejected_with_reason_when_the_run_ended_first() {
    // The run finishes at request 2 and never drains a follow-up enqueued
    // straight after that checkpoint; settle journals rejected(owner_run_ended).
    let d = tempfile::tempdir().unwrap();
    let id: Arc<Mutex<String>> = Arc::default();
    let i2 = id.clone();
    let (url, _r) = serve(vec![tool(), text_body("done")], move |n| {
        if n == 2 {
            let cfg = PathBuf::from(std::env::var("NH3B07B_CFG").unwrap());
            let home = PathBuf::from(std::env::var("NH3B07B_HOME").unwrap());
            let sid = sid_of(&home).unwrap();
            let (_, v) = cli(&cfg, &home, &["steer", &sid, "after the checkpoint"], None);
            *i2.lock().unwrap() = v["followup_id"].as_str().unwrap().to_string();
        }
    })
    .await;
    let s = Setup::new(d.path(), &url);
    let cfg = d.path().join("tester.toml");
    std::fs::write(&cfg, s.toml()).unwrap();
    let home = d.path().join("home");
    std::env::set_var("NH3B07B_CFG", &cfg);
    std::env::set_var("NH3B07B_HOME", &home);
    let (c2, h2) = (cfg.clone(), home.clone());
    let code = tokio::task::spawn_blocking(move || cli(&c2, &h2, &["run", "go"], None).0)
        .await
        .unwrap();
    assert_eq!(code, 0);
    let sid = sid_of(&home).unwrap();
    let id = id.lock().unwrap().clone();
    let e = Env { cfg, home };
    let (code, v) = status(&e, &sid, &id);
    assert_eq!(
        (code, v["state"].as_str(), v["reason"].as_str()),
        (0, Some("rejected"), Some("owner_run_ended")),
        "{v}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn capabilities_are_truthful_and_acp_a2a_advertise_no_steering() {
    let d = tempfile::tempdir().unwrap();
    let (url, _) = serve(vec![], |_| {}).await;
    let s = Setup::new(d.path(), &url);
    let cfg = d.path().join("tester.toml");
    std::fs::write(&cfg, s.toml()).unwrap();
    let home = d.path().join("home");
    let (code, caps) = cli(&cfg, &home, &["capabilities"], None);
    assert_eq!(code, 0);
    let st = &caps["followups"]["steering"];
    assert_eq!(st["supported"], true);
    assert_eq!(st["delivery"], "cli-inbox only; not via ACP/A2A");
    assert_eq!(st["acp_enabled"], false);
    assert_eq!(st["max_bytes"], 8192);
    assert_eq!(
        caps["followups"]["jobs"], false,
        "jobs are not granted in this config"
    );
    assert_eq!(caps["followups"]["job_notification_injection"], false);
    assert_eq!(caps["protocols"]["a2a"]["push_notifications"], false);

    // ACP: the real `acp` process's initialize response.
    let mut ch = Command::new(BIN)
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            home.to_str().unwrap(),
            "acp",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut i = ch.stdin.take().unwrap();
    writeln!(i, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1,"clientCapabilities":{{}}}}}}"#).unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(ch.stdout.as_mut().unwrap()),
        &mut line,
    )
    .unwrap();
    drop(i);
    let _ = ch.kill();
    let _ = ch.wait();
    let acp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        acp["result"]["agentCapabilities"]["loadSession"], true,
        "{acp}"
    );
    let flat = acp.to_string().to_lowercase();
    for w in ["steer", "follow", "inbox"] {
        assert!(
            !flat.contains(w),
            "ACP initialize must not mention {w}: {acp}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a2a_agent_card_advertises_no_steering_and_no_push() {
    use soulsteads_harness::a2a;
    let d = tempfile::tempdir().unwrap();
    let (url, _) = serve(vec![], |_| {}).await;
    let mut s = Setup::new(d.path(), &url);
    std::env::set_var(
        "NH3B07B_A2A_TOKEN",
        "tok-nh3b07b-0123456789-abcdefghijklmnopqrstuvwxyz",
    );
    s.extra_toml =
        "\n[a2a]\nenabled = true\nbind = \"127.0.0.1:0\"\ntoken_env = \"NH3B07B_A2A_TOKEN\"\n";
    let srv = a2a::start(s.loaded(), s.home()).await.unwrap();
    let card: Value = reqwest::get(format!(
        "http://{}/.well-known/agent-card.json",
        srv.local_addr()
    ))
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(card["capabilities"]["pushNotifications"], false);
    let flat = card.to_string().to_lowercase();
    for w in ["steer", "follow", "inbox"] {
        assert!(!flat.contains(w), "agent card must not mention {w}: {card}");
    }
    srv.shutdown().await;
}

fn owned_fixture(root: &Path, url: &str) -> Env {
    let children = root.join("children");
    std::fs::create_dir(&children).unwrap();
    let policy = format!(
        r#"
[delegation]
enabled = true
children_root = "{}"
instructions = "Owned child fixture."
tools = ["list_dir", "write_file"]
max_requests = 8
max_tool_calls = 12
deadline_secs = 30
max_output_tokens = 512
artifacts = ["result.txt"]

[delegation.roles.label-writer]
instructions = "Prepare the label in the confined workspace."
tools = ["list_dir", "write_file"]
"#,
        children.display()
    );
    let mut setup = Setup::new(root, url);
    setup.tools = &["child_start", "child_wait", "list_dir", "write_file"];
    setup.extra_toml = &policy;
    let config = root.join("tester.toml");
    std::fs::write(&config, setup.toml()).unwrap();
    Env {
        cfg: config,
        home: root.join("home"),
    }
}

fn owned_records(env: &Env, sid: &str) -> Vec<Value> {
    let data =
        std::fs::read_to_string(env.home.join(format!("agents/tester/sessions/{sid}.jsonl")))
            .unwrap();
    data.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn child_start() -> String {
    calls_body(&[(
        "start",
        "child_start",
        r#"{"task":"Prepare a fixture artifact."}"#,
    )])
}

fn child_wait(owned: &Value) -> String {
    calls_body(&[(
        "wait",
        "child_wait",
        &serde_json::json!({"handle":owned["task_id"],"wait_ms":30000}).to_string(),
    )])
}

#[tokio::test(flavor = "multi_thread")]
async fn steer_owned_child_at_checkpoints_and_read_terminal_outcomes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let e = Env {
        cfg: root.join("tester.toml"),
        home: root.join("home"),
    };
    let ids = Arc::new(Mutex::new(Vec::new()));
    let ids_in = ids.clone();
    let step = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (url, requests) = serve_driver(move |n, raw| {
        let req: Value = serde_json::from_str(raw).unwrap();
        if n == 1 {
            return calls_body(&[(
                "start",
                "child_start",
                r#"{"task":"Prepare a fixture artifact.","role":"label-writer"}"#,
            )]);
        }
        let sid = sid_of(&e.home).unwrap();
        let parent = owned_records(&e, &sid);
        let owned = parent
            .iter()
            .find(|v| v["kind"] == "child_started")
            .unwrap();
        assert_eq!(owned["role"], "label-writer");
        let handle = owned["task_id"].as_str().unwrap();
        if req["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["function"]["name"] == "child_start")
        {
            if parent.iter().any(|v| v["kind"] == "child_finished") {
                return text_body("parent done");
            }
            return child_wait(owned);
        }
        let phase = step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let send = |text| {
            cli(
                &e.cfg,
                &e.home,
                &["steer", &sid, text, "--child", handle],
                None,
            )
        };
        let read = |id| {
            cli(
                &e.cfg,
                &e.home,
                &["steer-status", &sid, id, "--child", handle],
                None,
            )
        };
        if phase == 0 {
            let foreign = cli(
                &e.cfg,
                &e.home,
                &[
                    "steer",
                    &sid,
                    "wrong target",
                    "--child",
                    "ffffffff-ffff-ffff-ffff-ffffffffffff",
                ],
                None,
            );
            assert_eq!(
                (foreign.0, foreign.1["state"].as_str()),
                (2, Some("rejected")),
                "{foreign:?}"
            );
            let too_large = cli(
                &e.cfg,
                &e.home,
                &["steer", &sid, "-", "--child", handle],
                Some(&"x".repeat(8193)),
            );
            assert_eq!(too_large.1["reason"], "too_large");
            let child_cfg = e.cfg.with_file_name("direct-child.toml");
            std::fs::write(
                &child_cfg,
                format!("[agent]\nid = \"{0}\"\n[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"fixture\"\n",owned["child_agent"].as_str().unwrap()),
            ).unwrap();
            let direct = cli(
                &child_cfg,
                Path::new(owned["home"].as_str().unwrap()),
                &["steer", owned["child_session"].as_str().unwrap(), "direct correction"],
                None,
            );
            assert_eq!(direct.1["state"], "rejected", "{direct:?}");
            let admission = std::fs::File::open(e.home.join(format!(
                "agents/tester/sessions/{sid}.inbox/.admission.lock"
            )))
            .unwrap();
            admission.lock().unwrap();
            let mut queueing = Command::new(
                std::env::var_os("SOULSTEADS_STEER_TEST_BIN").unwrap_or_else(|| BIN.into()),
            )
            .args(["--config",e.cfg.to_str().unwrap(),"--home",e.home.to_str().unwrap(),
                "steer",&sid,"Use the corrected label: marigold.","--child",handle])
            .stdout(Stdio::piped()).spawn().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(150));
            let escaped = queueing.try_wait().unwrap().is_some();
            drop(admission);
            let result = queueing.wait_with_output().unwrap();
            assert!(!escaped, "child enqueue bypassed the parent's admission lock");
            let queued = (result.status.code().unwrap(),serde_json::from_slice::<Value>(&result.stdout).unwrap());
            assert_eq!(
                (queued.0, queued.1["state"].as_str()),
                (0, Some("queued")),
                "{queued:?}"
            );
            let id = queued.1["followup_id"].as_str().unwrap();
            assert_eq!(read(id).1["state"], "queued");
            ids_in.lock().unwrap().push(id.to_owned());
            tool()
        } else if phase == 1 {
            assert!(raw.contains("Use the corrected label: marigold."));
            let ids = ids_in.lock().unwrap();
            assert_eq!(read(&ids[0]).1["state"], "injected");
            calls_body(&[(
                "write",
                "write_file",
                r#"{"path":"result.txt","content":"marigold"}"#,
            )])
        } else {
            let late = send("Arrived after the last checkpoint.");
            assert_eq!(late.1["state"], "queued");
            ids_in
                .lock()
                .unwrap()
                .push(late.1["followup_id"].as_str().unwrap().to_owned());
            text_body("child done")
        }
    })
    .await;
    let e = owned_fixture(&root, &url);
    let (cfg, home) = (e.cfg.clone(), e.home.clone());
    assert_eq!(
        tokio::task::spawn_blocking(move || cli(&cfg, &home, &["run", "go"], None).0)
            .await
            .unwrap(),
        0
    );
    let sid = sid_of(&e.home).unwrap();
    let records = owned_records(&e, &sid);
    let owned = records
        .iter()
        .find(|v| v["kind"] == "child_started")
        .unwrap();
    let handle = owned["task_id"].as_str().unwrap();
    let ids = ids.lock().unwrap();
    let status_of = |id| {
        cli(
            &e.cfg,
            &e.home,
            &["steer-status", &sid, id, "--child", handle],
            None,
        )
        .1
    };
    assert_eq!(status_of(&ids[0])["state"], "injected");
    let late = status_of(&ids[1]);
    assert_eq!(late["state"], "rejected");
    assert_eq!(late["reason"], "owner_run_ended");
    let terminal = cli(
        &e.cfg,
        &e.home,
        &["steer", &sid, "terminal correction", "--child", handle],
        None,
    );
    assert_eq!(
        (terminal.0, terminal.1["state"].as_str()),
        (2, Some("rejected"))
    );
    assert_eq!(
        std::fs::read(
            root.join("children")
                .join(handle)
                .join("workspace/result.txt")
        )
        .unwrap(),
        b"marigold"
    );
    let wire = requests.lock().unwrap();
    assert_eq!(
        wire.iter()
            .filter(|line| line.contains("Use the corrected label: marigold."))
            .count(),
        2
    );
    assert!(wire
        .iter()
        .all(|line| !line.contains("Arrived after the last checkpoint.")
            && !line.contains("wrong target")));
    assert!(wire
        .iter()
        .filter(|line| line.contains("child_start"))
        .all(|line| !line.contains("Use the corrected label")));
}

#[tokio::test(flavor = "multi_thread")]
async fn owned_child_process_loss_rejects_pending_without_replaying() {
    use std::sync::atomic::{AtomicU32, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let (cfg, home) = (root.join("tester.toml"), root.join("home"));
    let (test_cfg, test_home) = (cfg.clone(), home.clone());
    let pid = Arc::new(AtomicU32::new(0));
    let hook_pid = pid.clone();
    let observed = Arc::new(Mutex::new(None));
    let hook_observed = observed.clone();
    let (url, wire) = serve_driver(move |n, raw| {
        if n == 1 {
            return child_start();
        }
        let sid = sid_of(&test_home).unwrap();
        let e = Env {
            cfg: test_cfg.clone(),
            home: test_home.clone(),
        };
        let parent = owned_records(&e, &sid);
        let owned = parent
            .iter()
            .find(|v| v["kind"] == "child_started")
            .unwrap();
        let request: Value = serde_json::from_str(raw).unwrap();
        if request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["function"]["name"] == "child_start")
        {
            return child_wait(owned);
        }
        let handle = owned["task_id"].as_str().unwrap();
        let (code, queued) = cli(
            &e.cfg,
            &e.home,
            &[
                "steer",
                &sid,
                "Never replay this correction.",
                "--child",
                handle,
            ],
            None,
        );
        assert_eq!((code, queued["state"].as_str()), (0, Some("queued")));
        let id = queued["followup_id"].as_str().unwrap();
        assert_eq!(
            cli(
                &e.cfg,
                &e.home,
                &["steer-status", &sid, id, "--child", handle],
                None
            )
            .1["state"],
            "queued"
        );
        *hook_observed.lock().unwrap() = Some((sid, handle.to_owned(), id.to_owned()));
        let owned_pid = hook_pid.load(Ordering::SeqCst);
        assert!(owned_pid > 0);
        assert!(Command::new("kill")
            .args(["-KILL", &owned_pid.to_string()])
            .status()
            .unwrap()
            .success());
        text_body("This response arrives after process loss.")
    })
    .await;
    owned_fixture(&root, &url);
    let (run_cfg, run_home) = (cfg.clone(), home.clone());
    let child = tokio::task::spawn_blocking(move || {
        let child = Command::new(
            std::env::var_os("SOULSTEADS_STEER_TEST_BIN").unwrap_or_else(|| BIN.into()),
        )
        .args([
            "--config",
            run_cfg.to_str().unwrap(),
            "--home",
            run_home.to_str().unwrap(),
            "run",
            "go",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
        pid.store(child.id(), Ordering::SeqCst);
        child.wait_with_output().unwrap().status
    })
    .await
    .unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(child.signal(), Some(9));
    let (sid, handle, id) = observed.lock().unwrap().take().unwrap();
    let after = cli(
        &cfg,
        &home,
        &["steer-status", &sid, &id, "--child", &handle],
        None,
    );
    assert_eq!(
        (
            after.0,
            after.1["state"].as_str(),
            after.1["reason"].as_str()
        ),
        (0, Some("rejected"), Some("owner_run_ended"))
    );
    let parent = owned_records(
        &Env {
            cfg: cfg.clone(),
            home: home.clone(),
        },
        &sid,
    );
    let owned = parent
        .iter()
        .find(|row| row["kind"] == "child_started")
        .unwrap();
    let child_journal = Path::new(owned["home"].as_str().unwrap()).join(format!(
        "agents/{}/sessions/{}.jsonl",
        owned["child_agent"].as_str().unwrap(),
        owned["child_session"].as_str().unwrap()
    ));
    let partial = b"{\"ts_ms\":1,\"kind\":\"follow_up";
    std::fs::OpenOptions::new()
        .append(true)
        .open(&child_journal)
        .unwrap()
        .write_all(partial)
        .unwrap();
    let bytes = std::fs::read(&child_journal).unwrap();
    let torn = cli(
        &cfg,
        &home,
        &["steer-status", &sid, &id, "--child", &handle],
        None,
    );
    assert_eq!(torn.1, after.1, "{torn:?}");
    assert_eq!(std::fs::read(child_journal).unwrap(), bytes);
    let n = wire.lock().unwrap().len();
    let resumed = cli(&cfg, &home, &["run", "--session", &sid, "continue"], None);
    assert_ne!(resumed.0, 0);
    assert!(
        resumed.1.to_string().contains("interrupted owned child"),
        "{resumed:?}"
    );
    assert_eq!(wire.lock().unwrap().len(), n);
    let records = owned_records(&Env { cfg, home }, &sid);
    assert_eq!(
        records
            .iter()
            .filter(|v| v["kind"] == "child_started")
            .count(),
        1
    );
    assert!(wire
        .lock()
        .unwrap()
        .iter()
        .all(|line| !line.contains("Never replay this correction.")));
    assert!(!root
        .join("children")
        .join(&handle)
        .join("workspace/result.txt")
        .exists());
}
