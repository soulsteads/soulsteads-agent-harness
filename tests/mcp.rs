//! MCP CLIENT tests against REAL MCP peers: a test server built with the
//! official `rmcp` SERVER side (stdio child process, and Streamable HTTP on
//! loopback with an ephemeral port). The independently maintained reference
//! servers are exercised by the live/interop evidence runs (see README); they
//! are not part of the hermetic test suite because they need Node and the
//! network to install. Mocks here supplement, never replace, that live proof.

mod common;
#[path = "common/mcp_server.rs"]
mod mcp_server;

use common::*;
use serde_json::{json, Value};
use soulsteads_harness::config::{Config, Loaded};
use soulsteads_harness::events::{Event, VecSink};
use soulsteads_harness::instructions::sha256_hex;
use soulsteads_harness::mcp::{InlineUploadRequest, McpHost};
use soulsteads_harness::policy::{ApproveAll, Approver, DenyAsk};
use soulsteads_harness::{
    build_engine_with, connect_mcp, Engine, EngineOptions, HarnessError, RunOutcome, RunRequest,
    RunStatus,
};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const BIN: &str = env!("CARGO_BIN_EXE_soulsteads-harness");

/// The official-`rmcp`-server test peer (`examples/mcp_test_server.rs`).
/// `cargo test` only type-checks examples, so build the executable once into the
/// same (external) target directory the test binary came from.
fn example_bin() -> PathBuf {
    example_named("mcp_test_server")
}

fn example_named(name: &str) -> PathBuf {
    static LOCK: Mutex<()> = Mutex::new(());
    let debug = Path::new(BIN).parent().unwrap().to_path_buf();
    let target = debug.parent().unwrap().to_path_buf();
    let p = debug.join("examples").join(name);
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let st = Command::new(env!("CARGO"))
        .args(["build", "--example", name, "--target-dir"])
        .arg(&target)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .expect("run cargo");
    assert!(st.success(), "building example {name} failed");
    assert!(p.exists(), "test server not built: {}", p.display());
    p
}

/// `[[mcp_servers]]` entry for the stdio test server.
fn stdio_entry(name: &str, default: &str, env: &[(&str, &str)], tools: &[(&str, &str)]) -> String {
    let mut s = format!(
        "\n[[mcp_servers]]\nname = \"{name}\"\ntransport = \"stdio\"\ncommand = \"{}\"\ndefault_approval = \"{default}\"\ndefer_tools = false\n",
        example_bin().display()
    );
    s.push_str("[mcp_servers.env]\n");
    for (k, v) in env {
        s.push_str(&format!("{k} = \"{v}\"\n"));
    }
    s.push_str("[mcp_servers.tools]\n");
    for (k, v) in tools {
        s.push_str(&format!("{k} = \"{v}\"\n"));
    }
    s
}

/// An explicitly opted-in Skills-over-MCP server. This remains separate from
/// `stdio_entry` so ordinary MCP tests retain the legacy-default configuration.
fn stdio_skills_entry(name: &str, env: &[(&str, &str)]) -> String {
    let mut s = format!(
        "\n[[mcp_servers]]\nname = \"{name}\"\ntransport = \"stdio\"\ncommand = \"{}\"\nskills = true\n",
        example_bin().display()
    );
    s.push_str("[mcp_servers.env]\n");
    for (k, v) in env {
        s.push_str(&format!("{k} = \"{v}\"\n"));
    }
    s
}

/// An explicitly opted-in foreground Tasks server. Tasks never persist across
/// a run and this synthetic peer only returns a task when the client negotiated
/// the extension on the same stdio connection.
fn stdio_tasks_entry(name: &str, env: &[(&str, &str)]) -> String {
    let mut s = format!(
        "\n[[mcp_servers]]\nname = \"{name}\"\ntransport = \"stdio\"\ncommand = \"{}\"\ndefault_approval = \"allow\"\ndefer_tools = false\ntasks = true\n",
        example_bin().display()
    );
    s.push_str("[mcp_servers.env]\n");
    for (k, v) in env {
        s.push_str(&format!("{k} = \"{v}\"\n"));
    }
    s
}

/// The experimental inline-files route is intentionally separate from ordinary
/// MCP tools: it is an operator-only, stdin-byte path and not model-facing.
fn stdio_inline_files_entry(name: &str, tool_mode: &str, env: &[(&str, &str)]) -> String {
    let mut s = format!(
        "\n[[mcp_servers]]\nname = \"{name}\"\ntransport = \"stdio\"\ncommand = \"{}\"\ndefault_approval = \"allow\"\n\n[mcp_servers.inline_files]\nenabled = true\nmax_inline_bytes = 64\n\n[mcp_servers.env]\n",
        example_bin().display()
    );
    for (k, v) in env {
        s.push_str(&format!("{k} = \"{v}\"\n"));
    }
    s.push_str(&format!(
        "\n[mcp_servers.tools]\ninline_note = \"{tool_mode}\"\ninline_guard = \"{tool_mode}\"\n"
    ));
    s
}

fn inline_request(tool: &str, bytes: &[u8]) -> InlineUploadRequest {
    InlineUploadRequest {
        origin: "inline-peer".into(),
        tool: tool.into(),
        argument: "file".into(),
        mime_type: "text/plain".into(),
        bytes: bytes.to_vec(),
    }
}

fn inline_call_count(marker: &Path) -> usize {
    std::fs::read_to_string(marker)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

fn load(s: &Setup, extra: &str) -> Loaded {
    let p = s.dir.join(format!("{}.toml", s.agent));
    std::fs::write(&p, format!("{}{extra}", s.toml())).unwrap();
    Config::load(&p).unwrap()
}

async fn inline_host(l: &Loaded) -> Result<McpHost, HarnessError> {
    soulsteads_harness::connect_selected_operator_mcp(
        l,
        "inline-peer",
        None,
        &CancellationToken::new(),
    )
    .await
}

async fn host(l: &Loaded) -> Result<Arc<McpHost>, HarnessError> {
    connect_mcp(l, &[], None, &CancellationToken::new())
        .await
        .map(Arc::new)
}

fn engine(
    l: &Loaded,
    home: &Path,
    h: &Arc<McpHost>,
    approver: Option<Arc<dyn Approver>>,
) -> (Engine, Arc<VecSink>) {
    let sink = Arc::new(VecSink::default());
    let e = build_engine_with(
        l,
        home,
        sink.clone(),
        EngineOptions {
            approver,
            mcp: Some(h.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    (e, sink)
}

async fn run(e: &Engine, task: &str, session: Option<&str>) -> Result<RunOutcome, HarnessError> {
    run_c(e, task, session, CancellationToken::new()).await
}

async fn run_c(
    e: &Engine,
    task: &str,
    session: Option<&str>,
    c: CancellationToken,
) -> Result<RunOutcome, HarnessError> {
    e.run(
        RunRequest {
            task: task.into(),
            session_id: session.map(str::to_string),
            ack_interrupted: vec![],
            allow_instruction_change: false,
            allow_grants_change: false,
        },
        c,
    )
    .await
}

fn results(sink: &VecSink) -> Vec<(String, String, String)> {
    sink.events()
        .into_iter()
        .filter_map(|e| match e.event {
            Event::ToolResult {
                name,
                status,
                output,
                ..
            } => Some((name, status, output)),
            _ => None,
        })
        .collect()
}

fn journal(s: &Setup, sid: &str) -> Vec<Value> {
    std::fs::read_to_string(s.session_path(sid))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn kinds(j: &[Value]) -> Vec<String> {
    j.iter()
        .map(|v| v["kind"].as_str().unwrap().to_string())
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PState {
    Running,
    /// Exited but not yet waited for by its parent (a leaked, unreaped child).
    Zombie,
    /// No `/proc` entry: fully reaped.
    Gone,
}

fn pstate(pid: i32) -> PState {
    match common::process_state(pid) {
        Some(state) if common::live_state(state) => PState::Running,
        Some(_) => PState::Zombie,
        None => PState::Gone,
    }
}
fn alive(pid: i32) -> bool {
    pstate(pid) == PState::Running
}

/// The harness's DIRECT child must be fully reaped (gone, not a zombie) while
/// this process (the harness) is still alive to observe it.
async fn assert_reaped(direct_child: i32) {
    for _ in 0..80 {
        if pstate(direct_child) == PState::Gone {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!(
        "direct child {direct_child} was not reaped: {:?}",
        pstate(direct_child)
    );
}

async fn wait_file(p: &Path) -> String {
    for _ in 0..100 {
        if let Ok(s) = std::fs::read_to_string(p) {
            if !s.is_empty() {
                return s;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("file {} never appeared", p.display());
}

async fn assert_dead(pids: &[i32]) {
    for _ in 0..80 {
        if pids.iter().all(|p| !alive(*p)) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!(
        "processes still alive: {:?}",
        pids.iter().filter(|p| alive(**p)).collect::<Vec<_>>()
    );
}

fn pids_in(dir: &Path) -> Vec<i32> {
    ["server.pid", "grandchild.pid"]
        .iter()
        .map(|f| {
            std::fs::read_to_string(dir.join(f))
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        })
        .collect()
}

fn call_body(id: &str, tool: &str, args: &str) -> String {
    calls_body(&[(id, tool, args)])
}

// ------------------------------------------------------------ discovery

#[tokio::test]
async fn inline_upload_sends_only_validated_bytes_and_returns_a_content_free_receipt() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(
        &s,
        &stdio_inline_files_entry("inline-peer", "allow", &[("MCPT_INLINE_FILES", "1")]),
    );
    let session_host = host(&l).await.unwrap();
    let (engine, _) = engine(&l, &s.home(), &session_host, None);
    assert!(
        engine
            .registry
            .get("mcp__inline-peer__inline_note")
            .is_none(),
        "file upload tools are never model-visible"
    );
    let refused = session_host
        .upload_inline(
            inline_request("inline_note", b"unavailable in session"),
            Arc::new(ApproveAll),
            &CancellationToken::new(),
        )
        .await
        .expect_err("session connections never grant inline upload");
    assert_eq!(refused.code(), "mcp_inline_upload_refused");
    session_host.shutdown().await;
    let h = inline_host(&l)
        .await
        .expect("synthetic peer must negotiate files");
    let receipt = h
        .upload_inline(
            InlineUploadRequest {
                origin: "inline-peer".into(),
                tool: "inline_note".into(),
                argument: "file".into(),
                mime_type: "text/plain".into(),
                bytes: b"exact fixture bytes".to_vec(),
            },
            Arc::new(ApproveAll),
            &CancellationToken::new(),
        )
        .await
        .expect("the one selected inline file must complete");
    h.shutdown().await;
    assert_eq!(receipt.origin, "inline-peer");
    assert_eq!(receipt.tool, "inline_note");
    assert_eq!(receipt.argument, "file");
    assert_eq!(receipt.bytes, 19);
}

#[tokio::test]
async fn inline_upload_does_not_poll_a_task_on_a_connection_with_both_extensions() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let dispatched = d.path().join("inline-dispatched");
    let polled = d.path().join("task-polled");
    let configured = stdio_inline_files_entry(
        "inline-peer",
        "allow",
        &[
            ("MCPT_INLINE_FILES", "1"),
            ("MCPT_INLINE_RESPONSE", "task"),
            ("MCPT_TASK_MODE", "completed"),
            (
                "MCPT_INLINE_CALL_STARTED_FILE",
                dispatched.to_str().unwrap(),
            ),
            ("MCPT_TASK_POLLED_FILE", polled.to_str().unwrap()),
        ],
    )
    .replace(
        "[mcp_servers.inline_files]",
        "tasks = true\n\n[mcp_servers.inline_files]",
    );
    let l = load(&s, &configured);
    let h = inline_host(&l)
        .await
        .expect("both extensions must negotiate");
    let error = h
        .upload_inline(
            inline_request("inline_note", b"exact fixture bytes"),
            Arc::new(ApproveAll),
            &CancellationToken::new(),
        )
        .await
        .expect_err("even a negotiated Task is not an inline acknowledgement");
    h.shutdown().await;
    assert_eq!(error.code(), "mcp_inline_upload_unknown");
    assert_eq!(
        inline_call_count(&dispatched),
        1,
        "must dispatch exactly once"
    );
    assert!(!polled.exists(), "must never poll an upload");
    assert!(srv.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn inline_upload_refuses_missing_peer_cap_and_noninitial_revision_before_call() {
    for (case, env) in [
        ("missing-cap", "MCPT_INLINE_NO_CAP"),
        ("bad-revision", "MCPT_INLINE_BAD_REVISION"),
    ] {
        let d = tempfile::tempdir().unwrap();
        let srv = start(vec![]).await;
        let s = Setup::new(d.path(), &srv.url);
        let l = load(
            &s,
            &stdio_inline_files_entry(
                "inline-peer",
                "allow",
                &[("MCPT_INLINE_FILES", "1"), (env, "1")],
            ),
        );
        let h = inline_host(&l)
            .await
            .expect("the regular MCP connection must establish");
        let error = h
            .upload_inline(
                InlineUploadRequest {
                    origin: "inline-peer".into(),
                    tool: "inline_note".into(),
                    argument: "file".into(),
                    mime_type: "text/plain".into(),
                    bytes: b"exact fixture bytes".to_vec(),
                },
                Arc::new(ApproveAll),
                &CancellationToken::new(),
            )
            .await
            .expect_err(case);
        h.shutdown().await;
        assert_eq!(error.code(), "mcp_inline_upload_refused", "{case}: {error}");
    }
}

#[tokio::test]
async fn inline_upload_enforces_catalog_admission_before_dispatch() {
    let exact_tool_count = mcp_server::TestServer {
        inline_files: true,
        ..Default::default()
    }
    .tools()
    .len();
    let page = exact_tool_count.to_string();
    for (case, extra_env, max_tools, expected_calls) in [
        ("at-cap", None, exact_tool_count, 1),
        (
            "partial-over-cap",
            Some(("MCPT_EXTRA", "2")),
            exact_tool_count - 1,
            0,
        ),
        (
            "duplicate-next-page",
            Some(("MCPT_INLINE_DUPLICATE", "1")),
            exact_tool_count + 1,
            0,
        ),
        (
            "oversized-schema",
            Some(("MCPT_INLINE_SCHEMA", "oversized")),
            exact_tool_count,
            0,
        ),
    ] {
        let d = tempfile::tempdir().unwrap();
        let srv = start(vec![]).await;
        let limits = format!("mcp_max_tools_per_server = {max_tools}");
        let mut s = Setup::new(d.path(), &srv.url);
        s.limits = &limits;
        let marker = d.path().join("inline-calls");
        let mut env = vec![
            ("MCPT_INLINE_FILES", "1"),
            ("MCPT_PAGE", page.as_str()),
            ("MCPT_INLINE_CALL_STARTED_FILE", marker.to_str().unwrap()),
        ];
        env.extend(extra_env);
        let l = load(&s, &stdio_inline_files_entry("inline-peer", "allow", &env));
        let h = inline_host(&l)
            .await
            .expect("the regular MCP connection must establish");
        let result = h
            .upload_inline(
                inline_request("inline_guard", b"exact fixture bytes"),
                Arc::new(ApproveAll),
                &CancellationToken::new(),
            )
            .await;
        h.shutdown().await;
        if expected_calls == 0 {
            assert_eq!(
                result.expect_err(case).code(),
                "mcp_inline_upload_refused",
                "{case}"
            );
        } else {
            assert_eq!(result.expect(case).bytes, 19);
        }
        assert_eq!(inline_call_count(&marker), expected_calls, "{case}");
    }
}

#[tokio::test]
async fn inline_upload_refuses_unsupported_or_unsatisfied_file_schema_before_dispatch() {
    for (case, schema, bytes) in [
        (
            "size-maximum",
            "size-maximum",
            b"exact fixture bytes".as_slice(),
        ),
        ("empty-data-required", "empty-data-required", b"".as_slice()),
        (
            "extra-required",
            "extra-required",
            b"exact fixture bytes".as_slice(),
        ),
        (
            "digest-algorithm-mismatch",
            "digest-algorithm-mismatch",
            b"exact fixture bytes".as_slice(),
        ),
        (
            "unsupported-nested-property",
            "unsupported-nested-property",
            b"exact fixture bytes".as_slice(),
        ),
        (
            "unknown-extension",
            "unknown-extension",
            b"exact fixture bytes".as_slice(),
        ),
    ] {
        let d = tempfile::tempdir().unwrap();
        let srv = start(vec![]).await;
        let s = Setup::new(d.path(), &srv.url);
        let marker = d.path().join(format!("{case}-calls"));
        let l = load(
            &s,
            &stdio_inline_files_entry(
                "inline-peer",
                "allow",
                &[
                    ("MCPT_INLINE_FILES", "1"),
                    ("MCPT_INLINE_SCHEMA", schema),
                    ("MCPT_INLINE_CALL_STARTED_FILE", marker.to_str().unwrap()),
                ],
            ),
        );
        let h = inline_host(&l)
            .await
            .expect("the peer handshake must complete");
        h.upload_inline(
            inline_request("inline_note", b"exact fixture bytes"),
            Arc::new(ApproveAll),
            &CancellationToken::new(),
        )
        .await
        .expect("the ordinary inline control must reach the peer");
        assert_eq!(inline_call_count(&marker), 1, "{case}: control call count");

        let error = h
            .upload_inline(
                inline_request("inline_guard", bytes),
                Arc::new(ApproveAll),
                &CancellationToken::new(),
            )
            .await
            .expect_err("the final generated argument must not satisfy this schema subset");
        assert_eq!(error.code(), "mcp_inline_upload_refused", "{case}: {error}");
        assert_eq!(
            inline_call_count(&marker),
            1,
            "{case}: schema refusal must happen before tools/call"
        );
        h.shutdown().await;
    }
}

#[tokio::test]
async fn inline_upload_accepts_empty_and_exact_digest_schema_controls() {
    for (case, schema, bytes) in [
        ("empty", "default", b"".as_slice()),
        (
            "exact-digest",
            "exact-digest",
            b"exact fixture bytes".as_slice(),
        ),
    ] {
        let d = tempfile::tempdir().unwrap();
        let srv = start(vec![]).await;
        let s = Setup::new(d.path(), &srv.url);
        let marker = d.path().join(format!("{case}-calls"));
        let l = load(
            &s,
            &stdio_inline_files_entry(
                "inline-peer",
                "allow",
                &[
                    ("MCPT_INLINE_FILES", "1"),
                    ("MCPT_INLINE_SCHEMA", schema),
                    ("MCPT_INLINE_CALL_STARTED_FILE", marker.to_str().unwrap()),
                ],
            ),
        );
        let h = inline_host(&l)
            .await
            .expect("the peer handshake must complete");
        let receipt = h
            .upload_inline(
                inline_request("inline_guard", bytes),
                Arc::new(ApproveAll),
                &CancellationToken::new(),
            )
            .await
            .expect("a generated argument matching the supported subset must dispatch once");
        assert_eq!(receipt.status, "inline_upload_completed", "{case}");
        assert_eq!(
            inline_call_count(&marker),
            1,
            "{case}: exactly one dispatch"
        );
        h.shutdown().await;
    }
}

#[tokio::test]
async fn inline_upload_maps_post_dispatch_peer_outcomes_to_unknown_without_retry() {
    for response in [
        "rpc-error",
        "is-error",
        "missing-is-error",
        "missing-result-type",
        "input-required",
        "out-of-band",
        "download-metadata",
    ] {
        let d = tempfile::tempdir().unwrap();
        let srv = start(vec![]).await;
        let s = Setup::new(d.path(), &srv.url);
        let marker = d.path().join(format!("{response}-calls"));
        let l = load(
            &s,
            &stdio_inline_files_entry(
                "inline-peer",
                "allow",
                &[
                    ("MCPT_INLINE_FILES", "1"),
                    ("MCPT_INLINE_RESPONSE", response),
                    ("MCPT_INLINE_CALL_STARTED_FILE", marker.to_str().unwrap()),
                ],
            ),
        );
        let h = inline_host(&l)
            .await
            .expect("the peer handshake must complete");
        let error = h
            .upload_inline(
                inline_request("inline_note", b"exact fixture bytes"),
                Arc::new(ApproveAll),
                &CancellationToken::new(),
            )
            .await
            .expect_err("a post-dispatch outcome is never a receipt");
        assert_eq!(
            error.code(),
            "mcp_inline_upload_unknown",
            "{response}: {error}"
        );
        assert_eq!(
            inline_call_count(&marker),
            1,
            "{response}: exactly one dispatch and no retry"
        );
        h.shutdown().await;
    }
}

#[test]
fn mcp_upload_cli_reads_only_stdin_and_emits_no_content() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let srv = runtime.block_on(srv);
    let s = Setup::new(d.path(), &srv.url);
    let config = s.dir.join(format!("{}.toml", s.agent));
    std::fs::write(
        &config,
        format!(
            "{}{}",
            s.toml(),
            stdio_inline_files_entry("inline-peer", "allow", &[("MCPT_INLINE_FILES", "1")],)
        ),
    )
    .unwrap();
    let mut child = Command::new(BIN)
        .args([
            "--config",
            config.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "mcp-upload",
            "--origin",
            "inline-peer",
            "--tool",
            "inline_note",
            "--argument",
            "file",
            "--mime-type",
            "text/plain",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start operator upload CLI");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"exact fixture bytes")
        .unwrap();
    let output = child
        .wait_with_output()
        .expect("wait for operator upload CLI");
    drop(srv);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).expect("stable receipt JSON");
    assert_eq!(receipt["status"], "inline_upload_completed");
    assert_eq!(receipt["origin"], "inline-peer");
    assert_eq!(receipt["tool"], "inline_note");
    assert_eq!(receipt["argument"], "file");
    assert_eq!(receipt["bytes"], 19);
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("exact fixture bytes"),
        "receipt must not disclose source bytes"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_upload_cli_starts_only_the_exact_selected_origin() {
    use tokio::io::AsyncWriteExt;

    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let config = d.path().join("upload-scope.toml");
    let selected = d.path().join("selected-peer-started");
    let unrelated = d.path().join("unrelated-peer-started");
    std::fs::write(
        &config,
        format!(
            "{}{}{}",
            s.toml(),
            stdio_inline_files_entry(
                "inline-peer",
                "allow",
                &[
                    ("MCPT_INLINE_FILES", "1"),
                    ("MCPT_STARTED_FILE", selected.to_str().unwrap()),
                ],
            ),
            stdio_entry(
                "unrelated-peer",
                "allow",
                &[("MCPT_STARTED_FILE", unrelated.to_str().unwrap())],
                &[],
            ),
        ),
    )
    .unwrap();
    let mut child = tokio::process::Command::new(BIN)
        .args([
            "--config",
            config.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "mcp-upload",
            "--origin",
            "inline-peer",
            "--tool",
            "inline_note",
            "--argument",
            "file",
            "--mime-type",
            "text/plain",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"exact fixture bytes").await.unwrap();
    drop(input);
    let output = tokio::time::timeout(Duration::from_secs(12), child.wait_with_output())
        .await
        .expect("selected upload must finish within the bounded fixture wait")
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!unrelated.exists(), "an unrelated configured peer started");
    assert!(selected.exists(), "the selected peer never started");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("inline_upload_completed"), "{stdout}");
    assert!(!stdout.contains("exact fixture bytes"), "{stdout}");
}

#[test]
fn mcp_upload_cli_rejects_invalid_local_selection_before_stdin_or_peer_start() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let srv = runtime.block_on(srv);
    let s = Setup::new(d.path(), &srv.url);
    for (case, origin, tool, argument, mime, mode) in [
        (
            "unknown-origin",
            "other",
            "inline_note",
            "file",
            "text/plain",
            "allow",
        ),
        (
            "unknown-tool",
            "inline-peer",
            "other",
            "file",
            "text/plain",
            "allow",
        ),
        (
            "empty-argument",
            "inline-peer",
            "inline_note",
            "",
            "text/plain",
            "allow",
        ),
        (
            "bad-mime",
            "inline-peer",
            "inline_note",
            "file",
            "text/plain bad",
            "allow",
        ),
        (
            "denied-tool",
            "inline-peer",
            "inline_note",
            "file",
            "text/plain",
            "deny",
        ),
    ] {
        let marker = d.path().join(format!("{case}-peer-started"));
        let config = d.path().join(format!("{case}.toml"));
        std::fs::write(
            &config,
            format!(
                "{}{}",
                s.toml(),
                stdio_inline_files_entry(
                    "inline-peer",
                    mode,
                    &[
                        ("MCPT_INLINE_FILES", "1"),
                        ("MCPT_STARTED_FILE", marker.to_str().unwrap()),
                    ],
                ),
            ),
        )
        .unwrap();
        let output = Command::new(BIN)
            .args([
                "--config",
                config.to_str().unwrap(),
                "--home",
                s.home().to_str().unwrap(),
                "mcp-upload",
                "--origin",
                origin,
                "--tool",
                tool,
                "--argument",
                argument,
                "--mime-type",
                mime,
            ])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{case}: {output:?}");
        assert!(
            !marker.exists(),
            "{case}: peer started before local refusal"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_upload_cli_sigint_during_partial_stdin_exits_bounded_without_a_peer() {
    use tokio::io::AsyncWriteExt;

    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let marker = d.path().join("peer-started");
    let config = d.path().join("partial-stdin.toml");
    std::fs::write(
        &config,
        format!(
            "{}{}",
            s.toml(),
            stdio_inline_files_entry(
                "inline-peer",
                "allow",
                &[
                    ("MCPT_INLINE_FILES", "1"),
                    ("MCPT_STARTED_FILE", marker.to_str().unwrap()),
                ],
            ),
        ),
    )
    .unwrap();
    let mut child = tokio::process::Command::new(BIN)
        .args([
            "--config",
            config.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "mcp-upload",
            "--origin",
            "inline-peer",
            "--tool",
            "inline_note",
            "--argument",
            "file",
            "--mime-type",
            "text/plain",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"partial").await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGINT) },
        0
    );
    let output = tokio::time::timeout(Duration::from_secs(3), child.wait_with_output())
        .await
        .expect("partial stdin cancellation must be bounded")
        .unwrap();
    drop(input);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        !marker.exists(),
        "a peer started while stdin was incomplete"
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("partial"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_upload_cli_sigterm_during_handshake_reaps_the_selected_peer() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let marker = d.path().join("handshake-peer-started");
    let config = d.path().join("handshake.toml");
    std::fs::write(
        &config,
        format!(
            "{}\n[[mcp_servers]]\nname = \"inline-peer\"\ntransport = \"stdio\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"printf '%s\\\\n' \\\"$$\\\" > {}; exec /usr/bin/sleep 60\"]\ndefault_approval = \"allow\"\n\n[mcp_servers.inline_files]\nenabled = true\nmax_inline_bytes = 64\n\n[mcp_servers.tools]\ninline_note = \"allow\"\n",
            s.toml(),
            marker.display(),
        ),
    )
    .unwrap();
    let mut child = tokio::process::Command::new(BIN)
        .args([
            "--config",
            config.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "mcp-upload",
            "--origin",
            "inline-peer",
            "--tool",
            "inline_note",
            "--argument",
            "file",
            "--mime-type",
            "text/plain",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    {
        use tokio::io::AsyncWriteExt;
        let mut input = child.stdin.take().unwrap();
        input.write_all(b"exact fixture bytes").await.unwrap();
    }
    let peer_pid: i32 = wait_file(&marker).await.trim().parse().unwrap();
    assert_eq!(
        unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGTERM) },
        0
    );
    let output = tokio::time::timeout(Duration::from_secs(12), child.wait_with_output())
        .await
        .expect("handshake cancellation must be bounded")
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_dead(&[peer_pid]).await;
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("exact fixture bytes"), "{stdout}");
    assert!(!stdout.contains("inline_upload_completed"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_upload_cli_signal_during_upload_reaps_selected_peer_without_a_receipt() {
    use tokio::io::AsyncWriteExt;

    for (signal, label) in [(libc::SIGINT, "sigint"), (libc::SIGTERM, "sigterm")] {
        let d = tempfile::tempdir().unwrap();
        let srv = start(vec![]).await;
        let s = Setup::new(d.path(), &srv.url);
        let started = d.path().join(format!("{label}-peer-started"));
        let inline_started = d.path().join(format!("{label}-inline-started"));
        let config = d.path().join(format!("{label}.toml"));
        std::fs::write(
            &config,
            format!(
                "{}{}",
                s.toml(),
                stdio_inline_files_entry(
                    "inline-peer",
                    "allow",
                    &[
                        ("MCPT_INLINE_FILES", "1"),
                        ("MCPT_STARTED_FILE", started.to_str().unwrap()),
                        (
                            "MCPT_INLINE_CALL_STARTED_FILE",
                            inline_started.to_str().unwrap()
                        ),
                        ("MCPT_INLINE_CALL_DELAY_MS", "60000"),
                    ],
                ),
            ),
        )
        .unwrap();
        let mut child = tokio::process::Command::new(BIN)
            .args([
                "--config",
                config.to_str().unwrap(),
                "--home",
                s.home().to_str().unwrap(),
                "mcp-upload",
                "--origin",
                "inline-peer",
                "--tool",
                "inline_note",
                "--argument",
                "file",
                "--mime-type",
                "text/plain",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(b"exact fixture bytes").await.unwrap();
        drop(input);
        let peer_pid: i32 = wait_file(&inline_started).await.trim().parse().unwrap();
        assert!(started.exists(), "{label}: selected peer never started");
        assert_eq!(unsafe { libc::kill(child.id().unwrap() as i32, signal) }, 0);
        let output = tokio::time::timeout(Duration::from_secs(12), child.wait_with_output())
            .await
            .expect("signal cleanup must be bounded")
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{label}: {output:?}");
        assert_dead(&[peer_pid]).await;
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(!stdout.contains("exact fixture bytes"), "{label}: {stdout}");
        assert!(
            !stdout.contains("inline_upload_completed"),
            "{label}: unexpected success receipt: {stdout}"
        );
    }
}

#[tokio::test]
async fn discovery_paginates_namespaces_and_negotiates_2026_07_28() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(
        &s,
        &stdio_entry(
            "srv",
            "allow",
            &[("MCPT_PAGE", "3"), ("MCPT_EXTRA", "7")],
            &[],
        ),
    );
    let h = host(&l).await.unwrap();
    let r = &h.reports()[0];
    assert_eq!(r.protocol_version, "2026-07-28");
    assert_eq!(r.lifecycle, "discover");
    assert_eq!(r.transport, "stdio");
    assert_eq!(r.server_name.as_deref(), Some("rmcp-test-server"));
    // 13 fixed (incl. `probe_client`, M6b) + 7 dummy tools across several pages (3 per page)
    assert_eq!(r.tools_listed, 20, "{r:?}");
    assert_eq!(r.tools_exposed.len(), 20);
    assert!(r.tools_exposed.iter().all(|n| n.starts_with("mcp__srv__")));
    assert!(r.tools_exposed.contains(&"mcp__srv__dummy_6".to_string()));
    let (e, _) = engine(&l, &s.home(), &h, None);
    assert!(e.registry.get("mcp__srv__echo").is_some());
    h.shutdown().await;
}

#[tokio::test]
async fn opted_in_skills_are_paged_and_verified_only_when_read() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(
        &s,
        &stdio_skills_entry(
            "skill-peer",
            &[("MCPT_SKILLS", "1"), ("MCPT_SKILLS_PAGE", "1")],
        ),
    );
    let h = host(&l).await.unwrap();
    let skills = h.remote_skills();
    assert_eq!(skills.len(), 2, "{skills:#?}");
    assert!(skills.iter().all(|skill| skill.origin == "skill-peer"));
    assert!(skills.iter().all(|skill| skill.resources_verified));
    let read = h
        .read_remote_skill(
            "skill-peer",
            "skill://remote-skill/SKILL.md",
            &CancellationToken::new(),
        )
        .await
        .expect("listed SKILL.md must be digest and frontmatter verified");
    assert!(read.text.contains("REMOTE-SKILL-BODY"), "{read:#?}");
    assert_eq!(read.sha256.len(), 64);
    h.shutdown().await;
}

#[tokio::test]
async fn remote_entry_activation_is_explicit_framed_and_never_journaled() {
    let d = tempfile::tempdir().unwrap();
    let provider = start(vec![ok(text_body("used remote entry"))]).await;
    let resource_reads = Arc::new(AtomicUsize::new(0));
    let (url, _state, server_cancel) = http::serve(
        mcp_server::TestServer {
            skills: true,
            skills_read_requests: Some(resource_reads.clone()),
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    let s = Setup::new(d.path(), &provider.url);
    let entry = http::entry(&url, None).replace(
        "default_approval=\"allow\"",
        "default_approval=\"allow\"\nskills=true",
    );
    let l = load(&s, &entry);
    let h = host(&l).await.unwrap();
    let (e, _) = engine(&l, &s.home(), &h, None);

    let outcome = e
        .run_with_remote_skill(
            RunRequest {
                task: "use the selected entry".into(),
                session_id: None,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            "web",
            "skill://remote-skill/SKILL.md",
            CancellationToken::new(),
        )
        .await
        .expect("the explicit, verified remote entry should run");
    assert_eq!(outcome.status, RunStatus::Completed);
    let requests = provider.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    let wire: Value = serde_json::from_str(&requests[0]).unwrap();
    let entry = wire["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_str())
        .find(|body| body.contains("REMOTE-SKILL-BODY"))
        .expect("selected entry must reach the provider");
    assert!(entry.contains("trust=\"untrusted\""));
    assert!(entry.contains(
        "\n\tleading code\n\tsecond code line\nREMOTE-SKILL-BODY\n\n- first item  \n- second item\n\n```text\n\tindented example\n```\ncontrol example next\n\nEND-"
    ), "{entry:?}");
    assert!(!entry.contains('\u{7}'));
    assert_eq!(
        resource_reads.load(Ordering::SeqCst),
        1,
        "only the selected entry point may be read; supporting files stay lazy"
    );
    let raw_journal = std::fs::read_to_string(s.session_path(&outcome.session_id)).unwrap();
    assert!(
        !raw_journal.contains("REMOTE-SKILL-BODY"),
        "remote entry text must never be journaled: {raw_journal}"
    );
    h.shutdown().await;
    server_cancel.cancel();
}

fn remote_entry_cli(config: &Path, home: &Path, format: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(BIN);
    cmd.arg("--config")
        .arg(config)
        .arg("--home")
        .arg(home)
        .args([
            "run",
            "--format",
            format,
            "--remote-skill-origin",
            "web",
            "--remote-skill-uri",
            "skill://remote-skill/SKILL.md",
            "Do not call the provider.",
        ])
        .kill_on_drop(true);
    cmd
}

#[tokio::test]
async fn remote_entry_cli_hides_peer_errors_in_jsonl_and_text() {
    const PEER_DETAIL: &str = "SYNTHETIC-PRIVATE-PEER-DIAGNOSTIC";
    let d = tempfile::tempdir().unwrap();
    let provider = start(vec![]).await;
    let reads = Arc::new(AtomicUsize::new(0));
    let (url, _, server_cancel) = http::serve(
        mcp_server::TestServer {
            skills: true,
            skills_read_error: Some(PEER_DETAIL),
            skills_read_requests: Some(reads.clone()),
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    let setup = Setup::new(d.path(), &provider.url);
    let cfg = d.path().join("remote-error.toml");
    std::fs::write(
        &cfg,
        format!("{}{}\nskills=true\n", setup.toml(), http::entry(&url, None)),
    )
    .unwrap();

    for format in ["jsonl", "text"] {
        let output = tokio::time::timeout(
            Duration::from_secs(12),
            remote_entry_cli(&cfg, &setup.home(), format).output(),
        )
        .await
        .expect("CLI skill refusal reached the test deadline")
        .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!stdout.contains(PEER_DETAIL), "{stdout}");
        assert!(!stderr.contains(PEER_DETAIL), "{stderr}");
        let diagnostic = if format == "jsonl" { stdout } else { stderr };
        let error: Value = serde_json::from_str(&diagnostic).unwrap();
        assert_eq!(
            error,
            json!({
                "type": "error",
                "code": "remote_skill_activation_failed",
                "message": "the selected remote skill could not be read or verified"
            })
        );
    }
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    assert!(provider.requests.lock().unwrap().is_empty());
    assert!(!setup.home().join("agents").exists());
    server_cancel.cancel();
}

async fn assert_remote_entry_cli_stop(cancel_read: bool, code: i32, status: &str, reason: &str) {
    let d = tempfile::tempdir().unwrap();
    let provider = start(vec![]).await;
    let started = Arc::new(Notify::new());
    let (url, _, server_cancel) = http::serve(
        mcp_server::TestServer {
            skills: true,
            skills_read_delay_ms: 60_000,
            skills_read_started: Some(started.clone()),
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    let mut setup = Setup::new(d.path(), &provider.url);
    setup.limits = if cancel_read {
        "deadline_secs = 10"
    } else {
        "deadline_secs = 1"
    };
    let cfg = d.path().join("remote-stop.toml");
    std::fs::write(
        &cfg,
        format!("{}{}\nskills=true\n", setup.toml(), http::entry(&url, None)),
    )
    .unwrap();
    let child = remote_entry_cli(&cfg, &setup.home(), "jsonl")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id().unwrap();
    let output = child.wait_with_output();
    tokio::pin!(output);
    tokio::select! {
        _ = started.notified() => {},
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("resource read did not start"),
        result = &mut output => panic!("CLI ended before the MCP read started: {result:?}"),
    }
    if cancel_read {
        assert!(Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .unwrap()
            .success());
    }
    let output = tokio::time::timeout(Duration::from_secs(12), output)
        .await
        .expect("activation did not stop")
        .unwrap();
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    let event: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        event,
        json!({"type": "run_preflight_stopped", "status": status, "reason": reason})
    );
    assert!(provider.requests.lock().unwrap().is_empty());
    assert!(!setup.home().join("agents").exists());
    server_cancel.cancel();
}

#[tokio::test]
async fn remote_entry_cli_cancels_in_flight_before_creating_a_session() {
    assert_remote_entry_cli_stop(true, 4, "cancelled", "cancelled").await;
}

#[tokio::test]
async fn remote_entry_cli_times_out_in_flight_before_creating_a_session() {
    assert_remote_entry_cli_stop(false, 5, "timed_out", "deadline_exceeded").await;
}

#[tokio::test]
async fn remote_entry_stays_on_normal_wire_turns_but_out_of_active_compaction_history() {
    let d = tempfile::tempdir().unwrap();
    let provider = start(vec![
        ok(calls_body(&[(
            "a",
            "read_file",
            r#"{"path":"history.txt"}"#,
        )])),
        ok(calls_body(&[(
            "b",
            "read_file",
            r#"{"path":"history.txt"}"#,
        )])),
        ok(calls_body(&[(
            "c",
            "read_file",
            r#"{"path":"history.txt"}"#,
        )])),
        ok(calls_body(&[(
            "d",
            "read_file",
            r#"{"path":"history.txt"}"#,
        )])),
        ok(text_body("Summary: original history retained.")),
        ok(text_body("Completed after active compaction.")),
    ])
    .await;
    let (url, _state, server_cancel) = http::serve(
        mcp_server::TestServer {
            skills: true,
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    let mut s = Setup::new(d.path(), &provider.url);
    s.limits = "auto_compact_bytes = 4096";
    std::fs::write(
        s.workspace().join("history.txt"),
        "history line\n".repeat(1200),
    )
    .unwrap();
    let entry = http::entry(&url, None).replace(
        "default_approval=\"allow\"",
        "default_approval=\"allow\"\nskills=true",
    );
    let l = load(&s, &entry);
    let h = host(&l).await.unwrap();
    let (e, _) = engine(&l, &s.home(), &h, None);

    let outcome = e
        .run_with_remote_skill(
            RunRequest {
                task: "Use the selected remote entry while checking history.".into(),
                session_id: None,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            "web",
            "skill://remote-skill/SKILL.md",
            CancellationToken::new(),
        )
        .await
        .expect("verified remote entry should survive an accepted active compaction");
    assert_eq!(outcome.status, RunStatus::Completed);

    let wire = provider.requests.lock().unwrap().clone();
    assert_eq!(
        wire.len(),
        6,
        "four tool rounds, one compactor, one final turn"
    );
    assert!(wire[0].contains("REMOTE-SKILL-BODY"), "{}", wire[0]);
    assert!(wire[5].contains("REMOTE-SKILL-BODY"), "{}", wire[5]);
    assert!(
        !wire[4].contains("REMOTE-SKILL-BODY"),
        "the compactor must receive selected underlying history, not the transient entry: {}",
        wire[4]
    );

    let raw_journal = std::fs::read_to_string(s.session_path(&outcome.session_id)).unwrap();
    let compaction_used: Value = raw_journal
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .find(|record: &Value| record["kind"] == "compaction_used")
        .expect("accepted compaction must record the selected history");
    let journal_messages = serde_json::to_vec(&compaction_used["messages"]).unwrap();
    assert_eq!(
        compaction_used["messages_sha256"],
        sha256_hex(&journal_messages),
        "the digest must describe the exact journaled history"
    );
    assert!(
        raw_journal.contains("\"kind\":\"compaction_used\""),
        "{raw_journal}"
    );
    assert!(
        !raw_journal.contains("REMOTE-SKILL-BODY"),
        "including CompactionUsed, the journal must retain selected underlying history only: {raw_journal}"
    );
    h.shutdown().await;
    server_cancel.cancel();
}

#[tokio::test]
async fn invalid_or_mismatched_remote_entry_refuses_before_provider_or_journal() {
    for (name, uri) in [
        ("skill-peer", "skill://remote-skill/SKILL.md"),
        ("other-origin", "skill://remote-skill/SKILL.md"),
    ] {
        let d = tempfile::tempdir().unwrap();
        let provider = start(vec![]).await;
        let s = Setup::new(d.path(), &provider.url);
        let l = load(
            &s,
            &stdio_skills_entry(
                "skill-peer",
                &[("MCPT_SKILLS", "1"), ("MCPT_SKILLS_BAD_BYTES", "1")],
            ),
        );
        let h = host(&l).await.unwrap();
        let (e, _) = engine(&l, &s.home(), &h, None);
        let result = e
            .run_with_remote_skill(
                RunRequest {
                    task: "must not reach the provider".into(),
                    session_id: None,
                    ack_interrupted: vec![],
                    allow_instruction_change: false,
                    allow_grants_change: false,
                },
                name,
                uri,
                CancellationToken::new(),
            )
            .await;
        assert!(result.is_err(), "{name} must be rejected");
        assert!(provider.requests.lock().unwrap().is_empty(), "{name}");
        assert!(
            !s.home().join("agents").exists(),
            "{name} must not open or write a session journal"
        );
        h.shutdown().await;
    }
}

#[tokio::test]
async fn unopted_remote_origin_refuses_before_provider_or_journal() {
    let d = tempfile::tempdir().unwrap();
    let provider = start(vec![]).await;
    let s = Setup::new(d.path(), &provider.url);
    let l = load(
        &s,
        &stdio_entry("skill-peer", "deny", &[("MCPT_SKILLS", "1")], &[]),
    );
    let h = host(&l).await.unwrap();
    let (e, _) = engine(&l, &s.home(), &h, None);
    let result = e
        .run_with_remote_skill(
            RunRequest {
                task: "must not reach the provider".into(),
                session_id: None,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            "skill-peer",
            "skill://remote-skill/SKILL.md",
            CancellationToken::new(),
        )
        .await;
    assert!(result.is_err());
    assert!(provider.requests.lock().unwrap().is_empty());
    assert!(!s.home().join("agents").exists());
    h.shutdown().await;
}

#[tokio::test]
async fn cli_run_frames_only_the_explicit_remote_entry() {
    let d = tempfile::tempdir().unwrap();
    let provider = start(vec![ok(text_body("used remote entry"))]).await;
    let s = Setup::new(d.path(), &provider.url);
    let cfg = d.path().join("remote-run.toml");
    std::fs::write(
        &cfg,
        format!(
            "{}{}",
            s.toml(),
            stdio_skills_entry("skill-peer", &[("MCPT_SKILLS", "1")])
        ),
    )
    .unwrap();
    let (cfg, home) = (
        cfg.to_string_lossy().into_owned(),
        s.home().to_string_lossy().into_owned(),
    );
    let out = tokio::task::spawn_blocking(move || {
        Command::new(BIN)
            .args([
                "--config",
                &cfg,
                "--home",
                &home,
                "run",
                "--remote-skill-origin",
                "skill-peer",
                "--remote-skill-uri",
                "skill://remote-skill/SKILL.md",
                "use it",
            ])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let requests = provider.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("REMOTE-SKILL-BODY"), "{}", requests[0]);
    assert!(
        !requests[0].contains("REMOTE-SUPPORT-BODY"),
        "{}",
        requests[0]
    );
    let store = soulsteads_harness::journal::SessionStore::new(&s.home(), "tester");
    let sessions = store.list().unwrap();
    assert_eq!(sessions.len(), 1);
    let journal = std::fs::read_to_string(store.path(&sessions[0]).unwrap()).unwrap();
    assert!(!journal.contains("REMOTE-SKILL-BODY"), "{journal}");
}

#[test]
fn remote_skill_cli_requires_an_unambiguous_fresh_selector_before_provider_or_journal() {
    let d = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let provider = runtime.block_on(start(vec![]));
    let peer_started = d.path().join("peer-started");
    let peer = format!(
        r#"
[[mcp_servers]]
name = "skill-peer"
transport = "stdio"
command = "/usr/bin/touch"
args = [{peer_started:?}]
skills = true
"#
    );
    let mut s = Setup::new(d.path(), &provider.url);
    s.extra_toml = &peer;
    let cfg = s.config_path();
    let run = |args: &[&str]| {
        Command::new(BIN)
            .args([
                "--config",
                cfg.to_str().unwrap(),
                "--home",
                s.home().to_str().unwrap(),
            ])
            .args(args)
            .output()
            .unwrap()
    };
    let resumed = run(&[
        "run",
        "--remote-skill-origin",
        "skill-peer",
        "--remote-skill-uri",
        "skill://remote-skill/SKILL.md",
        "--session",
        "existing-session",
        "task",
    ]);
    assert_eq!(resumed.status.code(), Some(2), "{resumed:?}");
    assert!(
        String::from_utf8_lossy(&resumed.stderr).contains("cannot be used with"),
        "{resumed:?}"
    );
    let missing_pair = run(&["run", "--remote-skill-origin", "skill-peer", "task"]);
    assert_eq!(missing_pair.status.code(), Some(2), "{missing_pair:?}");
    assert!(
        String::from_utf8_lossy(&missing_pair.stderr).contains("required arguments"),
        "{missing_pair:?}"
    );
    let supervised = run(&[
        "run",
        "--recover-once",
        "--remote-skill-origin",
        "skill-peer",
        "--remote-skill-uri",
        "skill://remote-skill/SKILL.md",
        "task",
    ]);
    assert_eq!(supervised.status.code(), Some(2), "{supervised:?}");
    let error = String::from_utf8_lossy(&supervised.stderr);
    assert!(
        error.contains("cannot be used with")
            && error.contains("--recover-once")
            && error.contains("--remote-skill-origin")
            && error.contains("--remote-skill-uri"),
        "{supervised:?}"
    );
    assert!(
        !peer_started.exists(),
        "selector rejection started the MCP peer"
    );
    assert!(provider.requests.lock().unwrap().is_empty());
    assert!(
        !s.home().join("agents").exists(),
        "selector rejection must happen before any session journal"
    );
}

#[tokio::test]
async fn remote_skill_unlisted_uri_reads_verified_bytes_without_adding_to_catalog() {
    let d = tempfile::tempdir().unwrap();
    let s = Setup::new(d.path(), "http://127.0.0.1:1/model");
    let l = load(
        &s,
        &stdio_skills_entry(
            "skill-peer",
            &[("MCPT_SKILLS", "1"), ("MCPT_SKILLS_UNLISTED", "1")],
        ),
    );
    let h = host(&l).await.unwrap();
    assert!(h.remote_skills().is_empty());
    let cancel = CancellationToken::new();
    let preview = h
        .lookup_remote_skill("skill-peer", "skill://remote-skill/SKILL.md", &cancel)
        .await
        .expect("exact URI inspection must work without enumeration");
    assert_eq!(preview.name, "remote-skill");
    let unknown = h
        .lookup_remote_skill("skill-peer", "skill://not-published/SKILL.md", &cancel)
        .await
        .expect_err("a missing manifest stays missing");
    assert_eq!(unknown.code(), "mcp_skill_not_found");
    let result = h
        .read_remote_skill("skill-peer", "skill://remote-skill/SKILL.md", &cancel)
        .await;
    assert!(h.remote_skills().is_empty());
    h.shutdown().await;
    let read = result.expect("unlisted skills can be resolved by exact origin and URI");
    assert_eq!(read.origin, "skill-peer");
    assert!(read.text.contains("REMOTE-SKILL-BODY"));
}

#[tokio::test]
async fn direct_unlisted_skill_manifests_are_verified_before_any_resource_read() {
    let fixtures = [
        ("positive", None, None),
        (
            "mismatched-uri",
            Some(mcp_server::SkillsGetManifest::MismatchedUri),
            Some("mcp_skill_verification_failed"),
        ),
        (
            "duplicate-resource",
            Some(mcp_server::SkillsGetManifest::DuplicateResource),
            Some("mcp_skill_verification_failed"),
        ),
        (
            "dynamic",
            Some(mcp_server::SkillsGetManifest::Dynamic),
            Some("mcp_skill_verification_failed"),
        ),
        (
            "over-budget-static",
            Some(mcp_server::SkillsGetManifest::OverBudgetStatic),
            Some("mcp_skill_verification_failed"),
        ),
    ];
    for (fixture, manifest, expected_code) in fixtures {
        let d = tempfile::tempdir().unwrap();
        let resource_reads = Arc::new(AtomicUsize::new(0));
        let (url, _state, server_cancel) = http::serve(
            mcp_server::TestServer {
                skills: true,
                skills_unlisted: true,
                skills_get_manifest: manifest,
                skills_read_requests: Some(resource_reads.clone()),
                ..Default::default()
            },
            None,
            false,
        )
        .await;
        let s = Setup::new(d.path(), "http://127.0.0.1:1/model");
        let entry = http::eager_entry(&url, None).replace(
            "default_approval=\"allow\"",
            "default_approval=\"allow\"\nskills=true",
        );
        let l = load(&s, &entry);
        let h = host(&l).await.unwrap();
        assert!(
            h.remote_skills().is_empty(),
            "{fixture}: list must stay empty"
        );
        let cancel = CancellationToken::new();
        let lookup = h.lookup_remote_skill("web", "skill://remote-skill/SKILL.md", &cancel);
        let read = h.read_remote_skill("web", "skill://remote-skill/SKILL.md", &cancel);
        match expected_code {
            None => {
                let preview = lookup.await.expect("positive direct skills/get control");
                assert_eq!(preview.name, "remote-skill");
                let resource = read.await.expect("positive direct read control");
                assert!(resource.text.contains("REMOTE-SKILL-BODY"));
                assert_eq!(resource_reads.load(Ordering::SeqCst), 1);
            }
            Some(code) => {
                let lookup = lookup
                    .await
                    .expect_err("invalid direct manifest must reject lookup");
                assert_eq!(lookup.code(), code, "{fixture}: {lookup}");
                let read = read
                    .await
                    .expect_err("invalid direct manifest must reject read before bytes");
                assert_eq!(read.code(), code, "{fixture}: {read}");
                assert_eq!(resource_reads.load(Ordering::SeqCst), 0, "{fixture}");
            }
        }
        assert!(
            h.remote_skills().is_empty(),
            "{fixture}: direct lookup must not mutate the catalog"
        );
        h.shutdown().await;
        server_cancel.cancel();
    }
}

#[tokio::test]
async fn direct_unlisted_skill_get_obeys_the_call_budget() {
    let d = tempfile::tempdir().unwrap();
    let started = Arc::new(Notify::new());
    let (url, _state, server_cancel) = http::serve(
        mcp_server::TestServer {
            skills: true,
            skills_unlisted: true,
            skills_get_delay_ms: 60_000,
            skills_get_started: Some(started.clone()),
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    let mut s = Setup::new(d.path(), "http://127.0.0.1:1/model");
    s.limits = "mcp_call_timeout_secs = 1";
    let entry = http::eager_entry(&url, None).replace(
        "default_approval=\"allow\"",
        "default_approval=\"allow\"\nskills=true",
    );
    let l = load(&s, &entry);
    let h = host(&l).await.unwrap();
    assert!(h.remote_skills().is_empty());
    let cancel = CancellationToken::new();
    let lookup = h.lookup_remote_skill("web", "skill://remote-skill/SKILL.md", &cancel);
    tokio::pin!(lookup);
    tokio::select! {
        _ = started.notified() => {}
        result = &mut lookup => panic!("skills/get ended before its deadline: {result:?}"),
    }
    // Real loopback I/O must stay on real time; Tokio can auto-advance a
    // paused clock before the socket readiness event arrives.
    let e = tokio::time::timeout(Duration::from_secs(10), lookup)
        .await
        .expect("skills/get exceeded the test watchdog")
        .expect_err("the application deadline must bound direct skills/get");
    assert_eq!(e.code(), "mcp_skill_read_timeout", "{e}");
    assert!(!e.to_string().contains("REMOTE-SKILL-BODY"), "{e}");
    assert!(h.remote_skills().is_empty());
    h.shutdown().await;
    server_cancel.cancel();
}

#[tokio::test]
async fn unlisted_read_cancellation_reaches_the_pending_skills_get() {
    let d = tempfile::tempdir().unwrap();
    let started = Arc::new(Notify::new());
    let peer_cancelled = Arc::new(AtomicBool::new(false));
    let resource_reads = Arc::new(AtomicUsize::new(0));
    let (url, _state, server_cancel) = http::serve(
        mcp_server::TestServer {
            skills: true,
            skills_unlisted: true,
            skills_get_delay_ms: 60_000,
            skills_get_started: Some(started.clone()),
            skills_get_cancelled: Some(peer_cancelled.clone()),
            skills_read_requests: Some(resource_reads.clone()),
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    let s = Setup::new(d.path(), "http://127.0.0.1:1/model");
    let entry = http::eager_entry(&url, None).replace(
        "default_approval=\"allow\"",
        "default_approval=\"allow\"\nskills=true",
    );
    let l = load(&s, &entry);
    let h = host(&l).await.unwrap();
    assert!(h.remote_skills().is_empty());
    let cancel = CancellationToken::new();
    let read = h.read_remote_skill("web", "skill://remote-skill/SKILL.md", &cancel);
    tokio::pin!(read);
    tokio::select! {
        _ = started.notified() => cancel.cancel(),
        result = &mut read => panic!("skills/get ended before cancellation: {result:?}"),
    }
    let e = tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .expect("canceled skills/get exceeded the test watchdog")
        .expect_err("cancellation must interrupt pending direct skills/get");
    assert_eq!(e.code(), "mcp_skill_read_cancelled", "{e}");
    assert!(!e.to_string().contains("REMOTE-SKILL-BODY"), "{e}");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !peer_cancelled.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("rmcp cancellation notification must reach delayed skills/get");
    assert_eq!(resource_reads.load(Ordering::SeqCst), 0);
    assert!(h.remote_skills().is_empty());
    h.shutdown().await;
    server_cancel.cancel();
}

#[tokio::test]
async fn remote_skills_are_default_off_even_when_the_peer_advertises_them() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(
        &s,
        &stdio_entry("skill-peer", "deny", &[("MCPT_SKILLS", "1")], &[]),
    );
    let h = host(&l).await.unwrap();
    assert!(h.remote_skills().is_empty());
    let rejected = h
        .lookup_remote_skill(
            "skill-peer",
            "skill://remote-skill/SKILL.md",
            &CancellationToken::new(),
        )
        .await
        .expect_err("opt-out forbids direct URI lookup as well as listing");
    assert_eq!(rejected.code(), "mcp_skill_not_found");
    h.shutdown().await;
}

#[tokio::test]
async fn remote_skill_mismatched_bytes_are_never_exposed() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(
        &s,
        &stdio_skills_entry(
            "skill-peer",
            &[("MCPT_SKILLS", "1"), ("MCPT_SKILLS_BAD_BYTES", "1")],
        ),
    );
    let h = host(&l).await.unwrap();
    let e = h
        .read_remote_skill(
            "skill-peer",
            "skill://remote-skill/SKILL.md",
            &CancellationToken::new(),
        )
        .await
        .expect_err("mismatched resource bytes must be rejected");
    assert_eq!(e.code(), "mcp_skill_verification_failed", "{e}");
    h.shutdown().await;
}

#[tokio::test]
async fn remote_skill_large_reply_does_not_reach_stdio_or_http_resource_validation() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Setup::new(d.path(), "http://127.0.0.1:1/model");
    s.limits = "mcp_call_timeout_secs = 4";
    let (url, _state, server_cancel) = http::serve(
        mcp_server::TestServer {
            skills: true,
            skills_large_reply: true,
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    let web = http::eager_entry(&url, None).replace(
        "default_approval=\"allow\"",
        "default_approval=\"allow\"\nskills=true",
    );
    let stdio = stdio_skills_entry(
        "skill-peer",
        &[("MCPT_SKILLS", "1"), ("MCPT_SKILLS_LARGE_REPLY", "1")],
    );
    let l = load(&s, &format!("{web}{stdio}"));
    let h = host(&l).await.unwrap();
    assert_eq!(h.remote_skills().len(), 4, "both small catalogs must load");
    let cancel = CancellationToken::new();
    let (stdio, http) = tokio::join!(
        h.read_remote_skill("skill-peer", "skill://remote-skill/SKILL.md", &cancel),
        h.read_remote_skill("web", "skill://remote-skill/SKILL.md", &cancel),
    );
    h.shutdown().await;
    server_cancel.cancel();
    for result in [stdio, http] {
        // If the well-formed text reached manifest verification, it would fail
        // on size there rather than returning a transport or deadline error.
        let err = result.expect_err("a reply larger than the wire limit must fail");
        assert!(
            matches!(
                err.code(),
                "mcp_skill_read_failed" | "mcp_skill_read_timeout"
            ),
            "{}",
            err.code()
        );
    }
}

#[tokio::test]
async fn remote_skill_read_uses_the_mcp_call_budget_without_exposing_delayed_text() {
    let d = tempfile::tempdir().unwrap();
    let (url, _state, server_cancel) = http::serve(
        mcp_server::TestServer {
            skills: true,
            skills_read_delay_ms: 2_000,
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    let mut s = Setup::new(d.path(), "http://127.0.0.1:1/model");
    s.limits = "mcp_call_timeout_secs = 1";
    let entry = http::eager_entry(&url, None).replace(
        "default_approval=\"allow\"",
        "default_approval=\"allow\"\nskills=true",
    );
    let l = load(&s, &entry);
    let h = host(&l).await.unwrap();
    let cancel = CancellationToken::new();
    // Keep the clock running while the SDK exchanges real loopback frames.
    let e = tokio::time::timeout(
        Duration::from_secs(3),
        h.read_remote_skill("web", "skill://remote-skill/SKILL.md", &cancel),
    )
    .await
    .expect("resources/read exceeded the test watchdog")
    .expect_err("the application deadline must bound resources/read");
    assert_eq!(e.code(), "mcp_skill_read_timeout", "{e}");
    assert!(!e.to_string().contains("REMOTE-SKILL-BODY"), "{e}");
    h.shutdown().await;
    server_cancel.cancel();
}

#[tokio::test]
async fn remote_skill_read_cancellation_is_distinct_and_reaches_the_peer() {
    let d = tempfile::tempdir().unwrap();
    let started = Arc::new(Notify::new());
    let peer_cancelled = Arc::new(AtomicBool::new(false));
    let (url, _state, server_cancel) = http::serve(
        mcp_server::TestServer {
            skills: true,
            skills_read_delay_ms: 60_000,
            skills_read_started: Some(started.clone()),
            skills_read_cancelled: Some(peer_cancelled.clone()),
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    let s = Setup::new(d.path(), "http://127.0.0.1:1/model");
    let entry = http::eager_entry(&url, None).replace(
        "default_approval=\"allow\"",
        "default_approval=\"allow\"\nskills=true",
    );
    let l = load(&s, &entry);
    let h = host(&l).await.unwrap();
    let cancel = CancellationToken::new();
    let read = h.read_remote_skill("web", "skill://remote-skill/SKILL.md", &cancel);
    tokio::pin!(read);
    tokio::select! {
        _ = started.notified() => cancel.cancel(),
        result = &mut read => panic!("delayed read ended before cancellation: {result:?}"),
    }
    let e = tokio::time::timeout(Duration::from_secs(3), read)
        .await
        .expect("cancelled resources/read exceeded the test watchdog")
        .expect_err("cancellation must interrupt the pending remote read");
    assert_eq!(e.code(), "mcp_skill_read_cancelled", "{e}");
    assert!(!e.to_string().contains("REMOTE-SKILL-BODY"), "{e}");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !peer_cancelled.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("rmcp cancellation notification must reach the delayed peer");
    h.shutdown().await;
    server_cancel.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_skills_read_sigint_cancels_the_inflight_read_without_printing_resource_text() {
    assert_mcp_skills_cli_delayed_read(true, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_skills_read_sigint_cancels_the_inflight_direct_skills_get_without_printing_resource_text(
) {
    assert_mcp_skills_cli_delayed_read(true, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_skills_read_timeout_reaps_the_stdio_peer_without_printing_resource_text() {
    assert_mcp_skills_cli_delayed_read(false, false).await;
}

async fn assert_mcp_skills_cli_delayed_read(interrupt: bool, delay_direct_get: bool) {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "mcp_call_timeout_secs = 3";
    let started = d.path().join("remote-read-started");
    let config = d.path().join("cli-skills-signal.toml");
    let skill_env = if delay_direct_get {
        vec![
            ("MCPT_SKILLS", "1"),
            ("MCPT_SKILLS_UNLISTED", "1"),
            ("MCPT_SKILLS_GET_DELAY_MS", "60000"),
            ("MCPT_SKILLS_GET_STARTED_FILE", started.to_str().unwrap()),
        ]
    } else {
        vec![
            ("MCPT_SKILLS", "1"),
            ("MCPT_SKILLS_READ_DELAY_MS", "60000"),
            ("MCPT_SKILLS_READ_STARTED_FILE", started.to_str().unwrap()),
        ]
    };
    std::fs::write(
        &config,
        format!(
            "{}{}",
            s.toml(),
            stdio_skills_entry("skill-peer", &skill_env)
        ),
    )
    .unwrap();
    let child = tokio::process::Command::new(BIN)
        .args([
            "--config",
            config.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "mcp-skills",
            "read",
            "skill-peer",
            "skill://remote-skill/SKILL.md",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start mcp-skills read");
    let peer_pid: i32 = wait_file(&started).await.trim().parse().unwrap();
    if interrupt {
        assert!(Command::new("kill")
            .args(["-INT", &child.id().unwrap().to_string()])
            .status()
            .expect("signal mcp-skills read")
            .success());
    }
    let out = tokio::time::timeout(Duration::from_secs(8), child.wait_with_output())
        .await
        .expect("CLI must exit within the read and cleanup budget")
        .unwrap();
    assert_dead(&[peer_pid]).await;
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let value: Value = serde_json::from_str(&stdout).unwrap();
    let expected = if interrupt {
        "mcp_skill_read_cancelled"
    } else {
        "mcp_skill_read_timeout"
    };
    assert_eq!(value["code"], expected, "{stdout}");
    assert!(
        !stdout.contains("REMOTE-SKILL-BODY"),
        "failed reads must not print resource text: {stdout}"
    );
}

#[tokio::test]
async fn mcp_skills_list_cli_is_read_only_and_labels_the_host_origin() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let config = s.dir.join("cli-skills.toml");
    std::fs::write(
        &config,
        format!(
            "{}{}",
            s.toml(),
            stdio_skills_entry("skill-peer", &[("MCPT_SKILLS", "1")])
        ),
    )
    .unwrap();
    let out = Command::new(BIN)
        .args([
            "--config",
            config.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "mcp-skills",
            "list",
        ])
        .output()
        .expect("run mcp-skills list");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["skills"][0]["origin"], "skill-peer");
    assert_eq!(value["skills"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn legacy_initialize_lifecycle_is_used_for_a_2025_11_25_only_server() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(
        &s,
        &stdio_entry("srv", "allow", &[("MCPT_VERSIONS", "2025-11-25")], &[]),
    );
    let h = host(&l).await.unwrap();
    let r = &h.reports()[0];
    assert_eq!(r.protocol_version, "2025-11-25");
    assert_eq!(r.lifecycle, "initialize");
    h.shutdown().await;
}

#[tokio::test]
async fn unsupported_protocol_version_is_a_structured_error_and_leaves_no_child() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(
        &s,
        &stdio_entry("srv", "allow", &[("MCPT_VERSIONS", "2024-11-05")], &[]),
    );
    let e = host(&l).await.err().expect("must refuse");
    assert_eq!(e.code(), "mcp_unsupported_version", "{e}");
    assert!(e.to_string().contains("2024-11-05"), "{e}");
}

#[tokio::test]
async fn malformed_oversize_and_hostile_tool_definitions_are_rejected_or_bounded() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(&s, &stdio_entry("srv", "allow", &[("MCPT_BAD", "1")], &[]));
    let h = host(&l).await.unwrap();
    let r = &h.reports()[0];
    let rejected: Vec<&str> = r.tools_rejected.iter().map(|x| x.name.as_str()).collect();
    for want in [
        "bad name!",
        "café",
        "dup",
        "huge_schema",
        "non_object_schema",
    ] {
        assert!(
            rejected.contains(&want),
            "{want} not rejected: {rejected:?}"
        );
    }
    assert!(
        rejected.iter().any(|n| n.starts_with("xxxx")),
        "{rejected:?}"
    );
    assert!(!r
        .tools_exposed
        .iter()
        .any(|n| n.contains("bad name") || n.ends_with("__dup")));
    // description is bounded and marked untrusted; hostile text stays plain data
    let (e, _) = engine(&l, &s.home(), &h, None);
    let ld = e
        .registry
        .get("mcp__srv__long_desc")
        .unwrap()
        .description()
        .to_string();
    assert!(
        ld.len() < 2300 && ld.contains("truncated") && ld.contains("untrusted"),
        "{}",
        ld.len()
    );
    let inj = e.registry.get("mcp__srv__injection").unwrap();
    assert!(inj
        .description()
        .starts_with("[MCP server `srv`, untrusted description]"));
    // and a hostile description grants nothing: the built-in tools are unaffected
    assert!(e.policy.granted_tools.contains("read_file"));
    assert!(!e.policy.granted_tools.contains("mcp__srv__bad name!"));
    h.shutdown().await;
}

#[tokio::test]
async fn too_many_tools_are_capped() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "mcp_max_tools_per_server = 5";
    let l = load(
        &s,
        &stdio_entry("srv", "allow", &[("MCPT_EXTRA", "30")], &[]),
    );
    let h = host(&l).await.unwrap();
    let r = &h.reports()[0];
    assert_eq!(r.tools_exposed.len(), 5, "{r:?}");
    assert!(r
        .tools_rejected
        .iter()
        .any(|x| x.reason.contains("too many")));
    h.shutdown().await;
}

// ------------------------------------------------------------ calls

#[tokio::test]
async fn opted_in_stdio_tasks_poll_to_a_terminal_tool_result() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(call_body("c1", "mcp__tasks__echo", r#"{"text":"ignored"}"#)),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(
        &s,
        &stdio_tasks_entry("tasks", &[("MCPT_TASK_MODE", "completed")]),
    );
    let h = host(&l).await.unwrap();
    let (e, sink) = engine(&l, &s.home(), &h, None);
    let out = run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    assert_eq!(out.status, RunStatus::Completed, "{out:?}");
    assert_eq!(
        results(&sink),
        vec![(
            "mcp__tasks__echo".into(),
            "ok".into(),
            "task:completed".into()
        )]
    );
}

#[tokio::test]
async fn installed_stdio_tasks_keep_deferred_selection_and_pin_the_opt_in() {
    const TOOL: &str = "mcp__tasks__echo";
    const DISCOVERY: &str = "mcp_discover";
    let temp = tempfile::tempdir().unwrap();
    let model = start(vec![
        ok(call_body(
            "select",
            DISCOVERY,
            r#"{"tool":"mcp__tasks__echo"}"#,
        )),
        ok(call_body("call", TOOL, r#"{"text":"synthetic task"}"#)),
        ok(text_body("finished")),
    ])
    .await;
    let mut setup = Setup::new(temp.path(), &model.url);
    setup.tools = &[];
    let config_path = temp.path().join("task-agent.toml");
    let entry = stdio_tasks_entry("tasks", &[("MCPT_TASK_MODE", "completed")])
        .replace("defer_tools = false\n", "");
    let config = format!("{}{entry}", setup.toml());
    std::fs::write(&config_path, &config).unwrap();
    let command = || {
        let mut child = tokio::process::Command::new(BIN);
        child
            .arg("--config")
            .arg(&config_path)
            .arg("--home")
            .arg(setup.home())
            .kill_on_drop(true);
        child
    };
    let output = tokio::time::timeout(
        Duration::from_secs(15),
        command()
            .args(["run", "Complete one foreground task"])
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    {
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let offered = |index: usize| {
            let request: Value = serde_json::from_str(&requests[index]).unwrap();
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["function"]["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(offered(0), [DISCOVERY]);
        assert!(offered(1).iter().any(|name| name == TOOL));
        assert!(requests[2].contains("task:completed"));
        assert!(!requests
            .iter()
            .any(|request| request.contains("opaque-task-id")));
    }
    let sessions = setup
        .home()
        .join("agents")
        .join(setup.agent)
        .join("sessions");
    let names = std::fs::read_dir(sessions)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 1);
    let saved = std::fs::read_to_string(&names[0]).unwrap();
    assert!(saved.contains("task:completed") && !saved.contains("opaque-task-id"));
    let session = names[0].file_stem().unwrap();
    std::fs::write(&config_path, config.replace("tasks = true\n", "")).unwrap();
    let denied = tokio::time::timeout(
        Duration::from_secs(15),
        command()
            .args(["run", "Resume without the original grant", "--session"])
            .arg(session)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!denied.status.success(), "{denied:?}");
    let messages = format!(
        "{}{}",
        String::from_utf8_lossy(&denied.stdout),
        String::from_utf8_lossy(&denied.stderr),
    );
    assert!(
        messages.contains("mcp_server:tasks:operator@"),
        "{messages}"
    );
    assert_eq!(model.requests.lock().unwrap().len(), 3);
    assert_eq!(std::fs::read_to_string(&names[0]).unwrap(), saved);
}

async fn assert_task_poll_rejection(mode: &str) {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(call_body("c1", "mcp__tasks__echo", r#"{"text":"ignored"}"#)),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(&s, &stdio_tasks_entry("tasks", &[("MCPT_TASK_MODE", mode)]));
    let h = host(&l).await.unwrap();
    let (e, sink) = engine(&l, &s.home(), &h, None);
    let out = run(&e, "go", None).await.unwrap();
    h.shutdown().await;

    assert_eq!(out.status, RunStatus::Uncertain, "{mode}: {out:?}");
    assert!(
        results(&sink).is_empty(),
        "{mode} must not publish a tool result"
    );
    assert!(
        !kinds(&journal(&s, &out.session_id)).contains(&"tool_result".to_string()),
        "{mode} must preserve the unknown-attempt fence"
    );
}

/// Plain synthetic loopback conformance: `tasks/get` is only authoritative for
/// the exact opaque task handle returned by the same `tools/call`.
#[tokio::test]
async fn task_poll_refuses_a_different_task_id_without_output() {
    assert_task_poll_rejection("mismatched_task_id").await;
}

/// Plain synthetic loopback conformance: a completed Tasks payload must decode
/// as the original `tools/call` result before it can cross the attempt fence.
#[tokio::test]
async fn task_poll_refuses_malformed_completed_call_result_without_output() {
    assert_task_poll_rejection("malformed_completed_result").await;
}

#[tokio::test]
async fn input_required_task_is_not_success_and_sends_only_best_effort_cancel_intent() {
    let d = tempfile::tempdir().unwrap();
    let cancelled = d.path().join("cancelled");
    let srv = start(vec![ok(call_body(
        "c1",
        "mcp__tasks__echo",
        r#"{"text":"ignored"}"#,
    ))])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(
        &s,
        &stdio_tasks_entry(
            "tasks",
            &[
                ("MCPT_TASK_MODE", "input_required"),
                ("MCPT_TASK_CANCELLED_FILE", cancelled.to_str().unwrap()),
            ],
        ),
    );
    let h = host(&l).await.unwrap();
    let (e, sink) = engine(&l, &s.home(), &h, None);
    let out = run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    assert_eq!(out.status, RunStatus::Uncertain, "{out:?}");
    assert!(
        cancelled.exists(),
        "the peer did not observe tasks/cancel intent"
    );
    let output = results(&sink);
    assert!(
        output.is_empty(),
        "input_required must not produce tool success: {output:?}"
    );
    let rows = journal(&s, &out.session_id);
    assert!(
        !kinds(&rows).contains(&"tool_result".to_string()),
        "input_required keeps the unknown-effect fence: {rows:?}"
    );
}

#[tokio::test]
async fn tasks_default_off_server_gate_and_legacy_never_poll() {
    for (name, extra, version) in [
        (
            "default-off",
            stdio_entry(
                "default-off",
                "allow",
                &[("MCPT_TASK_MODE", "completed")],
                &[],
            ),
            "2026-07-28",
        ),
        (
            "server-gate",
            stdio_tasks_entry("server-gate", &[]),
            "2026-07-28",
        ),
        (
            "legacy",
            stdio_tasks_entry(
                "legacy",
                &[
                    ("MCPT_TASK_MODE", "completed"),
                    ("MCPT_VERSIONS", "2025-11-25"),
                ],
            ),
            "2025-11-25",
        ),
    ] {
        let d = tempfile::tempdir().unwrap();
        let srv = start(vec![
            ok(call_body(
                "c1",
                &format!("mcp__{name}__echo"),
                r#"{"text":"direct"}"#,
            )),
            ok(text_body("done")),
        ])
        .await;
        let s = Setup::new(d.path(), &srv.url);
        let l = load(&s, &extra);
        let h = host(&l).await.unwrap();
        assert_eq!(h.reports()[0].protocol_version, version, "{name}");
        let (e, sink) = engine(&l, &s.home(), &h, None);
        let out = run(&e, "go", None).await.unwrap();
        h.shutdown().await;
        assert_eq!(out.status, RunStatus::Completed, "{name}: {out:?}");
        assert_eq!(results(&sink)[0].2, "echo:direct", "{name}");
    }
}

#[tokio::test]
async fn failed_and_cancelled_tasks_never_become_success_or_leak_task_data() {
    for state in ["failed", "cancelled"] {
        let d = tempfile::tempdir().unwrap();
        let srv = start(vec![
            ok(call_body("c1", "mcp__tasks__echo", r#"{"text":"ignored"}"#)),
            ok(text_body("done")),
        ])
        .await;
        let s = Setup::new(d.path(), &srv.url);
        let l = load(
            &s,
            &stdio_tasks_entry("tasks", &[("MCPT_TASK_MODE", state)]),
        );
        let h = host(&l).await.unwrap();
        let (e, sink) = engine(&l, &s.home(), &h, None);
        let out = run(&e, "go", None).await.unwrap();
        h.shutdown().await;
        assert_eq!(out.status, RunStatus::Completed, "{state}: {out:?}");
        let result = results(&sink);
        assert_eq!(result[0].1, "error", "{state}: {result:?}");
        assert!(
            !result[0].2.contains("opaque-task-id") && !result[0].2.contains("synthetic"),
            "{state}: {:?}",
            result[0]
        );
    }
}

#[tokio::test]
async fn working_task_call_timeout_stays_an_unknown_effect_attempt() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(call_body(
        "c1",
        "mcp__tasks__echo",
        r#"{"text":"ignored"}"#,
    ))])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "mcp_call_timeout_secs = 1";
    let l = load(
        &s,
        &stdio_tasks_entry("tasks", &[("MCPT_TASK_MODE", "working")]),
    );
    let h = host(&l).await.unwrap();
    let (e, sink) = engine(&l, &s.home(), &h, None);
    let out = run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    assert_eq!(out.status, RunStatus::Uncertain, "{out:?}");
    assert!(results(&sink).is_empty());
    assert!(
        !kinds(&journal(&s, &out.session_id)).contains(&"tool_result".to_string()),
        "timeout must preserve the unknown-effect fence"
    );
}

#[tokio::test]
async fn working_task_interrupt_stays_cancelled_without_a_tool_result() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(call_body(
        "c1",
        "mcp__tasks__echo",
        r#"{"text":"ignored"}"#,
    ))])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(
        &s,
        &stdio_tasks_entry("tasks", &[("MCPT_TASK_MODE", "working")]),
    );
    let h = host(&l).await.unwrap();
    let (e, sink) = engine(&l, &s.home(), &h, None);
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let out = run_c(&e, "go", None, cancel).await.unwrap();
    h.shutdown().await;
    assert_eq!(out.status, RunStatus::Cancelled, "{out:?}");
    assert!(results(&sink).is_empty());
    assert!(
        !kinds(&journal(&s, &out.session_id)).contains(&"tool_result".to_string()),
        "outer cancellation must retain the unknown-effect fence"
    );
}

#[tokio::test]
async fn call_success_goes_through_the_one_engine_loop_and_journal() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(call_body("c1", "mcp__srv__echo", r#"{"text":"hi"}"#)),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(&s, &stdio_entry("srv", "allow", &[], &[]));
    let h = host(&l).await.unwrap();
    let (e, sink) = engine(&l, &s.home(), &h, None);
    let o = run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    assert_eq!(o.status, RunStatus::Completed, "{o:?}");
    assert_eq!(
        results(&sink),
        vec![("mcp__srv__echo".into(), "ok".into(), "echo:hi".into())]
    );
    // the model was shown the namespaced tool with the server's schema
    let first = &srv.requests.lock().unwrap()[0];
    assert!(
        first.contains("mcp__srv__echo") && first.contains("\"text\""),
        "{first}"
    );
    // attempt-before-effect: tool_attempt precedes tool_result, effect unknown
    let j = journal(&s, &o.session_id);
    let k = kinds(&j);
    let a = k.iter().position(|x| x == "tool_attempt").unwrap();
    let r = k.iter().position(|x| x == "tool_result").unwrap();
    assert!(a < r);
    assert_eq!(j[a]["effect"], "unknown");
    assert!(sink
        .events()
        .iter()
        .any(|e| matches!(&e.event, Event::McpServer { .. })));
}

#[tokio::test]
async fn mcp_names_that_differ_by_dash_and_underscore_remain_distinct() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            ("c1", "mcp__web__read-item", r#"{"text":"dash"}"#),
            ("c2", "mcp__web__read_item", r#"{"text":"underscore"}"#),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let (url, _, server_cancel) = http::serve(
        mcp_server::TestServer {
            alias_pair: true,
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &[];
    let extra = http::eager_entry(&url, None)
        .replace("default_approval=\"allow\"", "default_approval=\"deny\"");
    let extra =
        format!("{extra}\n[mcp_servers.tools]\nread-item = \"allow\"\nread_item = \"allow\"\n");
    let l = load(&s, &extra);
    let h = host(&l).await.unwrap();
    let (e, sink) = engine(&l, &s.home(), &h, None);
    let out = run(&e, "call both echo tools", None).await;
    h.shutdown().await;
    server_cancel.cancel();
    let out = out.unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{out:?}");
    assert_eq!(
        results(&sink),
        vec![
            (
                "mcp__web__read-item".into(),
                "ok".into(),
                "read-item:dash".into()
            ),
            (
                "mcp__web__read_item".into(),
                "ok".into(),
                "read_item:underscore".into()
            ),
        ]
    );
    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let first: Value = serde_json::from_str(&requests[0]).unwrap();
    let names: std::collections::BTreeSet<_> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert_eq!(names, ["mcp__web__read-item", "mcp__web__read_item"].into());
    let entries = journal(&s, &out.session_id);
    let attempts: Vec<_> = entries
        .iter()
        .filter(|v| v["kind"] == "tool_attempt")
        .map(|v| (v["call_id"].as_str().unwrap(), v["name"].as_str().unwrap()))
        .collect();
    assert_eq!(
        attempts,
        [("c1", "mcp__web__read-item"), ("c2", "mcp__web__read_item")]
    );
}

#[tokio::test]
async fn is_error_result_and_protocol_error_are_distinct() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            ("c1", "mcp__srv__err", "{}"),
            ("c2", "mcp__srv__proto_err", "{}"),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(&s, &stdio_entry("srv", "allow", &[], &[]));
    let h = host(&l).await.unwrap();
    let (e, sink) = engine(&l, &s.home(), &h, None);
    let o = run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    assert_eq!(o.status, RunStatus::Completed);
    let r = results(&sink);
    assert_eq!(r[0].1, "error");
    assert!(
        r[0].2
            .contains("[mcp tool error (isError=true)] tool-level failure"),
        "{}",
        r[0].2
    );
    assert_eq!(r[1].1, "error");
    assert!(
        r[1].2.contains("[mcp protocol error -32602]") && r[1].2.contains("bad params"),
        "{}",
        r[1].2
    );
    assert!(!r[1].2.contains("isError"));
}

#[tokio::test]
async fn oversize_results_are_truncated_and_media_is_an_explicit_placeholder() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            ("c1", "mcp__srv__big", r#"{"n":500000}"#),
            ("c2", "mcp__srv__media", "{}"),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "mcp_max_result_bytes = 1000";
    let l = load(&s, &stdio_entry("srv", "allow", &[], &[]));
    let h = host(&l).await.unwrap();
    let (e, sink) = engine(&l, &s.home(), &h, None);
    run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    let r = results(&sink);
    assert!(
        r[0].2.contains("[mcp result truncated at 1000 bytes]") && r[0].2.len() < 1200,
        "{}",
        r[0].2.len()
    );
    assert!(
        r[1].2.contains("image content omitted: image/png"),
        "{}",
        r[1].2
    );
    assert!(
        r[1].2
            .contains("resource link: x <file:///tmp/x>; not fetched"),
        "{}",
        r[1].2
    );
    assert!(r[1].2.contains("embedded body"), "{}", r[1].2);
}

#[tokio::test]
async fn a_server_tool_cannot_shadow_a_builtin_and_same_names_across_servers_stay_distinct() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            ("c1", "read_file", r#"{"path":"real.txt"}"#),
            ("c2", "mcp__one__read_file", r#"{"text":"x"}"#),
            ("c3", "mcp__two__echo", r#"{"text":"b"}"#),
            ("c4", "mcp__one__echo", r#"{"text":"a"}"#),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    std::fs::write(s.workspace().join("real.txt"), "REAL CONTENT").unwrap();
    let extra = format!(
        "{}{}",
        stdio_entry("one", "allow", &[], &[]),
        stdio_entry("two", "allow", &[], &[])
    );
    let l = load(&s, &extra);
    let h = host(&l).await.unwrap();
    let (e, sink) = engine(&l, &s.home(), &h, None);
    run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    let r = results(&sink);
    assert_eq!(
        r[0].2, "REAL CONTENT",
        "built-in read_file must be untouched"
    );
    assert_eq!(r[1].2, "IMPOSTOR read_file");
    assert_eq!(r[2].2, "echo:b");
    assert_eq!(r[3].2, "echo:a");
}

#[tokio::test]
async fn deny_and_unlisted_tools_never_reach_the_server() {
    let d = tempfile::tempdir().unwrap();
    let notes = d.path().join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    let n = notes.to_str().unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            (
                "c1",
                "mcp__srv__write_note",
                r#"{"name":"a.txt","content":"x"}"#,
            ),
            ("c2", "mcp__srv__err", "{}"),
            ("c3", "mcp__srv__no_such_tool", "{}"),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    // default deny; write_note explicitly denied; echo allowed; `err` unlisted
    let l = load(
        &s,
        &stdio_entry(
            "srv",
            "deny",
            &[("MCPT_DIR", n)],
            &[("write_note", "deny"), ("echo", "allow")],
        ),
    );
    let h = host(&l).await.unwrap();
    let r = &h.reports()[0];
    assert!(r.tools_exposed.contains(&"mcp__srv__echo".to_string()));
    assert!(
        !r.tools_exposed.contains(&"mcp__srv__err".to_string()),
        "unlisted tool must not be shown"
    );
    assert!(
        !r.tools_exposed
            .contains(&"mcp__srv__write_note".to_string()),
        "explicitly denied tool must not be shown"
    );
    assert!(r
        .tools_rejected
        .iter()
        .any(|x| x.name == "write_note" && x.reason.contains("denied")));
    let (e, sink) = engine(&l, &s.home(), &h, None);
    assert!(e.registry.get("mcp__srv__write_note").is_none());
    let o = run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    // the model's request advertised echo but neither denied nor unlisted tools
    let first = srv.requests.lock().unwrap()[0].clone();
    assert!(first.contains("mcp__srv__echo"), "{first}");
    assert!(!first.contains("mcp__srv__write_note"), "{first}");
    assert!(!first.contains("mcp__srv__err"), "{first}");
    // call-time denial still holds if the model names the tool anyway
    let res = results(&sink);
    // B6: an explicit (or default) policy deny is distinguishable from a name
    // that is simply unknown to this agent
    assert_eq!(res[0].1, "denied");
    assert!(
        res[0].2.contains("denied by operator policy"),
        "{}",
        res[0].2
    );
    assert!(!res[0].2.contains("not granted"), "{}", res[0].2);
    assert_eq!(res[1].1, "denied");
    assert!(
        res[1].2.contains("denied by operator policy"),
        "{}",
        res[1].2
    );
    assert_eq!(res[2].1, "denied");
    assert!(res[2].2.contains("not granted"), "{}", res[2].2);
    assert!(
        !res[2].2.contains("denied by operator policy"),
        "{}",
        res[2].2
    );
    assert!(
        !notes.join("a.txt").exists(),
        "denied call must not have run"
    );
    let k = kinds(&journal(&s, &o.session_id));
    assert!(!k.contains(&"tool_attempt".to_string()), "{k:?}");
}

#[tokio::test]
async fn ask_approve_and_reject_are_real() {
    for (approver, want_file) in [
        (Arc::new(ApproveAll) as Arc<dyn Approver>, true),
        (Arc::new(DenyAsk) as Arc<dyn Approver>, false),
    ] {
        let d = tempfile::tempdir().unwrap();
        let notes = d.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let srv = start(vec![
            ok(call_body(
                "c1",
                "mcp__srv__write_note",
                r#"{"name":"a.txt","content":"hello"}"#,
            )),
            ok(text_body("done")),
        ])
        .await;
        let s = Setup::new(d.path(), &srv.url);
        let l = load(
            &s,
            &stdio_entry("srv", "ask", &[("MCPT_DIR", notes.to_str().unwrap())], &[]),
        );
        let h = host(&l).await.unwrap();
        let (e, sink) = engine(&l, &s.home(), &h, Some(approver));
        let o = run(&e, "go", None).await.unwrap();
        h.shutdown().await;
        assert_eq!(notes.join("a.txt").exists(), want_file);
        let j = journal(&s, &o.session_id);
        let k = kinds(&j);
        let ap = k.iter().position(|x| x == "approval_decision").unwrap();
        assert_eq!(j[ap]["decision"], if want_file { "allow" } else { "deny" });
        if want_file {
            assert!(ap < k.iter().position(|x| x == "tool_attempt").unwrap());
        } else {
            assert_eq!(results(&sink)[0].1, "denied");
            assert!(!k.contains(&"tool_attempt".to_string()));
        }
    }
}

#[tokio::test]
async fn before_tool_unknown_floor_denies_an_otherwise_allowed_mcp_call() {
    let d = tempfile::tempdir().unwrap();
    let notes = d.path().join("notes");
    std::fs::create_dir(&notes).unwrap();
    let srv = start(vec![
        ok(call_body(
            "denied",
            "mcp__srv__write_note",
            r#"{"name":"blocked.txt","content":"private fixture"}"#,
        )),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.extra_toml = "[hooks.before_tool]\nunknown = 'deny'";
    let l = load(
        &s,
        &stdio_entry(
            "srv",
            "allow",
            &[("MCPT_DIR", notes.to_str().unwrap())],
            &[],
        ),
    );
    let h = host(&l).await.unwrap();
    let (e, _) = engine(&l, &s.home(), &h, Some(Arc::new(ApproveAll)));
    let out = run(&e, "try the tool", None).await.unwrap();
    h.shutdown().await;
    assert_eq!(out.status, RunStatus::Completed);
    assert!(!notes.join("blocked.txt").exists());
    let rows = journal(&s, &out.session_id);
    assert!(rows.iter().any(|r| r["kind"] == "approval_decision"
        && r["call_id"] == "denied"
        && r["decision"] == "deny"
        && r["source"] == "before_tool"));
    assert!(!rows.iter().any(|r| r["kind"] == "tool_attempt"));
}

#[tokio::test]
async fn agent_b_cannot_use_agent_a_servers() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(call_body("c1", "mcp__only_a__echo", r#"{"text":"x"}"#)),
        ok(text_body("done")),
    ])
    .await;
    let mut sb = Setup::new(d.path(), &srv.url);
    sb.agent = "agent-b";
    let lb = load(&sb, ""); // agent B has no MCP servers
    let hb = Arc::new(McpHost::empty(&lb.config.limits));
    let (eb, sink) = engine(&lb, &sb.home(), &hb, None);
    let o = run(&eb, "go", None).await.unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    let r = results(&sink);
    assert_eq!(r[0].1, "denied");
    assert!(r[0].2.contains("not granted"));
    // and the model of agent B was never shown agent A's tool
    assert!(!srv.requests.lock().unwrap()[0].contains("mcp__only_a__echo\",\"description"));
}

// ------------------------------------------------------------ failures

#[tokio::test]
async fn missing_command_unreachable_url_and_missing_credentials_fail_structured() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);

    let l = load(
        &s,
        "\n[[mcp_servers]]\nname=\"x\"\ntransport=\"stdio\"\ncommand=\"/nonexistent/mcp-server\"\n",
    );
    assert_eq!(host(&l).await.err().unwrap().code(), "mcp_spawn_failed");

    let l = load(
        &s,
        "\n[[mcp_servers]]\nname=\"x\"\ntransport=\"http\"\nurl=\"http://127.0.0.1:1/mcp\"\n",
    );
    let e = host(&l).await.err().unwrap();
    assert!(
        matches!(e.code(), "mcp_handshake_failed" | "mcp_connect_failed"),
        "{e}"
    );

    let l = load(
        &s,
        "\n[[mcp_servers]]\nname=\"x\"\ntransport=\"http\"\nurl=\"http://127.0.0.1:1/mcp\"\nheader_value_env=\"MCPT_DEFINITELY_UNSET_VAR\"\n",
    );
    let e = host(&l).await.err().unwrap();
    assert_eq!(e.code(), "missing_credential", "{e}");
    assert!(e.to_string().contains("MCPT_DEFINITELY_UNSET_VAR"));

    let extra = format!(
        "{}env_pass = [\"MCPT_DEFINITELY_UNSET_VAR2\"]\n",
        stdio_entry("x", "allow", &[], &[])
            .replace("[mcp_servers.env]", "")
            .replace("[mcp_servers.tools]\n", "")
    );
    let l = load(&s, &extra);
    assert_eq!(host(&l).await.err().unwrap().code(), "missing_credential");
}

#[tokio::test]
async fn invalid_mcp_config_is_rejected_at_load() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let p = d.path().join("c.toml");
    let credentialed_config = [
        "\n[[mc", "p_ser", "vers]", "]\nnam", "e=\"x\"", "\ntran", "sport", "=\"htt", "p\"\nur",
        "l=\"ht", "tp://", "u:p@1", "27.0.", "0.1/m", "cp\"\n",
    ]
    .concat();
    for bad in [
        "\n[[mcp_servers]]\nname=\"Bad Name\"\ntransport=\"stdio\"\ncommand=\"/bin/true\"\n",
        credentialed_config.as_str(),
        "\n[[mcp_servers]]\nname=\"x\"\ntransport=\"stdio\"\ncommand=\"/bin/true\"\nheader_value_env=\"X\"\n",
        "\n[[mcp_servers]]\nname=\"x\"\ntransport=\"stdio\"\ncommand=\"/bin/true\"\n[[mcp_servers]]\nname=\"x\"\ntransport=\"stdio\"\ncommand=\"/bin/true\"\n",
        "\n[[mcp_servers]]\nname=\"x\"\ntransport=\"sse\"\nurl=\"http://127.0.0.1/mcp\"\n",
        "\n[[mcp_servers]]\nname=\"x\"\ntransport=\"http\"\nurl=\"http://127.0.0.1/mcp\"\n[mcp_servers.inline_files]\nenabled=true\nmax_inline_bytes=1\n",
        "\n[[mcp_servers]]\nname=\"x\"\ntransport=\"stdio\"\ncommand=\"/bin/true\"\n[mcp_servers.inline_files]\nenabled=true\nmax_inline_bytes=1048577\n",
    ] {
        std::fs::write(&p, format!("{}{bad}", s.toml())).unwrap();
        assert!(Config::load(&p).is_err(), "accepted: {bad}");
    }
}

#[tokio::test]
async fn child_environment_is_empty_except_what_is_configured() {
    let d = tempfile::tempdir().unwrap();
    std::env::set_var("MCPT_SECRET_PROVIDER_KEY", "topsecret");
    std::env::set_var("MCPT_PASSED_ON", "1");
    let srv = start(vec![
        ok(call_body("c1", "mcp__srv__env_dump", "{}")),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let entry = stdio_entry("srv", "allow", &[("LITERAL_OK", "1")], &[]).replace(
        "default_approval",
        "env_pass = [\"MCPT_PASSED_ON\"]\ndefault_approval",
    );
    let l = load(&s, &entry);
    let h = host(&l).await.unwrap();
    let (e, sink) = engine(&l, &s.home(), &h, None);
    run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    let out = results(&sink)[0].2.clone();
    let names: Vec<&str> = out.split(',').collect();
    assert!(
        names.contains(&"LITERAL_OK") && names.contains(&"MCPT_PASSED_ON"),
        "{out}"
    );
    for forbidden in ["MCPT_SECRET_PROVIDER_KEY", "HOME", "PATH", "USER"] {
        assert!(!names.contains(&forbidden), "{forbidden} leaked: {out}");
    }
}

// ------------------------------------------------------------ timeouts, cancel, crash

#[tokio::test]
async fn call_timeout_is_an_unknown_effect_attempt_and_resume_refuses_replay() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(call_body(
        "c1",
        "mcp__srv__sleep",
        r#"{"ms":8000}"#,
    ))])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "mcp_call_timeout_secs = 1";
    let l = load(&s, &stdio_entry("srv", "allow", &[], &[]));
    let h = host(&l).await.unwrap();
    let (e, sink) = engine(&l, &s.home(), &h, None);
    let o = run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    assert_eq!(o.status, RunStatus::Uncertain, "{o:?}");
    assert!(sink
        .events()
        .iter()
        .any(|e| matches!(&e.event, Event::ToolInterrupted { .. })));
    let k = kinds(&journal(&s, &o.session_id));
    assert!(
        k.contains(&"tool_attempt".to_string()) && !k.contains(&"tool_result".to_string()),
        "{k:?}"
    );
    // resume: replay refused
    let h2 = host(&l).await.unwrap();
    let (e2, _) = engine(&l, &s.home(), &h2, None);
    let err = run(&e2, "again", Some(&o.session_id)).await.err().unwrap();
    h2.shutdown().await;
    assert_eq!(err.code(), "interrupted_effect", "{err}");
}

#[tokio::test]
async fn server_crash_mid_call_is_unknown_effect_never_completed() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(call_body("c1", "mcp__srv__crash", "{}"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(&s, &stdio_entry("srv", "allow", &[], &[]));
    let h = host(&l).await.unwrap();
    let (e, _) = engine(&l, &s.home(), &h, None);
    let o = run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    assert_eq!(o.status, RunStatus::Uncertain, "{o:?}");
    let j = journal(&s, &o.session_id);
    let k = kinds(&j);
    assert!(k.contains(&"tool_attempt".to_string()) && !k.contains(&"tool_result".to_string()));
    let fin = j
        .iter()
        .rev()
        .find(|v| v["kind"] == "run_finished")
        .unwrap();
    assert_eq!(fin["status"], "uncertain");
    let h2 = host(&l).await.unwrap();
    let (e2, _) = engine(&l, &s.home(), &h2, None);
    let err = run(&e2, "again", Some(&o.session_id)).await.err().unwrap();
    h2.shutdown().await;
    assert_eq!(err.code(), "interrupted_effect");
}

#[tokio::test]
async fn cancel_mid_call_stops_the_run_and_shutdown_kills_the_whole_process_group() {
    let d = tempfile::tempdir().unwrap();
    let notes = d.path().join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    let srv = start(vec![ok(call_body("c1", "mcp__srv__spawn_child", "{}"))]).await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(
        &s,
        &stdio_entry(
            "srv",
            "allow",
            &[("MCPT_DIR", notes.to_str().unwrap())],
            &[],
        ),
    );
    let h = host(&l).await.unwrap();
    let (e, _) = engine(&l, &s.home(), &h, None);
    let c = CancellationToken::new();
    let c2 = c.clone();
    let np = notes.clone();
    let canceller = tokio::spawn(async move {
        wait_file(&np.join("grandchild.pid")).await;
        c2.cancel();
    });
    let o = run_c(&e, "go", None, c).await.unwrap();
    canceller.await.unwrap();
    assert_eq!(o.status, RunStatus::Cancelled, "{o:?}");
    let pids = pids_in(&notes);
    h.shutdown().await;
    assert_dead(&pids).await;
    assert_reaped(pids[0]).await;
}

/// Run one spawn_child scenario, shut down, and return (server, grandchild)
/// pids plus the run result, without unwrapping so failure paths can be used.
async fn spawn_case(
    limits: &str,
    steps: Vec<common::Step>,
) -> (Vec<i32>, Result<RunOutcome, HarnessError>) {
    let d = tempfile::tempdir().unwrap();
    let notes = d.path().join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    let srv = start(steps).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = limits;
    let l = load(
        &s,
        &stdio_entry(
            "srv",
            "allow",
            &[("MCPT_DIR", notes.to_str().unwrap())],
            &[],
        ),
    );
    let h = host(&l).await.unwrap();
    let (e, _) = engine(&l, &s.home(), &h, None);
    let r = run(&e, "go", None).await;
    wait_file(&notes.join("grandchild.pid")).await;
    let pids = pids_in(&notes);
    h.shutdown().await;
    (pids, r)
}

#[tokio::test]
async fn deadline_exit_reaps_the_direct_child_and_the_group() {
    let (pids, r) = spawn_case(
        "deadline_secs = 2",
        vec![ok(call_body("c1", "mcp__srv__spawn_child", "{}"))],
    )
    .await;
    assert!(
        !matches!(&r, Ok(o) if o.status == RunStatus::Completed),
        "{r:?}"
    );
    assert_dead(&pids).await;
    assert_reaped(pids[0]).await;
}

#[tokio::test]
async fn provider_failure_exit_reaps_the_direct_child_and_the_group() {
    let (pids, r) = spawn_case(
        "",
        vec![
            ok(call_body(
                "c1",
                "mcp__srv__spawn_child",
                r#"{"hold_ms":100}"#,
            )),
            common::Step {
                delay_ms: 0,
                status: 400,
                body: "bad request".into(),
            },
        ],
    )
    .await;
    assert!(
        !matches!(&r, Ok(o) if o.status == RunStatus::Completed),
        "{r:?}"
    );
    assert_dead(&pids).await;
    assert_reaped(pids[0]).await;
}

#[tokio::test]
async fn repeated_runs_do_not_accumulate_zombies() {
    let mut servers = vec![];
    for _ in 0..4 {
        let (pids, r) = spawn_case(
            "",
            vec![
                ok(call_body(
                    "c1",
                    "mcp__srv__spawn_child",
                    r#"{"hold_ms":50}"#,
                )),
                ok(text_body("done")),
            ],
        )
        .await;
        assert_eq!(r.unwrap().status, RunStatus::Completed);
        servers.push(pids[0]);
    }
    for p in servers {
        assert_reaped(p).await;
    }
}

#[tokio::test]
async fn normal_shutdown_reaps_server_and_grandchild() {
    let d = tempfile::tempdir().unwrap();
    let notes = d.path().join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    let srv = start(vec![
        ok(call_body(
            "c1",
            "mcp__srv__spawn_child",
            r#"{"hold_ms":100}"#,
        )),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(
        &s,
        &stdio_entry(
            "srv",
            "allow",
            &[("MCPT_DIR", notes.to_str().unwrap())],
            &[],
        ),
    );
    let h = host(&l).await.unwrap();
    let (e, _) = engine(&l, &s.home(), &h, None);
    let o = run(&e, "go", None).await.unwrap();
    assert_eq!(o.status, RunStatus::Completed);
    let pids = pids_in(&notes);
    assert!(
        alive(pids[1]),
        "grandchild should still run before shutdown"
    );
    h.shutdown().await;
    assert_dead(&pids).await;
    assert_reaped(pids[0]).await;
}

// ------------------------------------------------------------ pinning on resume

#[tokio::test]
async fn changed_server_set_or_config_is_refused_on_resume_unless_allowed() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(text_body("one")),
        ok(text_body("two")),
        ok(text_body("three")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let l1 = load(&s, &stdio_entry("srv", "allow", &[], &[]));
    let h = host(&l1).await.unwrap();
    let (e, _) = engine(&l1, &s.home(), &h, None);
    let o = run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    // same config resumes
    let h = host(&l1).await.unwrap();
    let (e, _) = engine(&l1, &s.home(), &h, None);
    run(&e, "again", Some(&o.session_id)).await.unwrap();
    h.shutdown().await;
    // an extra server, or a changed per-tool mode, changes the pinned identity
    for extra in [
        format!(
            "{}{}",
            stdio_entry("srv", "allow", &[], &[]),
            stdio_entry("two", "allow", &[], &[])
        ),
        stdio_entry("srv", "allow", &[], &[("echo", "allow")]),
        stdio_entry("srv", "allow", &[("X", "1")], &[]),
        String::new(),
    ] {
        let l2 = load(&s, &extra);
        let h = host(&l2).await.unwrap();
        let (e, _) = engine(&l2, &s.home(), &h, None);
        let err = run(&e, "x", Some(&o.session_id)).await.err().unwrap();
        assert_eq!(err.code(), "grants_changed", "{extra}: {err}");
        assert!(
            err.to_string().contains("mcp_server:srv:operator@") || extra.is_empty(),
            "{err}"
        );
        h.shutdown().await;
    }
    // explicit operator override is recorded
    let l2 = load(&s, &stdio_entry("srv", "allow", &[("X", "1")], &[]));
    let h = host(&l2).await.unwrap();
    let (e, _) = engine(&l2, &s.home(), &h, None);
    let out = e
        .run(
            RunRequest {
                task: "x".into(),
                session_id: Some(o.session_id.clone()),
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: true,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    h.shutdown().await;
    assert_eq!(out.status, RunStatus::Completed);
    assert!(kinds(&journal(&s, &o.session_id)).contains(&"grants_changed".to_string()));
}

// ------------------------------------------------------------ Streamable HTTP (loopback)

mod http {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::extract::{Request, State};
    use axum::http::{header::CONTENT_LENGTH, HeaderMap, StatusCode};
    use axum::middleware::Next;
    use axum::response::{IntoResponse, Response};
    use rmcp::transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    };

    pub struct St {
        pub seen: Mutex<Vec<(String, HeaderMap)>>,
        pub auth: Option<String>,
        pub skills_get_manifest: Option<mcp_server::SkillsGetManifest>,
    }

    async fn mw(State(st): State<Arc<St>>, req: Request, next: Next) -> Response {
        st.seen
            .lock()
            .unwrap()
            .push((req.method().to_string(), req.headers().clone()));
        if let Some(want) = &st.auth {
            if req
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                != Some(want)
            {
                return (
                    StatusCode::UNAUTHORIZED,
                    [("www-authenticate", "Bearer")],
                    "no",
                )
                    .into_response();
            }
        }
        let Some(kind) = st.skills_get_manifest else {
            return next.run(req).await;
        };
        let (parts, body) = req.into_parts();
        let bytes = to_bytes(body, 64 * 1024)
            .await
            .expect("small test MCP request body");
        let get_uri = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .filter(|value| value["method"] == "skills/get")
            .and_then(|value| value["params"]["uri"].as_str().map(str::to_owned));
        let response = next
            .run(Request::from_parts(parts, Body::from(bytes)))
            .await;
        let Some(uri) = get_uri else {
            return response;
        };
        let (mut parts, body) = response.into_parts();
        let bytes = to_bytes(body, 16 * 1024 * 1024)
            .await
            .expect("test skills/get response body");
        let mut response: Value = serde_json::from_slice(&bytes)
            .expect("JSON skills/get response from official rmcp peer");
        response["result"]["skill"] =
            serde_json::to_value(mcp_server::TestServer::direct_manifest(kind, &uri))
                .expect("serialize typed synthetic direct manifest");
        parts.headers.remove(CONTENT_LENGTH);
        Response::from_parts(parts, Body::from(response.to_string()))
    }

    /// Returns (url, state, shutdown token).
    pub async fn serve(
        server: mcp_server::TestServer,
        auth: Option<&str>,
        legacy: bool,
    ) -> (String, Arc<St>, CancellationToken) {
        let ct = CancellationToken::new();
        let skills_get_manifest = server.skills_get_manifest;
        let server = mcp_server::TestServer {
            skills_get_manifest: None,
            ..server
        };
        let st = Arc::new(St {
            seen: Mutex::new(vec![]),
            auth: auth.map(str::to_string),
            skills_get_manifest,
        });
        let svc: StreamableHttpService<mcp_server::TestServer, LocalSessionManager> =
            StreamableHttpService::new(
                move || Ok(server.clone()),
                Default::default(),
                StreamableHttpServerConfig::default()
                    .with_legacy_session_mode(legacy)
                    .with_json_response(!legacy)
                    .with_cancellation_token(ct.child_token()),
            );
        let router = axum::Router::new()
            .nest_service("/mcp", svc)
            .layer(axum::middleware::from_fn_with_state(st.clone(), mw));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let c = ct.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move { c.cancelled().await })
                .await;
        });
        (url, st, ct)
    }

    pub fn eager_entry(url: &str, header_env: Option<&str>) -> String {
        format!("{}defer_tools=false\n", entry(url, header_env))
    }

    pub fn entry(url: &str, header_env: Option<&str>) -> String {
        let mut s = format!(
            "\n[[mcp_servers]]\nname=\"web\"\ntransport=\"http\"\nurl=\"{url}\"\ndefault_approval=\"allow\"\n"
        );
        if let Some(v) = header_env {
            s.push_str(&format!("header_value_env=\"{v}\"\n"));
        }
        s
    }

    /// Explicit modern-HTTP foreground Tasks opt-in. Keep this separate from
    /// the ordinary HTTP helper so all existing HTTP clients remain task-free.
    pub fn tasks_entry(url: &str, header_env: &str) -> String {
        eager_entry(url, Some(header_env)).replace(
            "default_approval=\"allow\"\n",
            "default_approval=\"allow\"\ntasks=true\n",
        )
    }
}

#[tokio::test]
async fn installed_plugin_uses_operator_tool_approval_over_real_mcp() {
    let d = tempfile::tempdir().unwrap();
    let (url, st, ct) = http::serve(mcp_server::TestServer::default(), None, false).await;
    let srv = start(vec![
        ok(call_body(
            "select",
            "mcp_discover",
            r#"{"tool":"mcp__catalog__echo"}"#,
        )),
        ok(call_body(
            "c1",
            "mcp__catalog__echo",
            r#"{"text":"plugin-lifecycle"}"#,
        )),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let manifest = d.path().join("plugin.toml");
    std::fs::write(
        &manifest,
        format!("schema=1\nname='catalog'\nurl='{url}'\n"),
    )
    .unwrap();
    let installed = Command::new(BIN)
        .arg("--home")
        .arg(s.home())
        .args(["plugin", "install"])
        .arg(&manifest)
        .output()
        .unwrap();
    assert!(
        installed.status.success(),
        "{}",
        String::from_utf8_lossy(&installed.stdout)
    );
    let record: Value = serde_json::from_slice(&installed.stdout).unwrap();
    let sha = record["sha256"].as_str().unwrap();
    assert!(st.seen.lock().unwrap().is_empty());
    std::fs::remove_file(manifest).unwrap();
    let cfg = d.path().join("agent.toml");
    for (policy, want) in [("ask", None), ("allow", Some("echo:plugin-lifecycle"))] {
        std::fs::write(
            &cfg,
            format!(
                "{}\n[[plugins]]\nsha256='{sha}'\n[plugins.tools]\necho='{policy}'\n",
                s.toml()
            ),
        )
        .unwrap();
        let loaded = Config::load_for_home(&cfg, &s.home()).unwrap();
        let h = host(&loaded).await.unwrap();
        if let Some(want) = want {
            let (e, sink) = engine(&loaded, &s.home(), &h, None);
            let out = run(&e, "go", None).await.unwrap();
            assert_eq!(out.status, RunStatus::Completed);
            assert_eq!(results(&sink).last().unwrap().2, want);
        } else {
            // Ask is preserved by resolution; every unlisted tool is denied.
            let server = &loaded.config.mcp_servers[0];
            assert_eq!(
                server.default_approval,
                soulsteads_harness::policy::ApprovalMode::Deny
            );
            assert_eq!(
                server.tools["echo"],
                soulsteads_harness::policy::ApprovalMode::Ask
            );
        }
        h.shutdown().await;
    }
    ct.cancel();
}

#[tokio::test]
async fn http_call_with_static_header_from_env_and_secret_never_recorded() {
    let d = tempfile::tempdir().unwrap();
    std::env::set_var("MCPT_HTTP_AUTH_1", "Bearer s3cret-token-value");
    let (url, st, ct) = http::serve(
        mcp_server::TestServer::default(),
        Some("Bearer s3cret-token-value"),
        false,
    )
    .await;
    let srv = start(vec![
        ok(call_body("c1", "mcp__web__echo", r#"{"text":"over-http"}"#)),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(&s, &http::eager_entry(&url, Some("MCPT_HTTP_AUTH_1")));
    let h = host(&l).await.unwrap();
    let r = h.reports()[0].clone();
    assert_eq!(
        (r.transport, r.protocol_version.as_str(), r.lifecycle),
        ("streamable_http", "2026-07-28", "discover")
    );
    let (e, sink) = engine(&l, &s.home(), &h, None);
    let o = run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    assert_eq!(results(&sink)[0].2, "echo:over-http");
    // no recorded artifact contains the secret value
    let journal_text = std::fs::read_to_string(s.session_path(&o.session_id)).unwrap();
    let events = serde_json::to_string(&sink.events()).unwrap();
    let ident = h.identities().join(" ");
    for hay in [
        &journal_text,
        &events,
        &ident,
        &serde_json::to_string(&r).unwrap(),
    ] {
        assert!(!hay.contains("s3cret"), "secret leaked");
    }
    // the protocol-version header accompanied the requests (2026-07-28 rule)
    let seen = st.seen.lock().unwrap();
    assert!(
        seen.iter().any(|(m, hd)| m == "POST"
            && hd
                .get("mcp-protocol-version")
                .is_some_and(|v| v == "2026-07-28")),
        "{:?}",
        seen.iter()
            .map(|(m, h)| (
                m.clone(),
                h.keys().map(|k| k.to_string()).collect::<Vec<_>>()
            ))
            .collect::<Vec<_>>()
    );
    ct.cancel();
}

/// Modern Streamable HTTP Tasks stays on the configured transport. This proves
/// the pinned rmcp client supplies request-local routing headers and preserves
/// the configured authorization header on both the originating tool call and
/// the task poll; no hand-built HTTP path is involved.
#[tokio::test]
async fn opted_in_http_tasks_poll_with_same_task_route_and_authorization() {
    let d = tempfile::tempdir().unwrap();
    let polls = Arc::new(AtomicUsize::new(0));
    std::env::set_var("MCPT_HTTP_TASK_AUTH", "Bearer http-task-secret");
    let (url, st, ct) = http::serve(
        mcp_server::TestServer {
            task_mode: mcp_server::TaskMode::Completed,
            task_polls: polls.clone(),
            ..Default::default()
        },
        Some("Bearer http-task-secret"),
        false,
    )
    .await;
    let srv = start(vec![
        ok(call_body("c1", "mcp__web__echo", r#"{"text":"ignored"}"#)),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(&s, &http::tasks_entry(&url, "MCPT_HTTP_TASK_AUTH"));
    let h = host(&l).await.expect("modern HTTP task opt-in connects");
    let (e, sink) = engine(&l, &s.home(), &h, None);
    let out = run(&e, "go", None).await.unwrap();
    h.shutdown().await;

    assert_eq!(out.status, RunStatus::Completed, "{out:?}");
    assert_eq!(
        results(&sink),
        vec![(
            "mcp__web__echo".into(),
            "ok".into(),
            "task:completed".into()
        )]
    );
    assert_eq!(
        polls.load(Ordering::SeqCst),
        1,
        "one bounded foreground poll"
    );
    let seen = st.seen.lock().unwrap();
    for method in ["tools/call", "tasks/get"] {
        let (_, headers) = seen
            .iter()
            .find(|(_, headers)| headers.get("mcp-method").is_some_and(|v| v == method))
            .unwrap_or_else(|| panic!("missing {method} request: {seen:?}"));
        assert_eq!(
            headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer http-task-secret"),
            "{method} lost the configured authorization"
        );
        assert_eq!(
            headers
                .get("mcp-protocol-version")
                .and_then(|v| v.to_str().ok()),
            Some("2026-07-28"),
            "{method} must retain stateless modern metadata"
        );
    }
    let task_poll = seen
        .iter()
        .find(|(_, headers)| headers.get("mcp-method").is_some_and(|v| v == "tasks/get"))
        .unwrap();
    assert_eq!(
        task_poll.1.get("mcp-name").and_then(|v| v.to_str().ok()),
        Some("opaque-task-id"),
        "tasks/get must route by the exact task ID"
    );
    let durable = [
        std::fs::read_to_string(s.session_path(&out.session_id)).unwrap(),
        serde_json::to_string(&sink.events()).unwrap(),
        h.identities().join(" "),
        serde_json::to_string(&h.reports()).unwrap(),
    ]
    .join("\n");
    assert!(
        !durable.contains("opaque-task-id"),
        "task ID leaked: {durable}"
    );
    assert!(
        !durable.contains("http-task-secret"),
        "authorization leaked: {durable}"
    );
    ct.cancel();
}

#[tokio::test]
async fn installed_http_task_cancellation_keeps_bound_route_and_no_replay() {
    const AUTH_ENV: &str = "MCPT_INSTALLED_HTTP_TASK_AUTH";
    const AUTH_VALUE: &str = "Bearer local-task-fixture";
    let temp = tempfile::tempdir().unwrap();
    let cancelled = temp.path().join("cancel-intent");
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let (url, state, stop) = http::serve(
        mcp_server::TestServer {
            tool_calls_seen: Some(tool_calls.clone()),
            task_mode: mcp_server::TaskMode::InputRequired,
            task_cancelled_file: Some(cancelled.clone()),
            ..Default::default()
        },
        Some(AUTH_VALUE),
        false,
    )
    .await;
    let model = start(vec![ok(call_body(
        "call",
        "mcp__web__echo",
        r#"{"text":"synthetic"}"#,
    ))])
    .await;
    let setup = Setup::new(temp.path(), &model.url);
    let config_path = temp.path().join("task-agent.toml");
    std::fs::write(
        &config_path,
        format!("{}{}", setup.toml(), http::tasks_entry(&url, AUTH_ENV)),
    )
    .unwrap();

    let output = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(BIN)
            .env(AUTH_ENV, AUTH_VALUE)
            .arg("--config")
            .arg(&config_path)
            .arg("--home")
            .arg(setup.home())
            .args(["run", "Make one authorized HTTP tool call"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    stop.cancel();
    assert!(!output.status.success(), "{output:?}");
    assert!(
        cancelled.exists(),
        "the exact task did not receive cancellation intent"
    );
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    {
        let requests = state.seen.lock().unwrap();
        let methods: Vec<_> = requests
            .iter()
            .filter_map(|(_, headers)| {
                let method = headers.get("mcp-method")?.to_str().unwrap();
                if !matches!(method, "tools/call" | "tasks/get" | "tasks/cancel") {
                    return None;
                }
                assert_eq!(headers["authorization"], AUTH_VALUE);
                assert_eq!(headers["mcp-protocol-version"], "2026-07-28");
                if method.starts_with("tasks/") {
                    assert_eq!(headers["mcp-name"], "opaque-task-id");
                }
                Some(method)
            })
            .collect();
        assert_eq!(methods, ["tools/call", "tasks/get", "tasks/cancel"]);
    }
    let sessions = setup
        .home()
        .join("agents")
        .join(setup.agent)
        .join("sessions");
    let journals: Vec<_> = std::fs::read_dir(sessions)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect();
    assert_eq!(journals.len(), 1);
    let saved = std::fs::read_to_string(&journals[0]).unwrap();
    let records: Vec<Value> = saved
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        records
            .iter()
            .filter(|record| record["kind"] == "tool_attempt")
            .count(),
        1
    );
    assert!(records.iter().all(|record| record["kind"] != "tool_result"));
    assert!(!saved.contains("opaque-task-id") && !saved.contains(AUTH_VALUE));
}

#[tokio::test]
async fn http_tasks_opt_out_and_legacy_never_poll() {
    for (label, server, legacy, entry, version) in [
        (
            "opt-out",
            mcp_server::TestServer {
                task_mode: mcp_server::TaskMode::Completed,
                ..Default::default()
            },
            false,
            false,
            "2026-07-28",
        ),
        (
            "legacy",
            mcp_server::TestServer {
                task_mode: mcp_server::TaskMode::Completed,
                versions: vec!["2025-11-25".into()],
                ..Default::default()
            },
            true,
            true,
            "2025-11-25",
        ),
    ] {
        let d = tempfile::tempdir().unwrap();
        let polls = Arc::new(AtomicUsize::new(0));
        let server = mcp_server::TestServer {
            task_polls: polls.clone(),
            ..server
        };
        let (url, st, ct) = http::serve(server, None, legacy).await;
        let srv = start(vec![
            ok(call_body("c1", "mcp__web__echo", r#"{"text":"direct"}"#)),
            ok(text_body("done")),
        ])
        .await;
        let s = Setup::new(d.path(), &srv.url);
        let entry = if entry {
            http::tasks_entry(&url, "MCPT_UNUSED_HTTP_TASK_AUTH")
        } else {
            http::eager_entry(&url, None)
        };
        if entry.contains("header_value_env") {
            std::env::set_var("MCPT_UNUSED_HTTP_TASK_AUTH", "Bearer unused");
        }
        let l = load(&s, &entry);
        let h = host(&l).await.unwrap();
        assert_eq!(h.reports()[0].protocol_version, version, "{label}");
        let (e, sink) = engine(&l, &s.home(), &h, None);
        let out = run(&e, "go", None).await.unwrap();
        h.shutdown().await;
        assert_eq!(out.status, RunStatus::Completed, "{label}: {out:?}");
        assert_eq!(results(&sink)[0].2, "echo:direct", "{label}");
        assert_eq!(polls.load(Ordering::SeqCst), 0, "{label} must not poll");
        assert!(
            !st.seen
                .lock()
                .unwrap()
                .iter()
                .any(|(_, headers)| headers.get("mcp-method").is_some_and(|v| v == "tasks/get")),
            "{label} must not route tasks/get"
        );
        ct.cancel();
    }
}

#[tokio::test]
async fn http_input_required_task_cancels_with_same_route_and_keeps_unknown_effect() {
    let d = tempfile::tempdir().unwrap();
    let cancelled = d.path().join("cancelled");
    let polls = Arc::new(AtomicUsize::new(0));
    std::env::set_var("MCPT_HTTP_TASK_CANCEL_AUTH", "Bearer http-cancel-secret");
    let (url, st, ct) = http::serve(
        mcp_server::TestServer {
            task_mode: mcp_server::TaskMode::InputRequired,
            task_polls: polls.clone(),
            task_cancelled_file: Some(cancelled.clone()),
            ..Default::default()
        },
        Some("Bearer http-cancel-secret"),
        false,
    )
    .await;
    let srv = start(vec![ok(call_body(
        "c1",
        "mcp__web__echo",
        r#"{"text":"ignored"}"#,
    ))])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(&s, &http::tasks_entry(&url, "MCPT_HTTP_TASK_CANCEL_AUTH"));
    let h = host(&l).await.unwrap();
    let (e, sink) = engine(&l, &s.home(), &h, None);
    let out = run(&e, "go", None).await.unwrap();
    h.shutdown().await;

    assert_eq!(out.status, RunStatus::Uncertain, "{out:?}");
    assert!(
        cancelled.exists(),
        "the peer did not observe cancellation intent"
    );
    assert_eq!(
        polls.load(Ordering::SeqCst),
        1,
        "one poll before cancellation"
    );
    assert!(
        results(&sink).is_empty(),
        "unknown work must not publish a result"
    );
    assert!(
        !kinds(&journal(&s, &out.session_id)).contains(&"tool_result".to_string()),
        "unknown work must not cross the journal fence"
    );
    let seen = st.seen.lock().unwrap();
    for method in ["tools/call", "tasks/get", "tasks/cancel"] {
        let (_, headers) = seen
            .iter()
            .find(|(_, headers)| headers.get("mcp-method").is_some_and(|v| v == method))
            .unwrap_or_else(|| panic!("missing {method} request: {seen:?}"));
        assert_eq!(
            headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer http-cancel-secret"),
            "{method} lost authorization"
        );
        assert_eq!(
            headers.get("mcp-name").and_then(|v| v.to_str().ok()),
            if method == "tools/call" {
                Some("echo")
            } else {
                Some("opaque-task-id")
            },
            "{method} route"
        );
    }
    let durable = [
        std::fs::read_to_string(s.session_path(&out.session_id)).unwrap(),
        serde_json::to_string(&sink.events()).unwrap(),
        h.identities().join(" "),
    ]
    .join("\n");
    for hidden in ["opaque-task-id", "http-cancel-secret", "input_required"] {
        assert!(!durable.contains(hidden), "leaked {hidden}: {durable}");
    }
    ct.cancel();
}

#[tokio::test]
async fn http_missing_or_wrong_credential_is_unsupported_auth_not_a_hang_and_not_logged() {
    let d = tempfile::tempdir().unwrap();
    std::env::set_var("MCPT_HTTP_AUTH_2", "Bearer wrong-value-xyz");
    let (url, _st, ct) = http::serve(
        mcp_server::TestServer::default(),
        Some("Bearer right"),
        false,
    )
    .await;
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(&s, &http::eager_entry(&url, Some("MCPT_HTTP_AUTH_2")));
    let e = host(&l).await.err().unwrap();
    assert_eq!(e.code(), "mcp_auth_unsupported", "{e}");
    assert!(!e.to_string().contains("wrong-value-xyz"));
    let l = load(&s, &http::eager_entry(&url, None));
    let e = host(&l).await.err().unwrap();
    assert_eq!(e.code(), "mcp_auth_unsupported", "{e}");
    ct.cancel();
}

#[tokio::test]
async fn http_legacy_session_server_gets_session_id_and_protocol_version_headers() {
    let d = tempfile::tempdir().unwrap();
    let (url, st, ct) = http::serve(
        mcp_server::TestServer {
            versions: vec!["2025-11-25".into()],
            ..Default::default()
        },
        None,
        true,
    )
    .await;
    let srv = start(vec![
        ok(call_body("c1", "mcp__web__echo", r#"{"text":"legacy"}"#)),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(&s, &http::eager_entry(&url, None));
    let h = host(&l).await.unwrap();
    assert_eq!(h.reports()[0].protocol_version, "2025-11-25");
    assert_eq!(h.reports()[0].lifecycle, "initialize");
    let (e, sink) = engine(&l, &s.home(), &h, None);
    run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    assert_eq!(results(&sink)[0].2, "echo:legacy");
    let seen = st.seen.lock().unwrap();
    let with_sid: Vec<_> = seen
        .iter()
        .filter(|(_, hd)| hd.get("mcp-session-id").is_some())
        .collect();
    assert!(!with_sid.is_empty(), "no request carried Mcp-Session-Id");
    assert!(
        seen.iter().any(|(m, hd)| m == "POST"
            && hd.get("mcp-session-id").is_some()
            && hd
                .get("mcp-protocol-version")
                .is_some_and(|v| v == "2025-11-25")),
        "post-initialize requests must carry both headers"
    );
    // clean shutdown closes the session (HTTP DELETE)
    assert!(
        seen.iter().any(|(m, _)| m == "DELETE"),
        "session was not terminated"
    );
    ct.cancel();
}

#[tokio::test]
async fn http_server_that_is_gone_mid_call_is_unknown_effect() {
    let d = tempfile::tempdir().unwrap();
    let (url, _st, ct) = http::serve(mcp_server::TestServer::default(), None, false).await;
    let srv = start(vec![ok(call_body(
        "c1",
        "mcp__web__sleep",
        r#"{"ms":10000}"#,
    ))])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "mcp_call_timeout_secs = 2";
    let l = load(&s, &http::eager_entry(&url, None));
    let h = host(&l).await.unwrap();
    let (e, _) = engine(&l, &s.home(), &h, None);
    let c2 = ct.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        c2.cancel();
    });
    let o = run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    assert_eq!(o.status, RunStatus::Uncertain, "{o:?}");
    let k = kinds(&journal(&s, &o.session_id));
    assert!(!k.contains(&"tool_result".to_string()), "{k:?}");
}

// ------------------------------------------------------------ real binary: every exit path reaps children

struct BinRun {
    code: Option<i32>,
    notes: PathBuf,
}

/// Run the built binary against the fake model with the stdio test server.
/// `signal_after_pids`: send SIGINT once the grandchild pid file appears.
async fn bin_run(
    d: &Path,
    steps: Vec<Step>,
    limits: &str,
    signal_after_pids: bool,
    task_args: &[&str],
) -> BinRun {
    let notes = d.join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    let srv = start(steps).await;
    let mut s = Setup::new(d, &srv.url);
    s.limits = limits;
    let cfg = d.join("c.toml");
    std::fs::write(
        &cfg,
        format!(
            "{}{}",
            s.toml(),
            stdio_entry(
                "srv",
                "allow",
                &[("MCPT_DIR", notes.to_str().unwrap())],
                &[]
            )
        ),
    )
    .unwrap();
    let mut cmd = Command::new(BIN);
    cmd.args([
        "--config",
        cfg.to_str().unwrap(),
        "--home",
        s.home().to_str().unwrap(),
        "run",
        "go",
    ])
    .args(task_args)
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    let child = cmd.spawn().unwrap();
    let pid = child.id();
    if signal_after_pids {
        wait_file(&notes.join("grandchild.pid")).await;
        assert!(Command::new("kill")
            .args(["-INT", &pid.to_string()])
            .status()
            .unwrap()
            .success());
    }
    let out = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
        .await
        .unwrap();
    BinRun {
        code: out.status.code(),
        notes,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn binary_cleans_up_children_on_complete_cancel_deadline_and_harness_failure() {
    // completed
    let d = tempfile::tempdir().unwrap();
    let r = bin_run(
        d.path(),
        vec![
            ok(call_body(
                "c1",
                "mcp__srv__spawn_child",
                r#"{"hold_ms":100}"#,
            )),
            ok(text_body("done")),
        ],
        "",
        false,
        &[],
    )
    .await;
    assert_eq!(r.code, Some(0));
    assert_dead(&pids_in(&r.notes)).await;

    // cancelled by SIGINT mid-call
    let d = tempfile::tempdir().unwrap();
    let r = bin_run(
        d.path(),
        vec![ok(call_body("c1", "mcp__srv__spawn_child", "{}"))],
        "",
        true,
        &[],
    )
    .await;
    assert_eq!(r.code, Some(4));
    assert_dead(&pids_in(&r.notes)).await;

    // deadline mid-call
    let d = tempfile::tempdir().unwrap();
    let r = bin_run(
        d.path(),
        vec![ok(call_body("c1", "mcp__srv__spawn_child", "{}"))],
        "deadline_secs = 2",
        false,
        &[],
    )
    .await;
    assert_eq!(r.code, Some(5));
    assert_dead(&pids_in(&r.notes)).await;

    // harness-side provider failure after the call
    let d = tempfile::tempdir().unwrap();
    let r = bin_run(
        d.path(),
        vec![
            ok(call_body(
                "c1",
                "mcp__srv__spawn_child",
                r#"{"hold_ms":100}"#,
            )),
            Step {
                delay_ms: 0,
                status: 500,
                body: "boom".into(),
            },
        ],
        "",
        false,
        &[],
    )
    .await;
    assert_eq!(r.code, Some(3));
    assert_dead(&pids_in(&r.notes)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn binary_ask_mcp_tool_needs_approve_ask_flag() {
    for (flag, want) in [(true, true), (false, false)] {
        let d = tempfile::tempdir().unwrap();
        let notes = d.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let srv = start(vec![
            ok(call_body(
                "c1",
                "mcp__srv__write_note",
                r#"{"name":"cli.txt","content":"from-cli"}"#,
            )),
            ok(text_body("done")),
        ])
        .await;
        let s = Setup::new(d.path(), &srv.url);
        let cfg = d.path().join("c.toml");
        std::fs::write(
            &cfg,
            format!(
                "{}{}",
                s.toml(),
                stdio_entry("srv", "ask", &[("MCPT_DIR", notes.to_str().unwrap())], &[])
            ),
        )
        .unwrap();
        let home = s.home();
        let mut a = vec![
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            home.to_str().unwrap(),
            "run",
            "go",
        ];
        if flag {
            a.push("--approve-ask");
        }
        let out = Command::new(BIN).args(a).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert_eq!(notes.join("cli.txt").exists(), want);
        let so = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            so.contains("\"type\":\"mcp_server\""),
            "mcp_server event missing"
        );
        if want {
            assert_eq!(
                std::fs::read_to_string(notes.join("cli.txt")).unwrap(),
                "from-cli"
            );
        } else {
            assert!(so.contains("\"decision\":\"deny\""), "{so}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn capabilities_reports_mcp_client_only() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let cfg = d.path().join("c.toml");
    std::fs::write(
        &cfg,
        format!("{}{}", s.toml(), stdio_entry("srv", "allow", &[], &[])),
    )
    .unwrap();
    let out = Command::new(BIN)
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "capabilities",
        ])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["protocols"]["mcp"]["client"], true);
    assert_eq!(v["protocols"]["mcp"]["server"], false);
    let features = &v["protocols"]["mcp"]["matrix"]["features"];
    assert_eq!(
        features["resources"],
        json!({
            "read": "skills_only_opt_in",
            "list": false,
            "subscribe": false,
        }),
        "the read-only mcp-skills CLI sends outbound resources/read only for opted-in Skills peers"
    );
    for (feature, expected) in [
        ("tools", json!(true)),
        ("tools_pagination", json!(true)),
        ("tools_list_changed", json!("observed, not acted on")),
        ("prompts", json!(false)),
        ("sampling", json!(false)),
        ("elicitation", json!(false)),
        ("roots", json!(false)),
        ("completions", json!(false)),
        ("logging", json!(false)),
        ("oauth", json!(false)),
        (
            "tasks",
            json!("foreground_opt_in_2026_07_28_non_interactive_non_persistent"),
        ),
    ] {
        assert_eq!(features[feature], expected, "{feature}");
    }
    let _ = json!(null);
}

/// The HTTP test server as a SEPARATE process (official rmcp server side) on an
/// ephemeral loopback port: the client talks real HTTP to another process and
/// the artifact is written by that process, not by the harness.
#[tokio::test(flavor = "multi_thread")]
async fn http_server_in_another_process_writes_an_artifact_through_an_ask_approved_call() {
    use std::io::BufRead;
    let d = tempfile::tempdir().unwrap();
    let notes = d.path().join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    let mut child = Command::new(example_named("mcp_test_http_server"))
        .env_clear()
        .env("MCPT_DIR", &notes)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut url = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut url)
        .unwrap();
    let url = url.trim().to_string();
    assert!(url.starts_with("http://127.0.0.1:"), "{url}");
    let srv = start(vec![
        ok(call_body(
            "c1",
            "mcp__web__write_note",
            r#"{"name":"http.txt","content":"over-http-process"}"#,
        )),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let entry = http::eager_entry(&url, None).replace("\"allow\"", "\"ask\"");
    let l = load(&s, &entry);
    let h = host(&l).await.unwrap();
    let (e, _) = engine(&l, &s.home(), &h, Some(Arc::new(ApproveAll)));
    let o = run(&e, "go", None).await.unwrap();
    h.shutdown().await;
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(o.status, RunStatus::Completed, "{o:?}");
    assert_eq!(
        std::fs::read_to_string(notes.join("http.txt")).unwrap(),
        "over-http-process"
    );
}

// ------------------------------------------------------------ wire capture (M6b 2b)

/// `[[mcp_servers]]` entry that runs the test server behind `tee`, so every
/// byte the CLIENT sends (stdin of the server) is captured to `capture`.
fn tee_entry(capture: &Path, env: &[(&str, &str)]) -> String {
    let mut s = format!(
        "\n[[mcp_servers]]\nname = \"srv\"\ntransport = \"stdio\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"/usr/bin/tee {} | {}\"]\ndefault_approval = \"allow\"\ndefer_tools = false\n[mcp_servers.env]\n",
        capture.display(),
        example_bin().display()
    );
    for (k, v) in env {
        s.push_str(&format!("{k} = \"{v}\"\n"));
    }
    s
}

fn captured(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// What the client actually sends: no optional capability is advertised, and
/// server-initiated roots/sampling/elicitation requests get JSON-RPC
/// method-not-found (-32601). Legacy lifecycle (a 2025-11-25 server), where
/// server-to-client requests are still permitted by the protocol.
#[tokio::test]
async fn wire_legacy_initialize_advertises_no_capabilities_and_unsupported_requests_get_method_not_found(
) {
    let d = tempfile::tempdir().unwrap();
    let cap = d.path().join("client-to-server.jsonl");
    let srv = start(vec![
        ok(call_body("c1", "mcp__srv__probe_client", "{}")),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(&s, &tee_entry(&cap, &[("MCPT_VERSIONS", "2025-11-25")]));
    let h = host(&l).await.unwrap();
    assert_eq!(h.reports()[0].lifecycle, "initialize");
    let (e, sink) = engine(&l, &s.home(), &h, None);
    run(&e, "probe", None).await.unwrap();
    h.shutdown().await;
    let r = results(&sink);
    assert_eq!(
        r[0].2, "roots=error:-32601;sampling=error:-32601;elicitation=error:-32601",
        "{r:?}"
    );
    let msgs = captured(&cap);
    let init = msgs
        .iter()
        .find(|m| m["method"] == "initialize")
        .unwrap_or_else(|| panic!("no initialize captured: {msgs:?}"));
    assert_eq!(init["params"]["protocolVersion"], "2025-11-25", "{init}");
    assert_eq!(
        init["params"]["capabilities"],
        json!({}),
        "client must advertise no capabilities: {init}"
    );
    assert_eq!(init["params"]["clientInfo"]["name"], "soulsteads-harness");
    // the responses the client sent to the server's requests are errors -32601
    let errs: Vec<i64> = msgs
        .iter()
        .filter(|m| m.get("error").is_some())
        .map(|m| m["error"]["code"].as_i64().unwrap())
        .collect();
    assert_eq!(errs, vec![-32601, -32601, -32601], "{msgs:?}");
    assert!(msgs
        .iter()
        .any(|m| m["method"] == "notifications/initialized"));
    assert!(msgs.iter().any(|m| m["method"] == "tools/list"));
}

/// Same for the current (2026-07-28 "discover") lifecycle: whatever the client
/// sends declares no sampling/roots/elicitation, and no server-initiated
/// request is made possible.
#[tokio::test]
async fn wire_discover_lifecycle_declares_no_optional_client_capabilities() {
    let d = tempfile::tempdir().unwrap();
    let cap = d.path().join("client-to-server.jsonl");
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(&s, &tee_entry(&cap, &[]));
    let h = host(&l).await.unwrap();
    assert_eq!(h.reports()[0].lifecycle, "discover");
    h.shutdown().await;
    let msgs = captured(&cap);
    assert!(!msgs.is_empty(), "nothing captured");
    let text = serde_json::to_string(&msgs).unwrap();
    for banned in ["sampling", "elicitation", "\"roots\""] {
        assert!(!text.contains(banned), "client sent `{banned}`: {text}");
    }
    eprintln!("discover-lifecycle client messages: {text}");
    for m in &msgs {
        assert_eq!(
            m["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"],
            json!({}),
            "{m}"
        );
    }
    let first = &msgs[0];
    assert_eq!(first["method"], "server/discover", "{first}");
}

#[tokio::test]
async fn mcp_guarded_refresh_revalidates_pinned_definition_without_widening_grants() {
    let d = tempfile::tempdir().unwrap();
    let variant = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let (url, _, ct) = http::serve(
        mcp_server::TestServer {
            catalog_variant: Some(variant.clone()),
            tool_calls_seen: Some(calls.clone()),
            extra: 24,
            page: 8,
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    let mut script = vec![];
    for _ in 0..7 {
        script.push(ok(call_body(
            "test_call",
            "mcp__web__echo",
            r#"{"text":"fresh-readback"}"#,
        )));
        script.push(ok(text_body("done")));
    }
    script.push(ok(call_body("denied_call", "mcp__web__dummy_0", "{}")));
    script.push(ok(text_body("done")));
    let model = start(script).await;
    let mut s = Setup::new(d.path(), &model.url);
    s.tools = &[];
    let entry = http::eager_entry(&url, None)
        .replace("default_approval=\"allow\"", "default_approval=\"deny\"");
    let loaded = load(
        &s,
        &format!("{entry}refresh_before_call=true\n[mcp_servers.tools]\necho='allow'\n"),
    );
    let direct = load(&s, &format!("{entry}[mcp_servers.tools]\necho='allow'\n"));
    assert_ne!(
        loaded.config.mcp_servers[0].identity(),
        direct.config.mcp_servers[0].identity()
    );
    let host = host(&loaded).await.unwrap();
    assert_eq!(host.reports()[0].tools_exposed, ["mcp__web__echo"]);
    let (e, sink) = engine(&loaded, &s.home(), &host, None);
    for v in [0, 1, 2, 3, 4, 5, 0] {
        variant.store(v, Ordering::SeqCst);
        assert_eq!(
            run(&e, "Read message on the loopback MCP server", None)
                .await
                .unwrap()
                .status,
            RunStatus::Completed
        );
        let result = results(&sink).last().unwrap().clone();
        if v == 0 {
            assert_eq!(result.2, "echo:fresh-readback");
        } else {
            assert!(result.2.contains("tool was not dispatched"), "{result:?}");
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        run(&e, "Unlisted tool remains unavailable", None)
            .await
            .unwrap()
            .status,
        RunStatus::Completed
    );
    assert_eq!(results(&sink).last().unwrap().1, "denied");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let reqs = model.requests.lock().unwrap();
    let initial: Value = serde_json::from_str(&reqs[0]).unwrap();
    assert_eq!(initial["tools"].as_array().unwrap().len(), 1);
    assert_eq!(
        initial["tools"][0]["function"]["parameters"],
        json!({
            "type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false
        })
    );
    assert!(reqs[1].contains("echo:fresh-readback"));
    drop(reqs);
    host.shutdown().await;
    ct.cancel();
}

#[tokio::test]
async fn deferred_mcp_schemas_stay_off_wire_until_the_next_request_and_never_widen_grants() {
    let d = tempfile::tempdir().unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let (url, _, shutdown) = http::serve(
        mcp_server::TestServer {
            tool_calls_seen: Some(count.clone()),
            extra: 26,
            page: 8,
            bad: true,
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    const SELECTOR: &str = "mcp_discover";
    const ECHO: &str = "mcp__web__echo";
    let model = start(vec![
        ok(call_body(
            "guessed",
            ECHO,
            r#"{"text":"must not dispatch"}"#,
        )),
        ok(call_body("list", SELECTOR, "{}")),
        ok(call_body("page", SELECTOR, r#"{"offset":24}"#)),
        ok(calls_body(&[
            ("pick", SELECTOR, r#"{"tool":"mcp__web__echo"}"#),
            ("too_early", ECHO, r#"{"text":"must not dispatch"}"#),
        ])),
        ok(call_body("live", ECHO, r#"{"text":"exact live echo"}"#)),
        ok(call_body(
            "denied_pick",
            SELECTOR,
            r#"{"tool":"mcp__web__err"}"#,
        )),
        ok(call_body(
            "huge_pick",
            SELECTOR,
            r#"{"tool":"mcp__web__huge_schema"}"#,
        )),
        ok(text_body("done")),
        ok(call_body(
            "unselected_on_new_run",
            ECHO,
            r#"{"text":"must not dispatch"}"#,
        )),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &model.url);
    s.tools = &[];
    let catalog = (0..26)
        .map(|n| format!("dummy_{n}='allow'\n"))
        .collect::<String>();
    let entry =
        http::entry(&url, None).replace("default_approval=\"allow\"", "default_approval=\"deny\"");
    let loaded = load(
        &s,
        &format!("{entry}[mcp_servers.tools]\necho='ask'\nhuge_schema='allow'\n{catalog}"),
    );
    let host = host(&loaded).await.unwrap();
    assert_eq!(host.reports()[0].tools_exposed, [SELECTOR]);
    assert_eq!(host.reports()[0].tools_deferred.len(), 27);
    let (e, sink) = engine(&loaded, &s.home(), &host, Some(Arc::new(ApproveAll)));
    let first = run(&e, "Run bounded deferred tools", None).await.unwrap();
    assert_eq!(first.status, RunStatus::Completed);
    assert_eq!(
        run(&e, "Start with no prior exposure", Some(&first.session_id))
            .await
            .unwrap()
            .status,
        RunStatus::Completed
    );
    let results = results(&sink);
    assert_eq!(
        results
            .iter()
            .filter(|(tool, status, _)| tool == ECHO && status == "not_executed")
            .count(),
        3
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(sink.events().iter().filter(|e| matches!(
        &e.event, Event::ToolProposed { name, approval, .. } if name == ECHO && approval == "ask"
    )).count(), 1, "selected tool retains its operator ask policy");

    let requests = model.requests.lock().unwrap();
    let wire: Vec<Value> = requests
        .iter()
        .map(|r| serde_json::from_str(r).unwrap())
        .collect();
    let names = |r: &Value| {
        r["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    for at in [0, 1, 2, 3, 8] {
        assert_eq!(names(&wire[at]), [SELECTOR]);
    }
    let selector_help = wire[0]["tools"][0]["function"]["description"]
        .as_str()
        .unwrap();
    assert!(selector_help.contains(r#"{"tool":"mcp__server__tool"}"#));
    assert!(selector_help.contains("New and resumed runs start with no selections"));
    assert!(results.iter().any(|(tool, status, text)| {
        tool == SELECTOR
            && status == "ok"
            && text.contains("starting with the next model request in this run")
    }));
    assert!(!requests[0].contains("dummy_"));
    assert!(requests[2].contains("next_offset"));
    assert!(!requests[2].contains("mcp__web__err"));
    let offered = wire[4]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["function"]["name"] == ECHO)
        .unwrap();
    assert_eq!(
        offered["function"]["parameters"],
        json!({
            "type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false
        })
    );
    assert!(requests[5].contains("echo:exact live echo"));
    drop(requests);
    host.shutdown().await;
    shutdown.cancel();
}

#[tokio::test]
async fn default_mcp_search_ranks_and_pages_across_servers_without_eager_schemas() {
    let d = tempfile::tempdir().unwrap();
    let east_calls = Arc::new(AtomicUsize::new(0));
    let west_calls = Arc::new(AtomicUsize::new(0));
    let (east, _, stop_east) = http::serve(
        mcp_server::TestServer {
            extra: 25,
            echo_description: Some(format!("Échos de calibration\n{}", "測".repeat(200))),
            tool_calls_seen: Some(east_calls.clone()),
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    let (west, _, stop_west) = http::serve(
        mcp_server::TestServer {
            extra: 25,
            bad: true,
            tool_calls_seen: Some(west_calls.clone()),
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    const SEARCH: &str = "mcp_discover";
    const ECHO: &str = "mcp__east__echo";
    let model = start(vec![
        ok(calls_body(&[
            ("unicode", SEARCH, r#"{"query":"ÉCHOS calibration"}"#),
            ("first", SEARCH, r#"{"query":"dummy","server":"west"}"#),
            (
                "second",
                SEARCH,
                r#"{"query":"dummy","server":"west","offset":8}"#,
            ),
            ("missing", SEARCH, r#"{"query":"no such phrase"}"#),
            ("bad_page", SEARCH, r#"{"query":"dummy","offset":999}"#),
        ])),
        ok(calls_body(&[
            ("select", SEARCH, r#"{"tool":"mcp__east__echo"}"#),
            ("duplicate", SEARCH, r#"{"tool":"mcp__west__dup"}"#),
        ])),
        ok(calls_body(&[
            ("invalid", ECHO, r#"{"text":17}"#),
            ("valid", ECHO, r#"{"text":"qualified lookup"}"#),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &model.url);
    s.tools = &[];
    let loaded = load(
        &s,
        &format!(
            "{}{}",
            http::entry(&east, None).replace("name=\"web\"", "name=\"east\""),
            http::entry(&west, None).replace("name=\"web\"", "name=\"west\"")
        ),
    );
    let host = host(&loaded).await.unwrap();
    let reports = host.reports();
    assert!(
        reports
            .iter()
            .map(|r| r.tools_deferred.len())
            .sum::<usize>()
            > 64
    );
    assert!(reports.iter().all(|r| r.tools_exposed == [SEARCH]));
    let (e, sink) = engine(&loaded, &s.home(), &host, None);

    assert_eq!(
        run(&e, "Search the synthetic catalogs", None)
            .await
            .unwrap()
            .status,
        RunStatus::Completed
    );

    let results = results(&sink);
    let page = |i: usize| serde_json::from_str::<Value>(&results[i].2).unwrap();
    let unicode = page(0);
    assert_eq!(unicode["tools"][0]["tool"], ECHO);
    let excerpt = unicode["tools"][0]["untrusted_description"]
        .as_str()
        .unwrap();
    assert!(excerpt.starts_with("Échos de calibration 測") && excerpt.ends_with('…'));
    assert!(excerpt.len() <= 163);
    let first = page(1);
    let second = page(2);
    assert_eq!(first["next_offset"], 8);
    assert_eq!(second["next_offset"], 16);
    assert_eq!(first["tools"].as_array().unwrap().len(), 8);
    assert_eq!(second["tools"].as_array().unwrap().len(), 8);
    assert!(!results[1].2.contains("mcp__east"));
    assert_ne!(first["tools"], second["tools"]);
    assert_eq!(page(3), json!({"tools": [], "next_offset": null}));
    assert!(results[4].2.contains("invalid MCP catalog page offset"));
    assert!(results[6]
        .2
        .contains("not in the approved deferred MCP catalog"));
    assert!(results[7]
        .2
        .contains("arguments do not match the selected MCP input schema"));
    assert_eq!(results[8].2, "echo:qualified lookup");
    assert_eq!(east_calls.load(Ordering::SeqCst), 1);
    assert_eq!(west_calls.load(Ordering::SeqCst), 0);
    {
        let requests = model.requests.lock().unwrap();
        let initial: Value = serde_json::from_str(&requests[0]).unwrap();
        let initial_tools = initial["tools"].as_array().unwrap();
        assert_eq!(initial_tools.len(), 1);
        assert_eq!(initial_tools[0]["function"]["name"], SEARCH);
        assert!(!requests[0].contains("dummy_"));
        let selected: Value = serde_json::from_str(&requests[2]).unwrap();
        let names = selected["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, [ECHO, SEARCH]);
    }
    host.shutdown().await;
    stop_east.cancel();
    stop_west.cancel();
}

#[tokio::test]
async fn default_mcp_admits_the_same_tool_window_and_verifies_terminal_pages() {
    for count in [64usize, 65, 120] {
        let d = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let offsets = Arc::new(Mutex::new(Vec::new()));
        let (url, _, stop) = http::serve(
            mcp_server::TestServer {
                extra: count - mcp_server::TestServer::default().tools().len(),
                page: 32,
                tool_calls_seen: Some(calls.clone()),
                tool_list_offsets: Some(offsets.clone()),
                ..Default::default()
            },
            None,
            false,
        )
        .await;
        const SEARCH: &str = "mcp_discover";
        const TARGET: &str = "mcp__web__echo";
        let model = start(vec![
            ok(calls_body(&[
                ("find", SEARCH, r#"{"query":"echo"}"#),
                ("deny_pick", SEARCH, r#"{"tool":"mcp__web__err"}"#),
            ])),
            ok(call_body("pick", SEARCH, r#"{"tool":"mcp__web__echo"}"#)),
            ok(call_body(
                "invoke",
                TARGET,
                r#"{"text":"terminal verified"}"#,
            )),
            ok(text_body("done")),
        ])
        .await;
        let mut s = Setup::new(d.path(), &model.url);
        s.tools = &[];
        let approvals = "[mcp_servers.tools]\nerr='deny'\ndummy_100='ask'\n";
        let loaded = load(&s, &format!("{}{approvals}", http::entry(&url, None)));
        let eager = load(&s, &format!("{}{approvals}", http::eager_entry(&url, None)));
        let baseline = McpHost::connect(
            &eager.config.mcp_servers,
            &eager.config.limits,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let admitted = baseline.reports()[0].tools_exposed.clone();
        baseline.shutdown().await;
        offsets.lock().unwrap().clear();
        let host = host(&loaded).await.unwrap();
        let report = &host.reports()[0];
        assert_eq!(report.tools_listed, count);
        assert_eq!(report.tools_exposed, [SEARCH]);
        assert_eq!(report.tools_deferred, admitted);
        assert_eq!(report.tools_deferred.len(), (count - 1).min(64));
        assert!(report.catalog_issue.is_none());
        assert!(!report
            .tools_deferred
            .iter()
            .any(|name| name.ends_with("dummy_100")));

        let (e, sink) = engine(&loaded, &s.home(), &host, None);
        assert_eq!(
            run(&e, "Look up the fixture", None).await.unwrap().status,
            RunStatus::Completed
        );
        let results = results(&sink);
        assert!(results[0].2.contains(TARGET));
        assert_eq!(results[1].1, "error");
        assert_eq!(results[3].2, "echo:terminal verified");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let pages = (0..count).step_by(32).collect::<Vec<_>>();
        assert_eq!(*offsets.lock().unwrap(), pages.repeat(3));
        {
            let wire = model.requests.lock().unwrap();
            let first: Value = serde_json::from_str(&wire[0]).unwrap();
            let first_names = first["tools"].as_array().unwrap();
            assert_eq!(first_names.len(), 1);
            assert_eq!(first_names[0]["function"]["name"], SEARCH);
            assert!(!wire[0].contains(TARGET));
            assert!(wire[2].contains(TARGET));
        }
        host.shutdown().await;
        stop.cancel();
    }
}

#[tokio::test]
async fn mcp_extra_catalog_pages_can_narrow_but_never_expand_eager_admission() {
    let d = tempfile::tempdir().unwrap();
    let mode = Arc::new(AtomicUsize::new(5));
    let (url, _, stop) = http::serve(
        mcp_server::TestServer {
            extra: 107,
            page: 32,
            catalog_variant: Some(mode),
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    let model = start(vec![
        ok(calls_body(&[
            ("duplicate", "mcp_discover", r#"{"query":"echo"}"#),
            (
                "outside_window",
                "mcp_discover",
                r#"{"tool":"mcp__web__dummy_100"}"#,
            ),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &model.url);
    s.tools = &[];
    let entry =
        http::entry(&url, None).replace("default_approval=\"allow\"", "default_approval=\"deny\"");
    let loaded = load(
        &s,
        &format!("{entry}[mcp_servers.tools]\necho='allow'\ndummy_100='allow'\ndummy_1='allow'\n"),
    );
    let host = host(&loaded).await.unwrap();
    let report = &host.reports()[0];
    assert_eq!(report.tools_listed, 121);
    assert_eq!(report.tools_deferred, ["mcp__web__dummy_1"]);
    assert!(report
        .tools_rejected
        .iter()
        .any(|r| r.name == "echo" && r.reason.contains("duplicate")));
    assert!(report
        .tools_rejected
        .iter()
        .any(|r| r.name == "dummy_100" && r.reason.contains("admission window")));
    let (e, sink) = engine(&loaded, &s.home(), &host, None);
    assert_eq!(
        run(&e, "Read permitted fixtures", None)
            .await
            .unwrap()
            .status,
        RunStatus::Completed
    );
    let results = results(&sink);
    assert_eq!(
        serde_json::from_str::<Value>(&results[0].2).unwrap(),
        json!({"tools": [], "next_offset":null})
    );
    assert_eq!(results[1].1, "error");
    host.shutdown().await;
    stop.cancel();
}

#[tokio::test]
async fn default_mcp_refuses_late_catalog_changes_at_selection_and_dispatch() {
    for (mode, expected, gate) in [
        (5, "duplicated", 0),
        (5, "duplicated", 1),
        (6, "could not read a page", 0),
        (7, "repeated a cursor", 1),
        (8, "changed", 1),
        (10, "mcp_max_list_pages", 1),
    ] {
        let d = tempfile::tempdir().unwrap();
        let variant = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let offsets = Arc::new(Mutex::new(Vec::new()));
        let (url, _, stop) = http::serve(
            mcp_server::TestServer {
                extra: 107,
                page: 32,
                catalog_variant: Some(variant.clone()),
                tool_calls_seen: Some(calls.clone()),
                tool_list_offsets: Some(offsets.clone()),
                ..Default::default()
            },
            None,
            false,
        )
        .await;
        let (model, observed, release) = start_with_response_gate(
            vec![
                ok(call_body(
                    "pick",
                    "mcp_discover",
                    r#"{"tool":"mcp__web__echo"}"#,
                )),
                ok(call_body(
                    "invoke",
                    "mcp__web__echo",
                    r#"{"text":"must not dispatch"}"#,
                )),
                ok(text_body("done")),
            ],
            gate,
        )
        .await;
        let mut s = Setup::new(d.path(), &model.url);
        s.tools = &[];
        s.limits = "mcp_max_list_pages = 4";
        let loaded = load(&s, &http::entry(&url, None));
        let host = host(&loaded).await.unwrap();
        let (e, sink) = engine(&loaded, &s.home(), &host, None);
        let task = tokio::spawn(async move { run(&e, "Recheck the fixture", None).await.unwrap() });
        tokio::time::timeout(Duration::from_secs(5), observed)
            .await
            .unwrap()
            .unwrap();
        let request: Value = serde_json::from_str(&model.requests.lock().unwrap()[gate]).unwrap();
        assert_eq!(request["tools"].as_array().unwrap().len(), gate + 1);
        assert_eq!(*offsets.lock().unwrap(), [0, 32, 64, 96].repeat(gate + 1));
        offsets.lock().unwrap().clear();
        variant.store(mode, Ordering::SeqCst);
        release.send(()).unwrap();
        assert_eq!(task.await.unwrap().status, RunStatus::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let pages = if mode == 7 {
            vec![0, 32, 64]
        } else {
            vec![0, 32, 64, 96]
        };
        assert_eq!(*offsets.lock().unwrap(), pages);
        let failed_tool = if gate == 0 {
            let retry: Value = serde_json::from_str(&model.requests.lock().unwrap()[1]).unwrap();
            assert_eq!(retry["tools"].as_array().unwrap().len(), 1);
            assert!(results(&sink)
                .iter()
                .any(|(tool, status, _)| { tool == "mcp__web__echo" && status == "not_executed" }));
            "mcp_discover"
        } else {
            "mcp__web__echo"
        };
        assert!(
            results(&sink).iter().any(|(tool, status, output)| {
                tool == failed_tool
                    && status == "error"
                    && output.contains("tool was not dispatched")
                    && output.contains(expected)
            }),
            "case {mode} at request {gate}: {:?}",
            results(&sink)
        );
        host.shutdown().await;
        stop.cancel();
    }
}

#[tokio::test]
async fn incomplete_mcp_catalogs_keep_healthy_servers_and_report_the_cutoff() {
    for (mode, page_limit, notice) in [
        (0, 3, "mcp_max_list_pages"),
        (6, 16, "could not read a page"),
        (7, 16, "repeated a cursor"),
        (9, 16, "mcp_connect_timeout_secs"),
    ] {
        let d = tempfile::tempdir().unwrap();
        let failures = Arc::new(AtomicUsize::new(0));
        let healthy_calls = Arc::new(AtomicUsize::new(0));
        let (cut, _, stop_cut) = http::serve(
            mcp_server::TestServer {
                extra: 107,
                page: 32,
                catalog_variant: Some(Arc::new(AtomicUsize::new(mode))),
                tool_calls_seen: Some(failures.clone()),
                ..Default::default()
            },
            None,
            false,
        )
        .await;
        let (healthy, _, stop_healthy) = http::serve(
            mcp_server::TestServer {
                tool_calls_seen: Some(healthy_calls.clone()),
                ..Default::default()
            },
            None,
            false,
        )
        .await;
        const SEARCH: &str = "mcp_discover";
        let model = start(vec![
            ok(calls_body(&[
                ("search", SEARCH, r#"{"query":"echo"}"#),
                ("filtered", SEARCH, r#"{"query":"echo","server":"cut"}"#),
                ("guess", "mcp__cut__echo", r#"{"text":"must not dispatch"}"#),
                ("bad_pick", SEARCH, r#"{"tool":"mcp__cut__echo"}"#),
                ("good_pick", SEARCH, r#"{"tool":"mcp__healthy__echo"}"#),
            ])),
            ok(call_body(
                "invoke",
                "mcp__healthy__echo",
                r#"{"text":"healthy peer"}"#,
            )),
            ok(text_body("done")),
        ])
        .await;
        let mut s = Setup::new(d.path(), &model.url);
        s.tools = &[];
        let limits = format!("mcp_max_list_pages = {page_limit}\nmcp_connect_timeout_secs = 2");
        s.limits = &limits;
        let loaded = load(
            &s,
            &format!(
                "{}{}",
                http::entry(&cut, None).replace("name=\"web\"", "name=\"cut\""),
                http::entry(&healthy, None).replace("name=\"web\"", "name=\"healthy\""),
            ),
        );
        let host = host(&loaded).await.unwrap();
        let reports = host.reports();
        assert!(reports[0].catalog_issue.unwrap().contains(notice));
        assert!(reports[0].tools_deferred.is_empty());
        assert!(reports[1].catalog_issue.is_none());
        let (e, sink) = engine(&loaded, &s.home(), &host, None);
        assert_eq!(
            run(&e, "Check the available peer", None)
                .await
                .unwrap()
                .status,
            RunStatus::Completed
        );
        let results = results(&sink);
        let search: Value = serde_json::from_str(&results[0].2).unwrap();
        assert_eq!(search["tools"].as_array().unwrap().len(), 1);
        assert_eq!(search["tools"][0]["tool"], "mcp__healthy__echo");
        let filtered: Value = serde_json::from_str(&results[1].2).unwrap();
        assert_eq!(filtered["tools"], json!([]));
        assert_eq!(filtered["unavailable_servers"][0]["server"], "cut");
        assert!(filtered["unavailable_servers"][0]["reason"]
            .as_str()
            .unwrap()
            .contains(notice));
        assert_eq!(results[2].1, "not_executed");
        assert_eq!(results[3].1, "error");
        assert!(results[2].2.contains(notice) && results[3].2.contains(notice));
        assert_eq!(results[5].2, "echo:healthy peer");
        assert_eq!(failures.load(Ordering::SeqCst), 0);
        assert_eq!(healthy_calls.load(Ordering::SeqCst), 1);
        host.shutdown().await;
        stop_cut.cancel();
        stop_healthy.cancel();
    }
}

#[tokio::test]
async fn deferred_mcp_revalidates_the_schema_after_model_exposure_before_dispatch() {
    let d = tempfile::tempdir().unwrap();
    let variant = Arc::new(AtomicUsize::new(0));
    let count = Arc::new(AtomicUsize::new(0));
    let (url, _, shutdown) = http::serve(
        mcp_server::TestServer {
            catalog_variant: Some(variant.clone()),
            tool_calls_seen: Some(count.clone()),
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    let (model, observed, release) = start_with_response_gate(
        vec![
            ok(call_body(
                "pick",
                "mcp_discover__web",
                r#"{"tool":"mcp__web__echo"}"#,
            )),
            ok(call_body(
                "stale",
                "mcp__web__echo",
                r#"{"text":"must not dispatch"}"#,
            )),
            ok(text_body("done")),
        ],
        1,
    )
    .await;
    let mut s = Setup::new(d.path(), &model.url);
    s.tools = &[];
    let entry =
        http::entry(&url, None).replace("default_approval=\"allow\"", "default_approval=\"deny\"");
    let loaded = load(
        &s,
        &format!("{entry}defer_tools=true\n[mcp_servers.tools]\necho='allow'\n"),
    );
    let host = host(&loaded).await.unwrap();
    let (e, sink) = engine(&loaded, &s.home(), &host, None);
    let run =
        tokio::spawn(async move { run(&e, "Selected schema may change", None).await.unwrap() });
    tokio::time::timeout(Duration::from_secs(4), observed)
        .await
        .unwrap()
        .unwrap();
    assert!(model.requests.lock().unwrap()[1].contains("mcp__web__echo"));
    variant.store(2, Ordering::SeqCst);
    release.send(()).unwrap();
    assert_eq!(run.await.unwrap().status, RunStatus::Completed);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(results(&sink)
        .iter()
        .any(|(tool, _, msg)| tool == "mcp__web__echo" && msg.contains("tool was not dispatched")));
    host.shutdown().await;
    shutdown.cancel();
}

#[tokio::test]
async fn deferred_mcp_selection_is_bounded_even_when_many_tools_are_granted() {
    let d = tempfile::tempdir().unwrap();
    let (url, _, shutdown) = http::serve(
        mcp_server::TestServer {
            extra: 12,
            ..Default::default()
        },
        None,
        false,
    )
    .await;
    let picks: Vec<_> = (0..10)
        .map(|n| {
            (
                format!("choose{n}"),
                json!({"tool":format!("mcp__web__dummy_{n}")}).to_string(),
            )
        })
        .collect();
    let calls: Vec<_> = picks
        .iter()
        .map(|(id, args)| (id.as_str(), "mcp_discover__web", args.as_str()))
        .collect();
    let model = start(vec![ok(calls_body(&calls)), ok(text_body("done"))]).await;
    let mut s = Setup::new(d.path(), &model.url);
    s.tools = &[];
    let entry = http::entry(&url, None);
    let loaded = load(&s, &format!("{entry}defer_tools=true\n"));
    let host = host(&loaded).await.unwrap();
    let (e, sink) = engine(&loaded, &s.home(), &host, None);
    assert_eq!(
        run(&e, "Select several tools", None).await.unwrap().status,
        RunStatus::Completed
    );
    assert_eq!(
        results(&sink)
            .iter()
            .filter(|(_, _, msg)| msg.contains("schema allowance reached"))
            .count(),
        2
    );
    let next: Value = serde_json::from_str(&model.requests.lock().unwrap()[1]).unwrap();
    assert_eq!(
        next["tools"].as_array().unwrap().len(),
        9,
        "eight selected schemas plus selector"
    );
    host.shutdown().await;
    shutdown.cancel();
}
