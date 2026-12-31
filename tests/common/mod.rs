//! Test-only in-process fake OpenAI-compatible server. This SUPPLEMENTS the live
//! real-model proof; it never replaces it.
#![allow(dead_code)]

use serde_json::{json, Value};
use soulsteads_harness::config::Config;
use soulsteads_harness::events::VecSink;
use soulsteads_harness::instructions::sha256_hex;
use soulsteads_harness::{build_engine, Engine, RunRequest};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A 1 × 1 red RGB PNG fixture.
pub const PNG64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

#[derive(Clone)]
pub struct Step {
    pub delay_ms: u64,
    pub status: u16,
    pub body: String,
}

pub struct FakeServer {
    pub url: String,
    pub requests: Arc<Mutex<Vec<String>>>,
}

/// One raw journal record: `{"ts_ms":1,"kind":kind, ...fields}`.
pub fn rec(kind: &str, fields: Value) -> Value {
    let mut v = json!({"ts_ms": 1, "kind": kind});
    for (k, x) in fields.as_object().unwrap() {
        v[k] = x.clone();
    }
    v
}

pub fn request(sid: Option<&str>, task: &str) -> RunRequest {
    RunRequest {
        task: task.into(),
        session_id: sid.map(str::to_string),
        ack_interrupted: vec![],
        allow_instruction_change: false,
        allow_grants_change: false,
    }
}

pub fn history_steps() -> Vec<Step> {
    vec![
        ok(calls_body(&[("a", "read_file", r#"{"path":"old.txt"}"#)])),
        ok(text_body("Earlier task done with evidence.")),
        ok(calls_body(&[("b", "read_file", r#"{"path":"new.txt"}"#)])),
        ok(text_body("Recent task still has pending operator review.")),
    ]
}

pub fn ok(body: String) -> Step {
    Step {
        delay_ms: 0,
        status: 200,
        body,
    }
}

pub fn text_body(text: &str) -> String {
    serde_json::json!({"model":"fake-served","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":text}}],"usage":{"prompt_tokens":1,"completion_tokens":1}}).to_string()
}

/// calls: (id, name, raw arguments string)
pub fn calls_body(calls: &[(&str, &str, &str)]) -> String {
    let tcs: Vec<_> = calls
        .iter()
        .map(|(id, n, a)| serde_json::json!({"id":id,"type":"function","function":{"name":n,"arguments":a}}))
        .collect();
    serde_json::json!({"choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":tcs}}]}).to_string()
}

/// SSE body of chat-completion chunks (`data: {json}\n\n` each, then
/// `data: [DONE]`).
pub fn sse(chunks: &[serde_json::Value]) -> String {
    let mut s = String::new();
    for c in chunks {
        s.push_str(&format!("data: {c}\n\n"));
    }
    s.push_str("data: [DONE]\n\n");
    s
}

pub async fn start(steps: Vec<Step>) -> FakeServer {
    start_with_reply_headers(steps.into_iter().map(|step| (step, "")).collect()).await
}

pub async fn start_with_reply_headers(steps: Vec<(Step, &'static str)>) -> FakeServer {
    start_inner(steps, None, false).await.0
}

/// Close the first response one byte before its advertised Content-Length.
/// The full scripted body is delivered before the HTTP body read error.
pub async fn start_with_truncated_first_response(steps: Vec<Step>) -> FakeServer {
    start_inner(
        steps.into_iter().map(|step| (step, "")).collect(),
        None,
        true,
    )
    .await
    .0
}

/// Start the fake server with one scripted response held until the test releases it.
/// The request-received signal is sent only after the scripted provider request is
/// recorded, making it a deterministic coordination point for concurrency tests.
pub async fn start_with_response_gate(
    steps: Vec<Step>,
    gated_step: usize,
) -> (
    FakeServer,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (received_tx, received_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let (server, _) = start_inner(
        steps.into_iter().map(|step| (step, "")).collect(),
        Some((gated_step, received_tx, release_rx)),
        false,
    )
    .await;
    (server, received_rx, release_tx)
}

async fn start_inner(
    steps: Vec<(Step, &'static str)>,
    gate: Option<(
        usize,
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    truncate_first: bool,
) -> (FakeServer, ()) {
    // Tests build their own `reqwest::Client`s; the product installs the TLS
    // provider itself before it builds one (see `soulsteads_harness::tls`).
    soulsteads_harness::tls::ensure_provider();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(vec![]));
    let reqs = requests.clone();
    let steps = Arc::new(Mutex::new(std::collections::VecDeque::from(steps)));
    let gate = gate.map(|(index, received, release)| {
        std::sync::Arc::new(tokio::sync::Mutex::new(Some((index, received, release))))
    });
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let reqs = reqs.clone();
            let steps = steps.clone();
            let gate = gate.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let (head_end, clen) = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..p]).to_lowercase();
                        let cl = head
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        break (p + 4, cl);
                    }
                };
                while buf.len() < head_end + clen {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let ((step, extra_headers), request_index) = {
                    // Observers use the request log as a cutpoint. Reserve the
                    // response and publish the request in the same order.
                    let mut log = reqs.lock().unwrap();
                    let request_index = log.len();
                    let step = steps.lock().unwrap().pop_front().unwrap_or((
                        Step {
                            delay_ms: 0,
                            status: 500,
                            body: "no scripted step".into(),
                        },
                        "",
                    ));
                    log.push(String::from_utf8_lossy(&buf[head_end..]).into_owned());
                    (step, request_index)
                };
                if let Some(gate) = &gate {
                    let held = {
                        let mut gate = gate.lock().await;
                        if gate
                            .as_ref()
                            .is_some_and(|(index, _, _)| *index == request_index)
                        {
                            gate.take()
                        } else {
                            None
                        }
                    };
                    if let Some((_, received, release)) = held {
                        let _ = received.send(());
                        let _ = release.await;
                    }
                }
                if step.delay_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(step.delay_ms)).await;
                }
                // SSE bodies may start with either `data:` or the stream BOM.
                let ctype = if step.body.as_bytes().starts_with(&[0xef, 0xbb, 0xbf])
                    || step.body.starts_with("data:")
                {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                let resp = format!(
                    "HTTP/1.1 {} X\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{}",
                    step.status,
                    step.body.len() + usize::from(truncate_first && request_index == 0),
                    step.body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (FakeServer { url, requests }, ())
}

pub struct Setup<'a> {
    pub dir: &'a Path,
    pub agent: &'a str,
    pub url: &'a str,
    pub model: &'a str,
    pub tools: &'a [&'a str],
    pub limits: &'a str,
    pub instructions: &'a str,
    /// Extra lines inside `[grants]`, e.g. `approval = { write_file = "ask" }`.
    pub grants_extra: &'a str,
    /// Extra top-level TOML appended after `[limits]` (e.g. a `[skills]` table).
    pub extra_toml: &'a str,
    /// Extra lines inside `[provider]`, e.g. `vision = true`.
    pub provider_extra: &'a str,
}

impl<'a> Setup<'a> {
    pub fn new(dir: &'a Path, url: &'a str) -> Self {
        Self {
            dir,
            agent: "tester",
            url,
            model: "fake-model",
            tools: &["read_file", "write_file", "list_dir"],
            limits: "",
            instructions: "Be brief.",
            grants_extra: "",
            extra_toml: "",
            provider_extra: "",
        }
    }

    pub fn workspace(&self) -> std::path::PathBuf {
        let w = self.dir.join("ws");
        std::fs::create_dir_all(&w).unwrap();
        w
    }

    pub fn home(&self) -> std::path::PathBuf {
        self.dir.join("home")
    }

    pub fn toml(&self) -> String {
        let tools = self
            .tools
            .iter()
            .map(|t| format!("\"{t}\""))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "[agent]\nid = \"{}\"\ninstructions = \"{}\"\n[provider]\nbase_url = \"{}\"\nmodel = \"{}\"\n{}\n[grants]\nworkspace = \"{}\"\ntools = [{}]\n{}\n[limits]\n{}\n{}\n",
            self.agent,
            self.instructions,
            self.url,
            self.model,
            self.provider_extra,
            self.workspace().display(),
            tools,
            self.grants_extra,
            self.limits,
            self.extra_toml
        )
    }

    pub fn session_path(&self, sid: &str) -> std::path::PathBuf {
        self.home()
            .join("agents")
            .join(self.agent)
            .join("sessions")
            .join(format!("{sid}.jsonl"))
    }

    /// Write a raw-JSON journal (header derived from this setup's engine, then
    /// `lines`) so seeded fixtures do not depend on the Rust record types.
    pub fn seed(&self, sid: &str, lines: &[Value]) -> std::path::PathBuf {
        self.seed_with(sid, json!({}), lines)
    }

    pub fn seed_with(&self, sid: &str, header_patch: Value, lines: &[Value]) -> std::path::PathBuf {
        let (e, _) = self.engine();
        let mut header = rec(
            "session_started",
            json!({"agent_id": self.agent, "session_id": sid, "provider": "openai-compat",
                   "endpoint_sha256": e.provider.endpoint_id(), "model": self.model,
                   "system_sha256": sha256_hex(e.system_prompt.as_bytes()), "instructions": [],
                   "workspace": e.grants.workspace, "tools": e.grants.tools}),
        );
        for (k, v) in header_patch.as_object().unwrap() {
            header[k] = v.clone();
        }
        let p = self.session_path(sid);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut text = String::new();
        for l in std::iter::once(&header).chain(lines) {
            text.push_str(&l.to_string());
            text.push('\n');
        }
        std::fs::write(&p, text).unwrap();
        p
    }

    pub fn engine(&self) -> (Engine, Arc<VecSink>) {
        let p = self.dir.join(format!("{}.toml", self.agent));
        std::fs::write(&p, self.toml()).unwrap();
        let loaded = Config::load(&p).unwrap();
        let sink = Arc::new(VecSink::default());
        let engine = build_engine(&loaded, &self.home(), sink.clone()).unwrap();
        (engine, sink)
    }

    pub fn loaded(&self) -> soulsteads_harness::config::Loaded {
        let p = self.dir.join(format!("{}.toml", self.agent));
        std::fs::write(&p, self.toml()).unwrap();
        Config::load(&p).unwrap()
    }

    pub fn config_path(&self) -> std::path::PathBuf {
        let p = self.dir.join(format!("{}.toml", self.agent));
        std::fs::write(&p, self.toml()).unwrap();
        p
    }
}

pub struct Process {
    pub pid: i32,
    pub group: i32,
    pub state: char,
    pub command: String,
}

pub fn live_state(state: char) -> bool {
    !matches!(state, 'Z' | 'X')
}

pub fn processes() -> Vec<Process> {
    let result = std::process::Command::new("ps")
        .args(["-axww", "-o", "pid=,pgid=,state=,command="])
        .output()
        .expect("read test process table");
    assert!(result.status.success(), "{:?}", result.stderr);
    String::from_utf8_lossy(&result.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some(Process {
                pid: fields.next()?.parse().ok()?,
                group: fields.next()?.parse().ok()?,
                state: fields.next()?.chars().next()?,
                command: fields.collect::<Vec<_>>().join(" "),
            })
        })
        .collect()
}

pub fn process_state(pid: i32) -> Option<char> {
    processes()
        .into_iter()
        .find(|p| p.pid == pid)
        .map(|p| p.state)
}

pub fn live_group_members(group: i32) -> usize {
    processes()
        .into_iter()
        .filter(|p| p.group == group && live_state(p.state))
        .count()
}

/// Build the stdio peer once per test binary, even when tests run in parallel.
pub fn mcp_example_bin() -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_mcp_example("mcp_test_server"))
        .clone()
}

/// Use an isolated target because a nested build can select a different
/// feature graph and replace artifacts needed by the parent rustdoc run.
pub fn build_mcp_example(name: &str) -> PathBuf {
    let bin = Path::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
    let dir = bin.parent().unwrap();
    let target = dir.parent().unwrap().join("acp-test-mcp-fixture");
    let profile = dir.file_name().unwrap();
    let mut cargo = std::process::Command::new(env!("CARGO"));
    cargo
        .args(["build", "--locked", "--example", name, "--target-dir"])
        .arg(&target)
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    if profile == "release" {
        cargo.arg("--release");
    }
    assert!(cargo.status().unwrap().success(), "building example {name}");
    target.join(profile).join("examples").join(name)
}

pub fn agent_report(dir: &std::path::Path, session: &str) -> serde_json::Value {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .current_dir(dir)
        .args([
            "--config",
            "tester.toml",
            "--home",
            "home",
            "agents",
            session,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}
