//! Coding tools: bounded `edit_file`, `search_files` and `read_file` windows.
//! Cover the engine loop with a scripted provider and exercise read boundaries
//! directly through the built-in tool registry.
mod common;

use common::*;
use serde_json::{json, Value};
use soulsteads_harness::events::Event;
use soulsteads_harness::tools::{Tool, ToolRegistry, Workspace};
use soulsteads_harness::{Engine, RunOutcome, RunRequest, RunStatus};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

async fn run(e: &Engine, task: &str) -> RunOutcome {
    e.run(
        RunRequest {
            task: task.into(),
            session_id: None,
            ack_interrupted: vec![],
            allow_instruction_change: false,
            allow_grants_change: false,
        },
        CancellationToken::new(),
    )
    .await
    .unwrap()
}

/// (status, output) of every tool result, in order.
fn results(sink: &soulsteads_harness::events::VecSink) -> Vec<(String, String)> {
    sink.events()
        .into_iter()
        .filter_map(|e| match e.event {
            Event::ToolResult { status, output, .. } => Some((status, output)),
            _ => None,
        })
        .collect()
}

const ALL: &[&str] = &[
    "read_file",
    "write_file",
    "list_dir",
    "edit_file",
    "search_files",
];

#[tokio::test]
async fn cargo_diagnostics_cancellation_after_attempt_stops_before_execution() {
    use soulsteads_harness::events::{Envelope, EventSink};
    use soulsteads_harness::journal::{Record, SessionStore};
    use std::time::Duration;

    struct CancelOnAttempt(CancellationToken);
    impl EventSink for CancelOnAttempt {
        fn emit(&self, event: &Envelope) {
            if matches!(&event.event, Event::ToolAttempt { name, arguments, .. }
                if name == "read_file" && arguments["cargo_diagnostics"] == true)
            {
                self.0.cancel();
            }
        }
    }

    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(calls_body(&[(
        "cargo",
        "read_file",
        r#"{"path":"cargo.jsonl","cargo_diagnostics":true}"#,
    )]))])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["read_file"];
    let ws = s.workspace();
    std::fs::write(ws.join("lib.rs"), "fn main() {}\n").unwrap();
    std::fs::write(
        ws.join("cargo.jsonl"),
        r#"{"reason":"compiler-message","message":{"spans":[{"file_name":"lib.rs","line_start":1,"column_start":1,"is_primary":true}]}}"#,
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let sink = Arc::new(CancelOnAttempt(cancel.clone()));
    let e = soulsteads_harness::build_engine(&s.loaded(), &s.home(), sink).unwrap();
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        e.run(
            RunRequest {
                task: "Find Cargo locations.".into(),
                session_id: None,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            cancel,
        ),
    )
    .await
    .expect("cancelled turn did not exit")
    .unwrap();
    assert_eq!(out.status, RunStatus::Cancelled);
    assert_eq!(out.tool_calls, 1);
    let store = SessionStore::new(&s.home(), "tester");
    let records = store.records(&out.session_id).unwrap();
    let attempts: Vec<_> = records
        .iter()
        .filter_map(|record| match record {
            Record::ToolAttempt {
                attempt_id, name, ..
            } if name == "read_file" => Some(attempt_id),
            _ => None,
        })
        .collect();
    let results: Vec<_> = records
        .iter()
        .filter_map(|record| match record {
            Record::ToolResult {
                attempt_id,
                status,
                content,
                truncated,
                ..
            } => Some((attempt_id, status.as_str(), content.as_str(), *truncated)),
            _ => None,
        })
        .collect();
    assert_eq!(attempts.len(), 1);
    assert_eq!(
        results,
        [(
            attempts[0],
            "cancelled",
            "cancelled before execution; the tool did not run",
            false
        )]
    );
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn read_file_window_follows_search_beyond_the_legacy_prefix() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "search_files",
            r#"{"pattern":"hit_marker"}"#,
        )])),
        ok(calls_body(&[(
            "c2",
            "read_file",
            r#"{"path":"source.rs","start_line":201,"end_line":203}"#,
        )])),
        ok(calls_body(&[(
            "c3",
            "read_file",
            r#"{"path":"source.rs"}"#,
        )])),
        ok(calls_body(&[(
            "c4",
            "read_file",
            r#"{"path":"source.rs","start_line":1}"#,
        )])),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["search_files", "read_file"];
    s.limits = "tool_output_max_bytes = 128";
    let prefix = "// padding\n".repeat(200);
    std::fs::write(
        s.workspace().join("source.rs"),
        format!("{prefix}fn example() {{\n\tlet hit_marker = 1;  \n}}\n// after\n"),
    )
    .unwrap();
    let (e, sink) = s.engine();
    assert_eq!(
        run(&e, "find and read source").await.status,
        RunStatus::Completed
    );
    let r = results(&sink);
    assert_eq!(r.len(), 4, "{r:?}");
    assert_eq!(r[0].0, "ok");
    assert!(r[0].1.contains("source.rs:202:"), "{r:?}");
    assert_eq!(
        r[2],
        (
            "ok".into(),
            format!("{}\n[output truncated at 128 bytes]", &prefix[..128]),
        )
    );
    assert_eq!(
        r[1],
        (
            "ok".into(),
            "[range complete]\n201: fn example() {\n202: \tlet hit_marker = 1;  \n203: }".into(),
        )
    );
    assert_eq!(r[3].0, "ok");
    assert!(r[3]
        .1
        .starts_with("[selected byte limit reached]\n1: // padding\n"));
    assert!(r[3].1.ends_with("\n[output truncated at 128 bytes]"));

    let request: Value = serde_json::from_str(&srv.requests.lock().unwrap()[0]).unwrap();
    let read = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == "read_file")
        .unwrap();
    let parameters = &read["function"]["parameters"];
    assert_eq!(parameters["required"], json!(["path"]));
    for name in ["start_line", "end_line"] {
        let bound = &parameters["properties"][name];
        assert_eq!(bound["type"], "integer");
        assert_eq!(bound["minimum"], 1);
        assert_eq!(bound["maximum"], u64::MAX);
    }
}

fn read_file_tool(root: &Path, max_read: usize) -> Arc<dyn Tool> {
    let workspace = Arc::new(Workspace::new(root, max_read, 1024).unwrap());
    ToolRegistry::with_file_tools(workspace)
        .get("read_file")
        .unwrap()
}

async fn read_file(tool: &dyn Tool, args: Value) -> Result<String, String> {
    tool.call(&args, &CancellationToken::new())
        .await
        .map(|output| output.text)
        .map_err(|err| format!("{err:?}"))
}

#[tokio::test]
async fn read_file_window_rejects_malformed_bounds() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("source"), "one\ntwo\n").unwrap();
    let tool = read_file_tool(d.path(), 1024);
    let cases = [
        (json!({"start_line": 0}), "start_line"),
        (json!({"end_line": -1}), "end_line"),
        (json!({"start_line": "1"}), "start_line"),
        (json!({"end_line": null}), "end_line"),
        (json!({"start_line": true}), "start_line"),
        (json!({"end_line": 1.5}), "end_line"),
        (json!({"start_line": 1.0}), "start_line"),
        (
            serde_json::from_str(r#"{"end_line":18446744073709551616}"#).unwrap(),
            "end_line",
        ),
        (json!({"start_line": u64::MAX, "end_line": 1}), "precedes"),
        (json!({"end_line": 201}), "exceeds 200 lines"),
        (json!({"end_line": u64::MAX}), "exceeds 200 lines"),
    ];
    for (mut args, error) in cases {
        args["path"] = json!("source");
        let err = read_file(tool.as_ref(), args.clone()).await.unwrap_err();
        assert!(
            err.starts_with("Failed(") && err.contains(error),
            "{args}: {err}"
        );
    }
}

#[tokio::test]
async fn read_file_window_preserves_lines_and_distinguishes_eof() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("source"),
        "first\r\n\t second  \r\n\r\nlast\r",
    )
    .unwrap();
    std::fs::write(d.path().join("empty"), "").unwrap();
    std::fs::write(d.path().join("many"), "x\n".repeat(202)).unwrap();
    let tool = read_file_tool(d.path(), 2048);
    let cases = [
        (
            json!({"path": "source", "end_line": 2}),
            "[range complete]\n1: first\n2: \t second  ",
        ),
        (
            json!({"path": "source", "start_line": 2}),
            "[end of file]\n2: \t second  \n3: \n4: last\r",
        ),
        (
            json!({"path": "source", "start_line": 5}),
            "[end of file: no lines in range]",
        ),
        (
            json!({"path": "source", "start_line": u64::MAX}),
            "[end of file: no lines in range]",
        ),
        (
            json!({"path": "empty", "end_line": 1}),
            "[end of file: no lines in range]",
        ),
    ];
    for (args, expected) in cases {
        assert_eq!(read_file(tool.as_ref(), args).await.unwrap(), expected);
    }

    let expected = (2..=201).fold("[range complete]".to_owned(), |mut text, number| {
        text.push_str(&format!("\n{number}: x"));
        text
    });
    assert_eq!(
        read_file(
            tool.as_ref(),
            json!({"path": "many", "start_line": 2, "end_line": 201})
        )
        .await
        .unwrap(),
        expected
    );
    assert_eq!(
        read_file(tool.as_ref(), json!({"path": "many", "start_line": 2}))
            .await
            .unwrap(),
        expected.replacen(
            "[range complete]",
            "[page complete; next_start_line=202]",
            1
        )
    );
}

#[tokio::test]
async fn read_file_pages_with_a_cursor_inside_the_output_budget() {
    let d = tempfile::tempdir().unwrap();
    let source = (1..=40)
        .map(|n| format!("source {n:02} {}\n", "é".repeat(20)))
        .collect::<String>();
    std::fs::write(d.path().join("source"), source).unwrap();
    let tool = read_file_tool(d.path(), 512);
    let page = read_file(tool.as_ref(), json!({"path": "source"}))
        .await
        .unwrap();
    assert!(page.len() <= 512);
    let (header, lines) = page.split_once('\n').unwrap();
    let next: u64 = header
        .split_once("next_start_line=")
        .unwrap()
        .1
        .trim_end_matches(']')
        .parse()
        .unwrap();
    assert_eq!(lines.lines().count() as u64 + 1, next);
    assert!(lines
        .lines()
        .last()
        .unwrap()
        .starts_with(&format!("{}: ", next - 1)));
    let second = read_file(tool.as_ref(), json!({"path": "source", "start_line": next}))
        .await
        .unwrap();
    assert!(second.len() <= 512);
    assert!(second
        .lines()
        .nth(1)
        .unwrap()
        .starts_with(&format!("{next}: ")));

    std::fs::write(
        d.path().join("long"),
        format!("{}\nnext\n", "a".repeat(600)),
    )
    .unwrap();
    let large = read_file(tool.as_ref(), json!({"path": "long", "start_line": 1}))
        .await
        .unwrap();
    assert!(large.contains("line 1 exceeds"));
    assert!(
        !large.contains("next_start_line=1"),
        "do not offer a cursor that cannot advance"
    );
    assert!(large.len() <= 512);
}

#[tokio::test]
async fn read_file_window_enforces_selected_raw_bytes() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("source"), "ignored!\n  abc \r\nz").unwrap();
    std::fs::write(d.path().join("final"), "12345678").unwrap();
    let tool = read_file_tool(d.path(), 8);
    let cases = [
        (
            json!({"path": "source", "end_line": 1}),
            "[selected byte limit reached]",
        ),
        (
            json!({"path": "source", "start_line": 2, "end_line": 2}),
            "[range complete]\n2:   abc ",
        ),
        (
            json!({"path": "source", "start_line": 2, "end_line": 3}),
            "[selected byte limit reached]\n2:   abc ",
        ),
        (
            json!({"path": "final", "end_line": 1}),
            "[end of file]\n1: 12345678",
        ),
    ];
    for (args, expected) in cases {
        assert_eq!(read_file(tool.as_ref(), args).await.unwrap(), expected);
    }
}

#[tokio::test]
async fn read_file_window_distinguishes_scan_boundary_from_eof() {
    const CAP: u64 = 8 * 1024 * 1024;
    let d = tempfile::tempdir().unwrap();
    let mut file = std::fs::File::create(d.path().join("source")).unwrap();
    let tail = b"\nready\n";
    file.seek(SeekFrom::Start(CAP - tail.len() as u64)).unwrap();
    file.write_all(tail).unwrap();
    let tool = read_file_tool(d.path(), 1024);
    let exact = json!({"path": "source", "start_line": 2, "end_line": 2});
    let wider = json!({"path": "source", "start_line": 2, "end_line": 3});
    assert_eq!(
        read_file(tool.as_ref(), exact.clone()).await.unwrap(),
        "[range complete]\n2: ready"
    );
    assert_eq!(
        read_file(tool.as_ref(), wider.clone()).await.unwrap(),
        "[end of file]\n2: ready"
    );
    file.write_all(b"next\n").unwrap();
    assert_eq!(
        read_file(tool.as_ref(), wider).await.unwrap(),
        "[scan limit reached; try byte_offset=8388608]\n2: ready"
    );

    // With no LF in the selected line, the byte after the cap decides whether
    // the buffered content forms a final line or an incomplete excerpt.
    file.set_len(CAP).unwrap();
    file.seek(SeekFrom::Start(CAP - 1)).unwrap();
    file.write_all(b"!").unwrap();
    assert_eq!(
        read_file(tool.as_ref(), exact.clone()).await.unwrap(),
        "[end of file]\n2: ready!"
    );
    file.write_all(b"\n").unwrap();
    assert_eq!(
        read_file(tool.as_ref(), exact).await.unwrap(),
        "[scan limit reached; try byte_offset=8388602]"
    );
}

#[tokio::test]
async fn read_file_can_recover_beyond_the_line_scan_cap_and_inside_an_overlong_line() {
    const CAP: u64 = 8 * 1024 * 1024;
    let d = tempfile::tempdir().unwrap();
    let mut f = std::fs::File::create(d.path().join("source")).unwrap();
    f.seek(SeekFrom::Start(CAP)).unwrap();
    f.write_all(b"end of long line\nrequested line\n").unwrap();
    let tool = read_file_tool(d.path(), 512);
    let line = read_file(tool.as_ref(), json!({"path":"source","start_line":2}))
        .await
        .unwrap();
    assert!(line.contains(&format!("byte_offset={CAP}")), "{line}");
    let large = read_file(tool.as_ref(), json!({"path":"source","start_line":1}))
        .await
        .unwrap();
    assert!(large.contains("byte_offset=0"), "{large}");
    let recovered = read_file(tool.as_ref(), json!({"path":"source","byte_offset":CAP}))
        .await
        .unwrap();
    assert!(
        recovered.ends_with("end of long line\nrequested line\n"),
        "{recovered}"
    );
    assert!(recovered.len() <= 512);
    let first = read_file(tool.as_ref(), json!({"path":"source","byte_offset":0}))
        .await
        .unwrap();
    assert!(first.len() <= 512);
    let (header, data) = first.split_once('\n').unwrap();
    let next: u64 = header
        .split_once("next_byte_offset=")
        .unwrap()
        .1
        .trim_end_matches(']')
        .parse()
        .unwrap();
    assert!(next > 0);
    assert_eq!(next, data.len() as u64);
    assert!(read_file(
        tool.as_ref(),
        json!({"path":"source","byte_offset":CAP,"start_line":2})
    )
    .await
    .is_err());
}

#[tokio::test]
async fn read_file_window_preserves_path_refusals() {
    let d = tempfile::tempdir().unwrap();
    let workspace = d.path().join("ws");
    let directory = workspace.join("dir");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("source"), "one\n").unwrap();
    std::os::unix::fs::symlink(directory.join("source"), workspace.join("link")).unwrap();
    std::os::unix::fs::symlink(&directory, workspace.join("alias")).unwrap();
    assert!(std::process::Command::new("mkfifo")
        .arg(workspace.join("fifo"))
        .status()
        .unwrap()
        .success());
    let tool = read_file_tool(&workspace, 1024);
    let outside = d.path().join("outside");
    std::fs::write(&outside, "outside\n").unwrap();
    for path in [
        "../outside",
        outside.to_str().unwrap(),
        "link",
        "alias/source",
        ".",
        "dir",
        "fifo",
    ] {
        let legacy = read_file(tool.as_ref(), json!({"path": path}))
            .await
            .unwrap_err();
        let window = read_file(tool.as_ref(), json!({"path": path, "start_line": 1}))
            .await
            .unwrap_err();
        assert_eq!(window, legacy, "{path}");
    }
}

#[tokio::test]
async fn edit_file_replaces_a_unique_occurrence_and_reports_the_change() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "edit_file",
            r#"{"path":"src/lib.rs","old_string":"a - b","new_string":"a + b"}"#,
        )])),
        ok(text_body("fixed")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = ALL;
    let ws = s.workspace();
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n",
    )
    .unwrap();
    let (e, sink) = s.engine();
    let o = run(&e, "fix add").await;
    assert_eq!(o.status, RunStatus::Completed);
    assert_eq!(
        std::fs::read_to_string(ws.join("src/lib.rs")).unwrap(),
        "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n"
    );
    let r = results(&sink);
    assert_eq!(r[0].0, "ok", "{r:?}");
    assert!(r[0].1.contains("1 occurrence"), "{r:?}");
    assert!(r[0].1.contains("line 2"), "{r:?}");
}

#[tokio::test]
async fn edit_file_refuses_ambiguous_or_missing_matches_without_writing() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            (
                "c1",
                "edit_file",
                r#"{"path":"a.txt","old_string":"x","new_string":"y"}"#,
            ),
            (
                "c2",
                "edit_file",
                r#"{"path":"a.txt","old_string":"zzz","new_string":"y"}"#,
            ),
            (
                "c3",
                "edit_file",
                r#"{"path":"a.txt","old_string":"","new_string":"y"}"#,
            ),
            (
                "c4",
                "edit_file",
                r#"{"path":"a.txt","old_string":"x","new_string":"y","replace_all":true}"#,
            ),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = ALL;
    let ws = s.workspace();
    std::fs::write(ws.join("a.txt"), "x x x\n").unwrap();
    let (e, sink) = s.engine();
    run(&e, "edit").await;
    let r = results(&sink);
    assert_eq!(r[0].0, "error", "{r:?}");
    assert!(r[0].1.contains("3 occurrences"), "{r:?}");
    assert_eq!(r[1].0, "error", "{r:?}");
    assert!(r[1].1.contains("not found"), "{r:?}");
    assert_eq!(r[2].0, "error", "{r:?}");
    assert_eq!(r[3].0, "ok", "{r:?}");
    assert!(r[3].1.contains("3 occurrences"), "{r:?}");
    assert_eq!(
        std::fs::read_to_string(ws.join("a.txt")).unwrap(),
        "y y y\n"
    );
}

#[tokio::test]
async fn edit_file_refuses_symlinks_traversal_and_oversize_results() {
    let d = tempfile::tempdir().unwrap();
    let outside = d.path().join("outside.txt");
    std::fs::write(&outside, "secret x\n").unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            (
                "c1",
                "edit_file",
                r#"{"path":"link.txt","old_string":"x","new_string":"y"}"#,
            ),
            (
                "c2",
                "edit_file",
                r#"{"path":"../outside.txt","old_string":"x","new_string":"y"}"#,
            ),
            (
                "c3",
                "edit_file",
                r#"{"path":"big.txt","old_string":"x","new_string":"yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy","replace_all":true}"#,
            ),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = ALL;
    s.limits = "max_write_bytes = 64";
    let ws = s.workspace();
    std::os::unix::fs::symlink(&outside, ws.join("link.txt")).unwrap();
    std::fs::write(ws.join("big.txt"), "x x x x x x\n").unwrap();
    let (e, sink) = s.engine();
    run(&e, "edit").await;
    let r = results(&sink);
    assert_eq!(r[0].0, "denied", "{r:?}");
    assert_eq!(r[1].0, "denied", "{r:?}");
    assert_eq!(r[2].0, "denied", "{r:?}");
    assert!(r[2].1.contains("write limit"), "{r:?}");
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret x\n");
    assert_eq!(
        std::fs::read_to_string(ws.join("big.txt")).unwrap(),
        "x x x x x x\n"
    );
}

#[tokio::test]
async fn search_files_finds_literal_matches_with_line_numbers_and_skips_symlinks() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[
            ("c1", "search_files", r#"{"pattern":"fn parse_port"}"#),
            (
                "c2",
                "search_files",
                r#"{"pattern":"TODO","path":"src","ignore_case":true}"#,
            ),
            (
                "c3",
                "search_files",
                r#"{"pattern":"nothing-matches-this"}"#,
            ),
        ])),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = ALL;
    let ws = s.workspace();
    std::fs::create_dir_all(ws.join("src/net")).unwrap();
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    std::fs::write(
        ws.join("src/net/port.rs"),
        "// helper\npub fn parse_port(s: &str) -> u16 {\n    // todo: validate\n    0\n}\n",
    )
    .unwrap();
    std::fs::write(ws.join("src/main.rs"), "fn main() {} // TODO wire\n").unwrap();
    std::fs::write(ws.join(".git/config"), "fn parse_port hidden\n").unwrap();
    let outside = d.path().join("elsewhere");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("x.rs"), "fn parse_port outside\n").unwrap();
    std::os::unix::fs::symlink(&outside, ws.join("linked")).unwrap();
    let (e, sink) = s.engine();
    run(&e, "search").await;
    let r = results(&sink);
    assert_eq!(r[0].0, "ok", "{r:?}");
    assert!(r[0].1.contains("src/net/port.rs:2:"), "{r:?}");
    assert!(!r[0].1.contains("outside"), "symlink followed: {r:?}");
    assert!(!r[0].1.contains(".git"), "hidden dir searched: {r:?}");
    assert!(r[1].1.contains("src/main.rs:1:"), "{r:?}");
    assert!(r[1].1.contains("src/net/port.rs:3:"), "{r:?}");
    assert_eq!(r[2].0, "ok", "{r:?}");
    assert!(r[2].1.contains("no matches"), "{r:?}");
}

#[tokio::test]
async fn new_coding_tools_are_not_offered_unless_granted() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "edit_file",
            r#"{"path":"a.txt","old_string":"a","new_string":"b"}"#,
        )])),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url); // default trio only
    let ws = s.workspace();
    std::fs::write(ws.join("a.txt"), "a\n").unwrap();
    let (e, sink) = s.engine();
    run(&e, "edit").await;
    let req = srv.requests.lock().unwrap()[0].clone();
    assert!(!req.contains("edit_file"), "offered without grant: {req}");
    assert!(
        !req.contains("search_files"),
        "offered without grant: {req}"
    );
    assert_eq!(results(&sink)[0].0, "denied");
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "a\n");
}
