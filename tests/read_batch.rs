//! Engine-level evidence for the native read-only search and source-window tool.
mod common;

use common::*;
use serde_json::{json, Value};
use soulsteads_harness::events::Event;
use soulsteads_harness::{Engine, RunOutcome, RunRequest, RunStatus};
use tokio_util::sync::CancellationToken;

const TOOLS: &[&str] = &["search_files", "read_file", "read_batch"];

fn request(session_id: Option<String>) -> RunRequest {
    RunRequest {
        task: "Find the marker and cite its numbered source.".into(),
        session_id,
        ack_interrupted: vec![],
        allow_instruction_change: false,
        allow_grants_change: false,
    }
}

async fn run(engine: &Engine) -> RunOutcome {
    engine
        .run(request(None), CancellationToken::new())
        .await
        .unwrap()
}

#[tokio::test]
async fn one_batch_finds_and_cites_a_hit_beyond_the_read_prefix() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "batch-1",
            "read_batch",
            r#"{"pattern":"hit_marker","path":"."}"#,
        )])),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &TOOLS[..2];
    s.limits = "tool_output_max_bytes = 1024";
    let source = format!(
        "{}fn example() {{\n\tlet hit_marker = 1;  \n}}\n",
        "// no match in this prefix\n".repeat(200)
    );
    std::fs::write(s.workspace().join("source.rs"), source).unwrap();
    let (mut engine, sink) = s.engine();
    // Isolate real dispatch from the configuration schema so baseline RED
    // reaches Engine and its actual workspace registry.
    engine.policy.granted_tools.insert("read_batch".into());
    let out = run(&engine).await;
    assert_eq!(out.status, RunStatus::Completed);
    assert_eq!(out.tool_calls, 3, "outer call + search + read window");
    let results: Vec<_> = sink
        .events()
        .into_iter()
        .filter_map(|event| match event.event {
            Event::ToolResult {
                name,
                status,
                output,
                ..
            } => Some((name, status, output)),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!((&*results[0].0, &*results[0].1), ("read_batch", "ok"));
    let body: Value = serde_json::from_str(&results[0].2).unwrap();
    assert_eq!(body["rows"].as_array().unwrap().len(), 1);
    let row = &body["rows"][0];
    assert_eq!(row["path"], "source.rs");
    assert_eq!(row["hit_line"], 202);
    assert_eq!(row["start_line"], 201);
    assert_eq!(row["end_line"], 203);
    assert_eq!(
        row["excerpt"],
        "201: fn example() {\n202: \tlet hit_marker = 1;  \n203: }"
    );
    assert_eq!(body["incomplete"], false);
    let calls = srv.requests.lock().unwrap();
    assert_eq!(calls.len(), 2);
    let followup: Value = serde_json::from_str(&calls[1]).unwrap();
    let tools: Vec<_> = followup["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["content"], json!(results[0].2));
}

fn batch_calls(args: &[Value]) -> Step {
    let requests: Vec<_> = args
        .iter()
        .enumerate()
        .map(|(i, args)| (format!("b{i}"), "read_batch", args.to_string()))
        .collect();
    ok(calls_body(
        &requests
            .iter()
            .map(|(id, name, args)| (id.as_str(), *name, args.as_str()))
            .collect::<Vec<_>>(),
    ))
}

fn observed_results(sink: &soulsteads_harness::events::VecSink) -> Vec<(String, String)> {
    sink.events()
        .into_iter()
        .filter_map(|event| match event.event {
            Event::ToolResult { status, output, .. } => Some((status, output)),
            _ => None,
        })
        .collect()
}

fn batch_args() -> Value {
    json!({"pattern":"needle","path":"."})
}

#[tokio::test]
async fn requires_outer_grant_and_both_unconditional_constituent_grants() {
    for (tools, approval, reason) in [
        (&TOOLS[..2], "", "read_batch` is not granted"),
        (
            &["read_batch", "read_file"][..],
            "",
            "search_files` is not granted",
        ),
        (
            &["read_batch", "search_files"][..],
            "",
            "read_file` is not granted",
        ),
        (
            TOOLS,
            r#"approval = { search_files = "ask" }"#,
            "search_files approval mode allow",
        ),
        (
            TOOLS,
            r#"approval = { read_file = "deny" }"#,
            "read_file approval mode allow",
        ),
        (
            TOOLS,
            r#"approval = { read_batch = "deny" }"#,
            "read_batch` is set to `deny`",
        ),
    ] {
        let d = tempfile::tempdir().unwrap();
        let srv = start(vec![batch_calls(&[batch_args()]), ok(text_body("done"))]).await;
        let mut s = Setup::new(d.path(), &srv.url);
        s.tools = tools;
        s.grants_extra = approval;
        std::fs::write(s.workspace().join("source"), "needle").unwrap();
        let (e, sink) = s.engine();
        assert_eq!(run(&e).await.tool_calls, 1);
        let results = observed_results(&sink);
        assert_eq!(results[0].0, "denied");
        assert!(results[0].1.contains(reason), "{results:?}");
        assert!(!sink
            .events()
            .iter()
            .any(|event| matches!(event.event, Event::ToolAttempt { .. })));
        let first: Value = serde_json::from_str(&srv.requests.lock().unwrap()[0]).unwrap();
        assert_eq!(
            first["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == "read_batch"),
            tools.contains(&"read_batch")
        );
    }
}

#[tokio::test]
async fn rejects_invalid_inputs_and_keeps_paths_workspace_confined() {
    use std::os::unix::fs::symlink;
    let d = tempfile::tempdir().unwrap();
    let outside = d.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("secret"), "needle outside").unwrap();
    let srv = start(vec![
        batch_calls(&[
            json!({"path":"."}),
            json!({"pattern":"ü".repeat(129),"path":"."}),
            json!({"pattern":"needle","path":".","script":"unexpected"}),
            json!({"pattern":"needle","path":".","max_hits":5}),
            json!({"pattern":"needle","path":outside.join("secret")}),
            json!({"pattern":"needle","path":"../outside"}),
            json!({"pattern":"needle","path":"link"}),
            batch_args(),
        ]),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = TOOLS;
    symlink(&outside, s.workspace().join("link")).unwrap();
    std::fs::hard_link(outside.join("secret"), s.workspace().join("hard")).unwrap();
    std::fs::write(s.workspace().join("source:name"), "前\nneedle local\n後\n").unwrap();
    let (e, sink) = s.engine();
    let out = run(&e).await;
    assert_eq!(out.status, RunStatus::Completed);
    assert_eq!(
        out.tool_calls, 11,
        "invalid inputs never dispatch and only the valid scan returns a window"
    );
    let results = observed_results(&sink);
    assert_eq!(results.len(), 8);
    for (status, _) in &results[..4] {
        assert_eq!(status, "error");
    }
    for (status, output) in &results[4..7] {
        assert_eq!(status, "denied", "{output}");
    }
    let body: Value = serde_json::from_str(&results[7].1).unwrap();
    assert_eq!(body["rows"][0]["path"], "source:name");
    assert_eq!(body["rows"][0]["excerpt"], "1: 前\n2: needle local\n3: 後");
    assert_eq!(body["skipped_entries"], 2);
    assert_eq!(body["incomplete"], true);
    assert!(results
        .iter()
        .all(|(_, output)| !output.contains("needle outside")));
}

#[tokio::test]
async fn does_not_admit_an_overlapping_control_home() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(Vec::new()).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = TOOLS;
    let loaded = s.loaded();
    let error = soulsteads_harness::build_engine(
        &loaded,
        &s.workspace().join("control"),
        std::sync::Arc::new(soulsteads_harness::events::NullSink),
    )
    .err()
    .expect("control state overlaps the workspace");
    assert!(error.to_string().contains("disjoint"));
    assert!(srv.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn work_hit_excerpt_and_utf8_output_limits_are_explicit() {
    let d = tempfile::tempdir().unwrap();
    let args = [
        json!({"pattern":"needle","path":"hits","max_hits":1}),
        json!({"pattern":"needle","path":"huge"}),
        json!({"pattern":"needle","path":"output","max_hits":4}),
        json!({"pattern":"needle","path":"crowded"}),
        json!({"pattern":"needle","path":"many"}),
    ];
    let srv = start(vec![batch_calls(&args), ok(text_body("done"))]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = TOOLS;
    s.limits = "tool_output_max_bytes = 360";
    let ws = s.workspace();
    let hits = ws.join("hits");
    std::fs::create_dir(&hits).unwrap();
    std::fs::write(hits.join("a"), "🍊 needle\n🍋 needle\n").unwrap();
    std::fs::write(ws.join("huge"), format!("needle {}\n", "🍎".repeat(350))).unwrap();
    std::fs::write(
        ws.join("output"),
        format!("needle {}\n", "🍊".repeat(27)).repeat(4),
    )
    .unwrap();
    std::fs::create_dir(ws.join("crowded")).unwrap();
    for i in 0..513 {
        std::fs::create_dir(ws.join("crowded").join(format!("d{i}"))).unwrap();
    }
    std::fs::create_dir(ws.join("many")).unwrap();
    for i in 0..33 {
        std::fs::write(
            ws.join("many").join(format!("{i:02}")),
            if i == 32 { "needle" } else { "no match" },
        )
        .unwrap();
    }
    let (e, sink) = s.engine();
    assert_eq!(run(&e).await.status, RunStatus::Completed);
    let results = observed_results(&sink);
    let parsed: Vec<Value> = results
        .iter()
        .map(|(status, text)| {
            assert_eq!(status, "ok");
            assert!(text.len() <= 360);
            serde_json::from_str(text).unwrap()
        })
        .collect();
    assert_eq!(parsed[0]["stop"], "hit_limit");
    assert_eq!(parsed[0]["omitted_windows"], 1);
    assert_eq!(
        parsed[0]["rows"][0]["excerpt"],
        "1: 🍊 needle\n2: 🍋 needle"
    );
    assert_eq!(parsed[1]["rows"][0]["status"], "excerpt_limit");
    assert_eq!(parsed[1]["rows"][0]["excerpt"], Value::Null);
    assert_eq!(parsed[2]["stop"], "output_limit");
    assert_eq!(parsed[2]["incomplete"], true);
    for row in &parsed[3..] {
        assert_eq!(row["rows"], json!([]));
        assert_eq!(row["stop"], "search_limit");
    }
}

#[tokio::test]
async fn batch_counts_search_and_windows_against_local_and_shared_limits() {
    for (limit, shared, reason, used) in [
        (1, false, "max_tool_calls", 1),
        (2, false, "max_tool_calls", 2),
        (64, true, "shared_tool_limit", 2),
    ] {
        let d = tempfile::tempdir().unwrap();
        let srv = start(vec![batch_calls(&[batch_args()]), ok(text_body("done"))]).await;
        let mut s = Setup::new(d.path(), &srv.url);
        s.tools = TOOLS;
        let limits = format!("max_tool_calls = {limit}");
        s.limits = &limits;
        let children = d.path().join("children");
        std::fs::create_dir(&children).unwrap();
        let delegation = format!(
            r#"
[delegation]
enabled = true
children_root = "{}"
instructions = "Read fixture."
tools = ["read_file"]
max_requests = 4
max_tool_calls = 2
deadline_secs = 30
max_output_tokens = 1024
artifacts = ["result.txt"]
"#,
            children.display()
        );
        if shared {
            s.tools = &["search_files", "read_file", "read_batch", "delegate"];
            s.extra_toml = &delegation;
        }
        std::fs::write(s.workspace().join("source"), "needle source").unwrap();
        let (e, sink) = s.engine();
        let out = run(&e).await;
        assert_eq!(out.status, RunStatus::Completed);
        assert_eq!(out.tool_calls, used);
        let body: Value = serde_json::from_str(&observed_results(&sink)[0].1).unwrap();
        assert_eq!(body["stop"], reason);
        assert_eq!(body["rows"], json!([]));
        assert_eq!(body["incomplete"], true);
        if shared {
            let records = records(&s, &out.session_id);
            let charges: Vec<_> = records
                .iter()
                .filter(|r| r["kind"] == "delegation_charge" && r["resource"] == "tool")
                .collect();
            assert_eq!(charges.len(), 2);
            assert_eq!(charges[0]["ordinal"], 1);
            assert_eq!(charges[1]["ordinal"], 2);
        }
    }
}

fn records(s: &Setup, session_id: &str) -> Vec<Value> {
    let path = s.session_path(session_id);
    soulsteads_harness::journal::read_state(&s.home(), &path).unwrap();
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn fresh_engine_reopens_batch_as_one_ordinary_result_without_rereading() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        batch_calls(&[batch_args()]),
        ok(text_body("done")),
        ok(text_body("continued")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = TOOLS;
    let path = s.workspace().join("source");
    std::fs::write(&path, "needle original\n").unwrap();
    let (e, _) = s.engine();
    let first = run(&e).await;
    assert_eq!(first.tool_calls, 3);
    let before = records(&s, &first.session_id);
    let attempt = before
        .iter()
        .position(|r| r["kind"] == "tool_attempt")
        .unwrap();
    assert_eq!(before[attempt]["name"], "read_batch");
    assert_eq!(before[attempt]["effect"], "read_only");
    let result = &before[attempt + 1];
    assert_eq!(result["kind"], "tool_result");
    assert_eq!(before[attempt]["attempt_id"], result["attempt_id"]);
    assert!(result["content"]
        .as_str()
        .unwrap()
        .contains("needle original"));
    drop(e);
    std::fs::write(path, "needle changed\n").unwrap();
    let (reopened, sink) = s.engine();
    let continued = reopened
        .run(
            request(Some(first.session_id.clone())),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(continued.status, RunStatus::Completed);
    assert_eq!(continued.tool_calls, 0);
    assert!(observed_results(&sink).is_empty());
    let after = records(&s, &first.session_id);
    assert_eq!(
        after.iter().filter(|r| r["kind"] == "tool_attempt").count(),
        1
    );
    let calls = srv.requests.lock().unwrap();
    assert_eq!(calls.len(), 3);
    let resumed: Value = serde_json::from_str(&calls[2]).unwrap();
    let sent: Vec<_> = resumed["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["content"], result["content"]);
    assert!(!calls[2].contains("needle changed"));
}

#[tokio::test]
async fn cancellation_after_durable_attempt_stops_before_any_constituent_charge() {
    assert_batch_cancels(batch_args()).await;
}

#[tokio::test]
async fn cancellation_after_parallel_attempt_returns_no_source_windows() {
    assert_batch_cancels(json!({"windows":[
        {"path":"source","start_line":1,"end_line":1},
        {"path":"other","start_line":1,"end_line":1}
    ],"parallel":true}))
    .await;
}

async fn assert_batch_cancels(batch: Value) {
    use soulsteads_harness::events::{Envelope, EventSink};
    use std::sync::Arc;
    struct CancelOnAttempt(CancellationToken);
    impl EventSink for CancelOnAttempt {
        fn emit(&self, event: &Envelope) {
            if matches!(&event.event, Event::ToolAttempt { name, .. } if name == "read_batch") {
                self.0.cancel();
            }
        }
    }
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![batch_calls(&[batch])]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = TOOLS;
    std::fs::write(s.workspace().join("source"), "needle").unwrap();
    let cancel = CancellationToken::new();
    let sink = Arc::new(CancelOnAttempt(cancel.clone()));
    let e = soulsteads_harness::build_engine(&s.loaded(), &s.home(), sink).unwrap();
    let out = e.run(request(None), cancel).await.unwrap();
    assert_eq!(out.status, RunStatus::Cancelled);
    assert_eq!(out.tool_calls, 1);
    let journal = records(&s, &out.session_id);
    assert_eq!(
        journal
            .iter()
            .filter(|r| r["kind"] == "tool_attempt")
            .count(),
        1
    );
    let tool_result = journal.iter().find(|r| r["kind"] == "tool_result").unwrap();
    assert_eq!(tool_result["status"], "cancelled");
    assert!(!tool_result["content"].as_str().unwrap().contains("needle"));
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn rust_function_finds_exact_declaration_windows_without_literal_decoys() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        batch_calls(&[json!({"rust_function":"route","path":"src","max_hits":4})]),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = TOOLS;
    let ws = s.workspace();
    std::fs::create_dir(ws.join("src")).unwrap();
    let source = [
        "// fn route() {}",
        "/* comment",
        "   /* nested */",
        "   fn route() {}",
        "*/",
        "const TEXT: &str = r##\"",
        "fn route() {}",
        "\"##;",
        "const OTHER: &str = \"",
        "fn route() {}",
        "\";",
        "const QUOTE: char = '\"';",
        "pub(crate) async fn route<T>() {}",
        "fn route_more() {}",
        "trait Routing {",
        "    fn route(&self);",
        "}",
        "fn r#route() {}",
        "let route = 1;",
        "pub(/* ) fn route() {}",
        "*/ crate) fn other() {}",
        "fn route /* between tokens */ () {}",
        "const SPECIAL: char = '\\u{00_22}';",
        "fn lifetime<'a>(arg: &'a str) -> &'a str { arg }",
        "const PAIR: (char, char) = ('\\u{22}','\"');",
        "unsafe fn route() {}",
    ]
    .join("\n");
    std::fs::write(ws.join("src/a.rs"), source).unwrap();
    std::fs::write(ws.join("src/b.txt"), "fn route() {}\n").unwrap();
    let (engine, sink) = s.engine();
    let out = run(&engine).await;
    assert_eq!(out.tool_calls, 6, "{:?}", observed_results(&sink));
    let observed = observed_results(&sink);
    assert_eq!(observed[0].0, "ok");
    let result: Value = serde_json::from_str(&observed[0].1).unwrap();
    let rows = result["rows"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| r["hit_line"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [13, 16, 18, 26]
    );
    assert!(rows
        .iter()
        .all(|r| r["path"] == "src/a.rs" && r["status"] == "ok"));
    assert_eq!(result["incomplete"], false);
}

#[tokio::test]
async fn rust_function_checks_authority_bounds_and_path_before_scanning() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        batch_calls(&[
            json!({"rust_function":"probe","pattern":"probe","path":"."}),
            json!({"rust_function":"probe::part","path":"."}),
            json!({"rust_function":"probe","path":"../outside"}),
            json!({"rust_function":"probe","path":"."}),
        ]),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["search_files", "read_batch"];
    std::fs::write(s.workspace().join("source.rs"), "fn probe() {}\n").unwrap();
    let (engine, sink) = s.engine();
    let out = run(&engine).await;
    let seen = observed_results(&sink);
    assert_eq!(out.tool_calls, 4);
    assert_eq!(
        seen.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
        ["error", "error", "denied", "denied"]
    );
    assert!(seen[3].1.contains("read_file"), "{seen:?}");
    assert!(!seen.iter().any(|r| r.1.contains("fn probe()")));
}

#[tokio::test]
async fn rust_function_reports_hit_limit_and_charges_only_returned_windows() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        batch_calls(&[json!({"rust_function":"probe","path":"src","max_hits":1})]),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = TOOLS;
    let ws = s.workspace();
    std::fs::create_dir(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/a.rs"), "fn probe() {}\n").unwrap();
    std::fs::write(ws.join("src/b.rs"), "fn probe() {}\n").unwrap();
    let (engine, sink) = s.engine();
    assert_eq!(run(&engine).await.tool_calls, 3);
    let body: Value = serde_json::from_str(&observed_results(&sink)[0].1).unwrap();
    assert_eq!(body["stop"], "hit_limit");
    assert_eq!(body["incomplete"], true);
    assert_eq!(body["rows"].as_array().unwrap().len(), 1);
    assert_eq!(body["rows"][0]["path"], "src/a.rs");
}

#[tokio::test]
async fn rust_type_accepts_same_line_names_and_filters_non_declarations() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        batch_calls(&[json!({"rust_type":"Item","path":"src","max_hits":4})]),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = TOOLS;
    let ws = s.workspace();
    std::fs::create_dir(ws.join("src")).unwrap();
    let source = [
        "struct r# Item;",
        "type Itemized = u8;",
        "impl Item {}",
        "/* outer /* nested */",
        "type Item = bool;",
        "*/",
        "pub(in crate::api) struct Item(u8);",
        "enum Item /* body continues on the next line */",
        "{ Entry(T) }",
        "unsafe trait Item: Copy {}",
        "trait Container {",
        "    type r#Item: Copy;",
        "}",
        "struct",
        "Item;",
        "fn Item() {}",
    ]
    .join("\n");
    std::fs::write(ws.join("src/a.rs"), source).unwrap();
    std::fs::write(ws.join("src/notes.txt"), "struct Item;").unwrap();
    let (engine, sink) = s.engine();
    assert_eq!(run(&engine).await.tool_calls, 6);
    let seen = observed_results(&sink);
    assert_eq!(seen[0].0, "ok");
    let result: Value = serde_json::from_str(&seen[0].1).unwrap();
    let rows = result["rows"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row["hit_line"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [7, 8, 10, 12]
    );
    assert!(rows.iter().all(|row| row["path"] == "src/a.rs"));
    assert_eq!(result["incomplete"], false);
}

#[tokio::test]
async fn rust_value_finds_same_line_items_and_excludes_const_generics() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        batch_calls(&[json!({"rust_value":"Item","path":"src","max_hits":4})]),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = TOOLS;
    let src = s.workspace().join("src");
    std::fs::create_dir(&src).unwrap();
    let source = [
        "const fn Item() {}",
        "struct Generic<",
        "    const Item: usize,",
        ">;",
        "struct Defaulted<",
        "    const Item: usize = { let n = 1; n }",
        ">;",
        "type Alias<",
        "    const Item: usize = 1> = [u8; Item];",
        "/* block",
        "const Item: u8 = 0;",
        "*/",
        "const RAW: &str = r#\"",
        "static mut Item: u8 = 0;",
        "\"#;",
        "const QUOTED: &str = \"",
        "const Item: u8 = 0;",
        "\";",
        "const Itemized: u8 = 0;",
        "const r# Item: u8 = 0;",
        "const Item: &str = \";\"",
        ";",
        "const Item: u8 = 0 // ;",
        ";",
        "pub(in crate::api) const Item: ::core::option::Option<u8> = Some(1);",
        "trait HasItem {",
        "    const Item: fn() -> u8;",
        "}",
        "pub(crate) static mut r#Item: [u8; 2] = [0; 2];",
        "static Item: &str = r#\";\"#;",
        "const Item::Wrong = 0;",
    ]
    .join("\n");
    std::fs::write(src.join("a.rs"), source).unwrap();
    std::fs::write(src.join("notes.txt"), "const Item: u8 = 0;").unwrap();
    let (engine, sink) = s.engine();
    let outcome = run(&engine).await;
    let seen = observed_results(&sink);
    assert_eq!(seen[0].0, "ok", "{seen:?}");
    assert_eq!(outcome.tool_calls, 6);
    let result: Value = serde_json::from_str(&seen[0].1).unwrap();
    let rows = result["rows"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row["hit_line"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [25, 27, 29, 30]
    );
    assert!(rows.iter().all(|row| row["path"] == "src/a.rs"));
    assert_eq!(result["incomplete"], false);
}

#[tokio::test]
async fn rust_module_finds_attributed_headers_without_following_paths() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        batch_calls(&[json!({"rust_module":"Target","path":"src/local.rs","max_hits":4})]),
        ok(text_body("done")),
    ])
    .await;
    let mut setup = Setup::new(d.path(), &srv.url);
    setup.tools = TOOLS;
    let src = setup.workspace().join("src");
    std::fs::create_dir(&src).unwrap();
    let source = [
        "use crate::Target;",
        "// mod Target;",
        "/* nested /* comment */",
        "*/ mod Target;",
        "const TEXT: &str = r##\"",
        "mod Target {}",
        "\"##;",
        "const QUOTED: &str = \"",
        "mod Target;",
        "\";",
        "#[tokens(",
        "    mod Target;",
        ")]",
        "mod TargetExtra;",
        "mod Target::Nested;",
        "mod r# Target;",
        "mod Target",
        ";",
        "#[path = \"../outside.rs\"] pub(crate) mod r#Target;",
        "#[cfg(test)] # /* gap */ [doc = r#\"]\"#] pub(in crate::api) mod Target {",
        "}",
        "#[cfg(unix)]",
        "mod Other; use crate::Target;",
        "#[doc = \"[brackets]\"]",
        "pub mod outer { #[cfg(test)] mod Target {} }",
    ]
    .join("\n");
    std::fs::write(src.join("local.rs"), source).unwrap();
    std::fs::write(
        setup.workspace().join("outside.rs"),
        "mod Target; // outside marker",
    )
    .unwrap();
    let (engine, sink) = setup.engine();
    let outcome = run(&engine).await;
    let seen = observed_results(&sink);
    assert_eq!(seen[0].0, "ok", "{seen:?}");
    assert_eq!(outcome.tool_calls, 6);
    let result: Value = serde_json::from_str(&seen[0].1).unwrap();
    let rows = result["rows"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row["hit_line"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [4, 19, 20, 25]
    );
    assert!(rows.iter().all(|row| row["path"] == "src/local.rs"));
    assert_eq!(result["incomplete"], false);
}

#[tokio::test]
async fn rust_macro_finds_exact_declarative_headers_without_invocations() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        batch_calls(&[json!({"rust_macro":"Target","path":"src","max_hits":4})]),
        ok(text_body("done")),
    ])
    .await;
    let mut setup = Setup::new(d.path(), &srv.url);
    setup.tools = TOOLS;
    let src = setup.workspace().join("src");
    std::fs::create_dir(&src).unwrap();
    let source = [
        "// macro_rules! Target { () => {} }",
        "/* outer /* nested */",
        "macro_rules! Target { () => {} }",
        "*/",
        "const RAW: &str = r#\"",
        "macro_rules! Target [ () => {} ];",
        "\"#;",
        "const TEXT: &str = \"",
        "macro_rules! Target { () => {} }",
        "\";",
        "#[tokens(",
        "    macro_rules! Target { () => {} }",
        ")]",
        "Target! {}",
        "macro_rules! { Target }",
        "r#macro_rules! Target {}",
        "crate::macro_rules! Target {}",
        "macro_rules! TargetExtra {}",
        "macro_rules! Targeté {}",
        "macro_rules! r# Target {}",
        "macro_rules! Target",
        "{}",
        "#[macro_export] macro_rules! r#Target { () => {} }",
        "macro_rules /* outer /* nested */ */ ! /* gap */ Target ( () => {} );",
        "mod inner { macro_rules! Target [ () => {} ]; }",
        "/* comment spans",
        "*/ macro_rules! Target { () => {} }",
    ]
    .join("\n");
    std::fs::write(src.join("a.rs"), source).unwrap();
    std::fs::write(src.join("notes.txt"), "macro_rules! Target {}").unwrap();
    let (engine, sink) = setup.engine();
    let outcome = run(&engine).await;
    let seen = observed_results(&sink);
    assert_eq!(seen[0].0, "ok", "{seen:?}");
    assert_eq!(outcome.tool_calls, 6);
    let result: Value = serde_json::from_str(&seen[0].1).unwrap();
    let rows = result["rows"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row["hit_line"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [23, 24, 25, 27]
    );
    assert!(rows.iter().all(|row| row["path"] == "src/a.rs"));
    assert_eq!(result["incomplete"], false);
}

#[tokio::test]
async fn explicit_windows_match_serial_output_and_preserve_outer_call_order() {
    let d = tempfile::tempdir().unwrap();
    let windows = json!({"windows":[
        {"path":"z.txt","start_line":2,"end_line":3},
        {"path":"a.txt","start_line":1,"end_line":2}
    ]});
    let mut parallel = windows.clone();
    parallel["parallel"] = json!(true);
    let server = start(vec![
        batch_calls(&[windows, parallel]),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &server.url);
    s.tools = &["read_file", "read_batch"];
    std::fs::write(s.workspace().join("z.txt"), "one\r\ntwo\r\nthree\r\n").unwrap();
    std::fs::write(s.workspace().join("a.txt"), "alpha\nbeta\ncharlie\n").unwrap();
    let (engine, _) = s.engine();
    let result = run(&engine).await;
    assert_eq!(result.status, RunStatus::Completed);
    assert_eq!(result.tool_calls, 6);
    let wire = server.requests.lock().unwrap();
    let followup: Value = serde_json::from_str(&wire[1]).unwrap();
    let msgs: Vec<_> = followup["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|msg| msg["role"] == "tool")
        .collect();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0]["tool_call_id"], "b0");
    assert_eq!(msgs[1]["tool_call_id"], "b1");
    assert_eq!(msgs[0]["content"], msgs[1]["content"]);
    let body: Value = serde_json::from_str(msgs[1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(body["incomplete"], false);
    assert_eq!(body["rows"][0]["path"], "z.txt");
    assert_eq!(
        body["rows"][0]["text"],
        "[range complete]\n2: two\n3: three"
    );
    assert_eq!(body["rows"][1]["path"], "a.txt");
    assert_eq!(
        body["rows"][1]["text"],
        "[range complete]\n1: alpha\n2: beta"
    );
}

#[tokio::test]
async fn explicit_windows_refuse_expanded_grants_aliases_and_invalid_shapes() {
    let temp = tempfile::tempdir().unwrap();
    for (tools, approval, denial) in [
        (&["read_batch"][..], "", "not granted"),
        (
            &["read_batch", "read_file"][..],
            r#"approval = { read_file = "ask" }"#,
            "approval mode allow",
        ),
    ] {
        let root = tempfile::tempdir_in(temp.path()).unwrap();
        let server = start(vec![
            batch_calls(&[
                json!({"windows":[{"path":"a.txt","start_line":1,"end_line":1}],"parallel":true}),
            ]),
            ok(text_body("done")),
        ])
        .await;
        let mut setup = Setup::new(root.path(), &server.url);
        setup.tools = tools;
        setup.grants_extra = approval;
        std::fs::write(setup.workspace().join("a.txt"), "private-marker\n").unwrap();
        let (engine, sink) = setup.engine();
        run(&engine).await;
        let output = tool_outputs(&sink);
        assert_eq!(output.len(), 1);
        assert!(output[0].contains(denial), "{output:?}");
        assert!(!output[0].contains("private-marker"));
    }
    let root = tempfile::tempdir_in(temp.path()).unwrap();
    let valid = json!({"path":"a.txt","start_line":1,"end_line":1});
    let server = start(vec![
        batch_calls(&[
            json!({"windows":[valid,{"path":"./a.txt","start_line":2,"end_line":2}],"parallel":true}),
            json!({"windows":[{"path":"a.txt","start_line":1,"end_line":41}],"parallel":true}),
            json!({"windows":[valid],"pattern":"x","path":"."}),
            json!({"windows":[{"path":"../outside","start_line":1,"end_line":1}],"parallel":true}),
            json!({"windows":[{"path":"link.txt","start_line":1,"end_line":1},{"path":"hard.txt","start_line":1,"end_line":1}],"parallel":true}),
        ]),
        ok(text_body("done")),
    ]).await;
    let mut setup = Setup::new(root.path(), &server.url);
    setup.tools = TOOLS;
    let outside = root.path().join("outside");
    std::fs::write(&outside, "private-marker\n").unwrap();
    std::os::unix::fs::symlink(&outside, setup.workspace().join("link.txt")).unwrap();
    std::fs::hard_link(&outside, setup.workspace().join("hard.txt")).unwrap();
    let (engine, sink) = setup.engine();
    run(&engine).await;
    let outputs = tool_outputs(&sink);
    assert_eq!(outputs.len(), 5, "{outputs:?}");
    for (output, marker) in outputs.iter().zip([
        "distinct file path",
        "at most 40 lines",
        "cannot be combined",
        "path traversal",
        "hard-linked batch file refused",
    ]) {
        assert!(output.contains(marker), "{output}");
        assert!(!output.contains("private-marker"));
    }
    let result: Value = serde_json::from_str(&outputs[4]).unwrap();
    assert_eq!(result["rows"][0]["status"], "denied");
    assert_eq!(result["rows"][1]["status"], "denied");
    assert_eq!(result["incomplete"], true);
}

fn tool_outputs(sink: &soulsteads_harness::events::VecSink) -> Vec<String> {
    sink.events()
        .into_iter()
        .filter_map(|entry| match entry.event {
            Event::ToolResult { name, output, .. } if name == "read_batch" => Some(output),
            _ => None,
        })
        .collect()
}
