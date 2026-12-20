//! Synthetic supporting diagnostics, never a real-model qualification.
mod common;
use common::*;
use serde_json::{json, Value};
use soulsteads_harness::journal::{evidence::MAX_SCAN_BYTES, SessionStore};
use soulsteads_harness::tools::{evidence, ToolRegistry};
use soulsteads_harness::{RunRequest, RunStatus};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn request(sid: Option<&str>, task: &str) -> RunRequest {
    RunRequest {
        task: task.into(),
        session_id: sid.map(str::to_owned),
        ack_interrupted: vec![],
        allow_instruction_change: false,
        allow_grants_change: false,
    }
}
async fn call(reg: &ToolRegistry, name: &str, args: Value) -> Value {
    serde_json::from_str(
        &reg.get(name)
            .unwrap()
            .call(&args, &CancellationToken::new())
            .await
            .unwrap()
            .text,
    )
    .unwrap()
}
#[tokio::test]
async fn frozen_scope_exact_references_restart_and_bounds() {
    let d = tempfile::tempdir().unwrap();
    let s = Setup::new(d.path(), "http://127.0.0.1:1/v1");
    let sid = "evidence-123";
    let run = "a1b2c3d4-1111-4111-8111-111111111111";
    let p = s.seed(sid, &[
        rec("user_message", json!({"run_id":run,"content":"needle café retained"})),
        rec("tool_result", json!({"run_id":"old","attempt_id":"a","call_id":"c","status":"ok","content":"needle tool","truncated":true})),
        rec("assistant_message", json!({"run_id":"old","content":"needle checker secret","tool_calls":[],"check_id":"chk"})),
        rec("run_finished", json!({"run_id":"old","status":"failed","reason":"needle provider secret"})),
    ]);
    let before = std::fs::read(&p).unwrap();
    let store = SessionStore::new(&s.home(), "tester");
    let snap = Arc::new(store.freeze_evidence(sid).unwrap());
    let mut reg = ToolRegistry::empty();
    evidence::register(&mut reg, snap);
    let found = call(
        &reg,
        "session_search",
        json!({"query":"needle","max_results":1,"max_bytes":7}),
    )
    .await;
    assert_eq!(found["matches_in_coverage"], 2);
    assert_eq!(found["omitted_matches"], 1);
    assert_eq!(found["results"][0]["content"], "needle ");
    assert_eq!(found["results"][0]["excerpt_truncated"], true);
    let source = found["results"][0]["source"].clone();
    let scoped = json!({"query":"needle","max_results":1,"max_bytes":7,"run_id":run});
    let selected = call(&reg, "session_search", scoped.clone()).await;
    assert_eq!(selected["matches_in_coverage"], 1);
    assert_eq!(selected["omitted_matches"], 0);
    assert_eq!(selected["results"][0]["source"], source);
    let mut by_kind = scoped.clone();
    by_kind["kind"] = json!("user_message");
    assert_eq!(
        call(&reg, "session_search", by_kind.clone()).await,
        selected
    );
    by_kind["kind"] = json!("tool_result");
    let tool_hits = call(&reg, "session_search", by_kind.clone()).await;
    assert_eq!(tool_hits["matches_in_coverage"], 0);
    assert_eq!(tool_hits["results"], json!([]));
    assert_eq!(tool_hits["outcome"], "no_match_in_frozen_scope");
    by_kind.as_object_mut().unwrap().remove("run_id");
    let tool_hits = call(&reg, "session_search", by_kind.clone()).await;
    assert_eq!(tool_hits["matches_in_coverage"], 1);
    assert_eq!(tool_hits["results"][0]["source"]["kind"], "tool_result");
    by_kind["query"] = json!("bytes not retained");
    let incomplete = call(&reg, "session_search", by_kind.clone()).await;
    assert_eq!(incomplete["outcome"], "inconclusive");
    assert_eq!(incomplete["truncated_sources_in_scope"], 1);
    for invalid in [Value::Null, json!("run_finished"), json!(["user_message"])] {
        by_kind["kind"] = invalid;
        assert!(reg
            .get("session_search")
            .unwrap()
            .precheck(&by_kind)
            .is_err());
    }
    let mut absent = scoped.clone();
    absent["run_id"] = json!("f1b2c3d4-1111-4111-8111-111111111111");
    assert_eq!(
        call(&reg, "session_search", absent).await["matches_in_coverage"],
        0
    );
    let search = reg.get("session_search").unwrap();
    for invalid in [Value::Null, json!("old"), json!(run.to_uppercase())] {
        let mut bad = scoped.clone();
        bad["run_id"] = invalid;
        assert!(search.precheck(&bad).is_err());
    }
    let args = json!({"source":source,"offset":0,"max_bytes":8192});
    let read = call(&reg, "session_read", args.clone()).await;
    assert_eq!(read["result"]["content"], "needle café retained");
    for (key, val) in [
        ("agent_id", "other"),
        ("session_id", "other-123"),
        ("field", "arguments"),
    ] {
        let mut bad = args.clone();
        bad["source"][key] = json!(val);
        assert!(reg
            .get("session_read")
            .unwrap()
            .call(&bad, &CancellationToken::new())
            .await
            .is_err());
    }
    let mut bad = args.clone();
    bad["source"]["record_sha256"] = json!("0".repeat(64));
    assert!(reg
        .get("session_read")
        .unwrap()
        .call(&bad, &CancellationToken::new())
        .await
        .is_err());
    let mut bad = args.clone();
    bad["path"] = json!("/etc/passwd");
    assert!(reg.get("session_read").unwrap().precheck(&bad).is_err());
    let mut bad = args.clone();
    bad["offset"] = json!(11); // middle of é
    assert!(reg
        .get("session_read")
        .unwrap()
        .call(&bad, &CancellationToken::new())
        .await
        .is_err());
    let raw_offset = source["record_offset"].as_u64().unwrap() as usize;
    let raw_end = before[raw_offset..]
        .iter()
        .position(|b| *b == b'\n')
        .unwrap()
        + raw_offset;
    assert_eq!(
        source["record_sha256"],
        soulsteads_harness::instructions::sha256_hex(&before[raw_offset..raw_end])
    );
    assert_eq!(before, std::fs::read(&p).unwrap());
    // An uncommitted/torn tail is not admitted, and cannot alter a frozen view.
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
    f.write_all(b"{\"kind\":\"user_message\",\"content\":\"needle torn")
        .unwrap();
    let snap2 = store.freeze_evidence(sid).unwrap();
    assert!(snap2.coverage.omitted_tail_bytes > 0);
    let mut fresh = ToolRegistry::empty();
    evidence::register(&mut fresh, Arc::new(snap2));
    assert_eq!(
        call(&fresh, "session_read", args.clone()).await["result"],
        read["result"]
    );
    assert_eq!(call(&reg, "session_read", args).await, read);
    assert_eq!(&std::fs::read(&p).unwrap()[..before.len()], before);
    f.write_all(b"\n").unwrap();
    assert!(store.freeze_evidence(sid).is_err());
}

#[tokio::test]
async fn engine_grants_approvals_and_run_freeze() {
    let d = tempfile::tempdir().unwrap();
    let search = r#"{"query":"earlier","max_results":2,"max_bytes":100}"#;
    let srv = start(vec![
        ok(text_body("old answer")),
        ok(calls_body(&[("s", "session_search", search)])),
        ok(text_body("done")),
        ok(calls_body(&[("s", "session_read", "{}")])),
        ok(text_body("done")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.tools = &["session_search"];
    let (e, _) = s.engine();
    let first = e
        .run(request(None, "earlier fact"), CancellationToken::new())
        .await
        .unwrap();
    let second = e
        .run(
            request(
                Some(&first.session_id),
                "earlier current request must be absent",
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(second.status, RunStatus::Completed);
    let rows: Vec<Value> = std::fs::read_to_string(s.session_path(&first.session_id))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let result = rows.iter().find(|r| r["kind"] == "tool_result").unwrap();
    let content: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["matches_in_coverage"], 1);
    assert_eq!(content["results"][0]["content"], "earlier fact");
    e.run(
        request(Some(&first.session_id), "ungranted read"),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let text = std::fs::read_to_string(s.session_path(&first.session_id)).unwrap();
    assert!(text.contains("not granted to this agent"));
    let requests = srv.requests.lock().unwrap();
    let req: Value = serde_json::from_str(&requests[1]).unwrap();
    assert!(req["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["function"]["name"] == "session_search"));
    assert!(!req["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["function"]["name"] == "session_read"));
    drop(requests);
    for mode in ["ask", "deny"] {
        let srv = start(vec![
            ok(calls_body(&[("s", "session_search", search)])),
            ok(text_body("done")),
        ])
        .await;
        let d = tempfile::tempdir().unwrap();
        let mut s = Setup::new(d.path(), &srv.url);
        s.tools = &["session_search"];
        let extra = format!("[grants.approval]\nsession_search = \"{mode}\"");
        s.grants_extra = &extra;
        let (e, _) = s.engine();
        let o = e
            .run(request(None, "go"), CancellationToken::new())
            .await
            .unwrap();
        let text = std::fs::read_to_string(s.session_path(&o.session_id)).unwrap();
        assert!(text.contains("\"status\":\"denied\""));
        assert!(!text.contains("\"kind\":\"tool_attempt\""));
    }
}

#[test]
fn bounded_scan_and_oversized_rows_are_explicit() {
    let d = tempfile::tempdir().unwrap();
    let s = Setup::new(d.path(), "http://127.0.0.1:1/v1");
    let sid = "evidence-bounds";
    let p = s.seed(sid, &[]);
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().append(true).open(p).unwrap();
    let line = rec(
        "user_message",
        json!({"run_id":"old","content":"a".repeat(1100000)}),
    )
    .to_string()
        + "\n";
    for _ in 0..9 {
        f.write_all(line.as_bytes()).unwrap();
    }
    let snap = SessionStore::new(&s.home(), "tester")
        .freeze_evidence(sid)
        .unwrap();
    assert_eq!(snap.coverage.scanned_bytes, MAX_SCAN_BYTES);
    assert!(snap.coverage.omitted_tail_bytes > 0);
    assert!(snap.coverage.oversized_records > 0);
    assert!(snap.records.is_empty());
}

#[tokio::test]
async fn recent_tool_evidence_is_recoverable_and_the_middle_gap_is_explicit() {
    use soulsteads_harness::journal::evidence::{MAX_RECENT_RECORDS, MAX_RECORDS};
    let d = tempfile::tempdir().unwrap();
    let s = Setup::new(d.path(), "http://127.0.0.1:1/v1");
    let sid = "bounded-evidence";
    let run = "a1b2c3d4-1111-4111-8111-111111111111";
    let covered = "earlier exact output: café \n second line";
    let hidden = "middle exact output: out of coverage";
    let recent = "recent exact output: última validación";
    let record = |content| {
        rec(
            "tool_result",
            json!({
                "run_id":run,"attempt_id":"fixture","call_id":"fixture","status":"ok",
                "content":content,"truncated":false
            }),
        )
    };
    let mut rows = vec![record(covered)];
    rows.extend(std::iter::repeat_n(
        rec("user_message", json!({"run_id":run,"content":"unrelated"})),
        MAX_RECORDS - 2,
    ));
    rows.extend(std::iter::repeat_n(
        rec(
            "user_message",
            json!({"run_id":run,"content":"first gap page filler"}),
        ),
        MAX_RECENT_RECORDS,
    ));
    let later_record = record(hidden).to_string();
    rows.push(serde_json::from_str(&later_record).unwrap());
    rows.extend(std::iter::repeat_n(
        rec("user_message", json!({"run_id":run,"content":"filler"})),
        MAX_RECENT_RECORDS - 1,
    ));
    rows.push(record(recent));
    let path = s.seed(sid, &rows);
    let before = std::fs::read(&path).unwrap();
    let make_registry = || {
        let store = SessionStore::new(&s.home(), "tester");
        let mut reg = ToolRegistry::empty();
        evidence::register(&mut reg, Arc::new(store.freeze_evidence(sid).unwrap()));
        reg
    };
    let first = make_registry();
    let search = |query| json!({"query":query,"max_results":1,"max_bytes":40,"kind":"tool_result"});
    let admitted = call(&first, "session_search", search("earlier exact")).await;
    assert_eq!(admitted["outcome"], "matches_found");
    assert_eq!(admitted["incomplete_coverage"], true);
    let args = json!({"source":admitted["results"][0]["source"],"offset":0,"max_bytes":512});
    drop(first);

    let fresh = make_registry();
    let retrieved = call(&fresh, "session_read", args.clone()).await;
    assert_eq!(
        retrieved["result"]["content"].as_str().unwrap().as_bytes(),
        covered.as_bytes()
    );
    let latest = call(&fresh, "session_search", search("recent exact")).await;
    let latest_args = json!({
        "source": latest["results"][0]["source"], "offset":0, "max_bytes":512
    });
    assert_eq!(latest["outcome"], "matches_found");
    assert_eq!(latest["coverage"]["recent"]["records"], MAX_RECENT_RECORDS);
    assert_eq!(latest["coverage"]["recent"]["end"], before.len());
    let reopened = make_registry();
    let recent_read = call(&reopened, "session_read", latest_args).await;
    assert_eq!(
        recent_read["result"]["content"]
            .as_str()
            .unwrap()
            .as_bytes(),
        recent.as_bytes()
    );
    let missing = call(&fresh, "session_search", search("middle exact")).await;
    assert_eq!(missing["outcome"], "inconclusive");
    assert_eq!(missing["matches_in_coverage"], 0);
    assert_eq!(missing["coverage"]["covered_records"], MAX_RECORDS);
    assert_eq!(
        missing["coverage"]["omitted_tail_bytes"],
        before.len() - missing["coverage"]["covered_end"].as_u64().unwrap() as usize
    );

    let tools = fresh.get("session_search").unwrap();
    let first_gap = missing["next_gap_offset"].as_u64().unwrap();
    let mut malformed = search("middle exact");
    malformed["gap_offset"] = json!(first_gap + 1);
    assert!(tools
        .call(&malformed, &CancellationToken::new())
        .await
        .is_err());
    let mut page_query = search("middle exact");
    page_query["gap_offset"] = json!(first_gap);
    let page_one = call(&fresh, "session_search", page_query.clone()).await;
    assert_eq!(page_one["outcome"], "inconclusive");
    assert_eq!(page_one["gap_page"]["start"], first_gap);
    page_query["gap_offset"] = page_one["next_gap_offset"].clone();
    let page_two = call(&fresh, "session_search", page_query).await;
    assert_eq!(page_two["outcome"], "matches_found");
    assert!(page_two.get("next_gap_offset").is_none());
    let raw_source = page_two["results"][0]["source"].clone();
    let page_read = json!({"source":raw_source,"offset":0,"max_bytes":512});
    let exact = call(&reopened, "session_read", page_read.clone()).await;
    assert_eq!(
        exact["result"]["content"].as_str().unwrap().as_bytes(),
        hidden.as_bytes()
    );
    let mut changed_hash = page_read.clone();
    changed_hash["source"]["record_sha256"] = json!("f".repeat(64));
    assert!(reopened
        .get("session_read")
        .unwrap()
        .call(&changed_hash, &CancellationToken::new())
        .await
        .is_err());
    let mut foreign = page_read;
    foreign["source"]["session_id"] = json!("other-session");
    assert!(reopened
        .get("session_read")
        .unwrap()
        .call(&foreign, &CancellationToken::new())
        .await
        .is_err());

    let mut late_ref = args;
    late_ref["source"]["record_offset"] = raw_source["record_offset"].clone();
    late_ref["source"]["record_sha256"] = json!(soulsteads_harness::instructions::sha256_hex(
        later_record.as_bytes()
    ));
    let result = fresh
        .get("session_read")
        .unwrap()
        .call(&late_ref, &CancellationToken::new())
        .await;
    assert!(matches!(
        result,
        Err(soulsteads_harness::tools::ToolError::Failed(message))
            if message.contains("outside frozen coverage")
    ));
    assert_eq!(std::fs::read(path).unwrap(), before);
}
