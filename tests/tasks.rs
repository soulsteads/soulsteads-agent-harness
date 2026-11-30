//! Persistent task checklist (`task_list`). A scripted in-process provider is used
//! because citing evidence needs harness-generated attempt ids that a static fake
//! HTTP server cannot know. Supplements, and is not, live model evidence.
mod common;

use async_trait::async_trait;
use common::*;
use serde_json::{json, Value};
use soulsteads_harness::journal::{Record, SessionStore};
use soulsteads_harness::provider::{
    Capabilities, Message, ModelRequest, ModelResponse, Provider, ToolCall, Usage,
};
use soulsteads_harness::tasks::replay;
use soulsteads_harness::{Engine, HarnessError, RunRequest, RunStatus};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

type Step = Box<dyn Fn(&ModelRequest) -> ModelResponse + Send + Sync>;

struct Scripted {
    inner: Arc<dyn Provider>,
    steps: Mutex<VecDeque<Step>>,
    /// The content of the newest tool message at each request.
    seen_tool: Mutex<Vec<String>>,
}

#[async_trait]
impl Provider for Scripted {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    fn model(&self) -> &str {
        self.inner.model()
    }
    fn endpoint_id(&self) -> String {
        self.inner.endpoint_id()
    }
    async fn complete(&self, req: &ModelRequest) -> Result<ModelResponse, HarnessError> {
        let last = req.messages.iter().rev().find_map(|m| match m {
            Message::Tool { content, .. } => Some(content.clone()),
            _ => None,
        });
        self.seen_tool
            .lock()
            .unwrap()
            .push(last.unwrap_or_default());
        let next = self.steps.lock().unwrap().pop_front();
        let Some(step) = next else {
            return Err(HarnessError::provider("no_script", "script exhausted"));
        };
        Ok(step(req))
    }
}

fn resp(content: Option<&str>, calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        finish_reason: Some(
            if calls.is_empty() {
                "stop"
            } else {
                "tool_calls"
            }
            .into(),
        ),
        content: content.map(str::to_string),
        tool_calls: calls,
        usage: Usage::default(),
        served_model: Some("scripted".into()),
    }
}
fn tool(name: &'static str, args: Value) -> Step {
    Box::new(move |_| {
        resp(
            None,
            vec![ToolCall {
                id: "c".into(),
                name: name.into(),
                arguments: args.to_string(),
            }],
        )
    })
}
fn say(t: &'static str) -> Step {
    Box::new(move |_| resp(Some(t), vec![]))
}
/// A task_list update whose evidence is the FIRST citable id of the previous
/// `evidence` result.
fn done_with_menu_head(id: &'static str) -> Step {
    Box::new(move |req| {
        let last = req
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::Tool { content, .. } => Some(content.clone()),
                _ => None,
            })
            .unwrap();
        let v: Value = serde_json::from_str(&last).expect("evidence menu JSON");
        let a = v["citable_tool_results"][0]["attempt_id"].as_str().unwrap();
        resp(
            None,
            vec![ToolCall {
                id: "c".into(),
                name: "task_list".into(),
                arguments: json!({"op":"update","id":id,"status":"done","evidence":[a]})
                    .to_string(),
            }],
        )
    })
}

struct Fx {
    _d: tempfile::TempDir,
    dir: std::path::PathBuf,
    engine: Engine,
    prov: Arc<Scripted>,
}
fn fx(limits: &'static str, tools: &'static [&'static str], steps: Vec<Step>) -> Fx {
    let d = tempfile::tempdir().unwrap();
    let mut s = Setup::new(d.path(), "http://127.0.0.1:1/v1");
    s.limits = limits;
    s.tools = tools;
    std::fs::write(s.workspace().join("a.txt"), "alpha").unwrap();
    let (mut e, _) = s.engine();
    let prov = Arc::new(Scripted {
        inner: e.provider.clone(),
        steps: Mutex::new(steps.into()),
        seen_tool: Mutex::new(vec![]),
    });
    e.provider = prov.clone();
    Fx {
        dir: d.path().to_path_buf(),
        _d: d,
        engine: e,
        prov,
    }
}
impl Fx {
    async fn run(&self, task: &str, sid: Option<&str>) -> soulsteads_harness::RunOutcome {
        self.engine
            .run(
                RunRequest {
                    task: task.into(),
                    session_id: sid.map(str::to_string),
                    ack_interrupted: vec![],
                    allow_instruction_change: false,
                    allow_grants_change: false,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap()
    }
    fn records(&self, sid: &str) -> Vec<Record> {
        SessionStore::new(&self.dir.join("home"), "tester")
            .records(sid)
            .unwrap()
    }
    fn tool_results(&self, sid: &str) -> Vec<(String, String)> {
        self.records(sid)
            .into_iter()
            .filter_map(|r| match r {
                Record::ToolResult {
                    status, content, ..
                } => Some((status, content)),
                _ => None,
            })
            .collect()
    }
}
const TOOLS: &[&str] = &["read_file", "task_list"];

#[tokio::test]
async fn checklist_lifecycle_is_journaled_and_done_cites_real_evidence() {
    let f = fx(
        "",
        TOOLS,
        vec![
            tool("task_list", json!({"op":"add","title":"Read a.txt"})),
            tool("task_list", json!({"op":"add","title":"Summarize it"})),
            tool("read_file", json!({"path":"a.txt"})),
            tool("task_list", json!({"op":"evidence"})),
            done_with_menu_head("t1"),
            tool(
                "task_list",
                json!({"op":"update","id":"t2","status":"claimed_done","note":"believe it is summarized"}),
            ),
            say("finished"),
        ],
    );
    let o = f.run("plan and do it", None).await;
    assert_eq!(o.status, RunStatus::Completed, "{o:?}");
    let recs = f.records(&o.session_id);
    let list = replay(&recs);
    assert_eq!(list.len(), 2);
    assert_eq!(
        (list[0].id.as_str(), list[0].status.as_str()),
        ("t1", "done")
    );
    assert_eq!(list[0].evidence.len(), 1);
    assert_eq!(
        (list[1].id.as_str(), list[1].status.as_str()),
        ("t2", "claimed_done")
    );
    assert!(list[1].evidence.is_empty(), "a claim carries no evidence");
    assert_eq!(list[1].note.as_deref(), Some("believe it is summarized"));
    // The cited id is the read_file attempt, a successful result of this session.
    let read_attempt = recs
        .iter()
        .find_map(|r| match r {
            Record::ToolAttempt {
                attempt_id, name, ..
            } if name == "read_file" => Some(attempt_id.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(list[0].evidence, vec![read_attempt]);
    assert!(f.tool_results(&o.session_id).iter().all(|(s, _)| s == "ok"));
    // The returned list includes the change just recorded (not the pre-change state).
    let shown: Vec<Value> = f
        .tool_results(&o.session_id)
        .iter()
        .filter(|(_, c)| c.starts_with("{\"count\"") || c.contains("\"tasks\""))
        .map(|(_, c)| serde_json::from_str(c).unwrap())
        .collect();
    assert_eq!(
        (shown[0]["count"].clone(), shown[1]["count"].clone()),
        (json!(1), json!(2))
    );
    assert_eq!(shown[0]["tasks"][0]["status"], "pending");
    assert_eq!(shown[1]["tasks"][1]["title"], "Summarize it");
    let after_done = &shown[2];
    assert_eq!(
        after_done["tasks"][0]["status"], "done",
        "the update's own result shows it"
    );
    assert_eq!(after_done["tasks"][0]["evidence_count"], 1);
    assert_eq!(shown[3]["tasks"][1]["status"], "claimed_done");
    // Journal first: each task_event lies between its call's attempt and result.
    for (n, r) in recs.iter().enumerate() {
        if let Record::TaskEvent { .. } = r {
            let attempt = recs[..n]
                .iter()
                .rposition(|x| matches!(x, Record::ToolAttempt { name, .. } if name == "task_list"))
                .expect("attempt before the event");
            assert!(
                !recs[attempt..n]
                    .iter()
                    .any(|x| matches!(x, Record::ToolResult { .. })),
                "no result between the attempt and its event"
            );
            assert!(
                recs[n..]
                    .iter()
                    .find(|x| matches!(x, Record::ToolResult { .. }))
                    .is_some(),
                "the result follows the event"
            );
        }
    }
}

#[tokio::test]
async fn done_is_refused_without_valid_evidence_and_state_stays_unchanged() {
    let f = fx(
        "",
        TOOLS,
        vec![
            tool("task_list", json!({"op":"add","title":"A"})),
            tool("read_file", json!({"path":"a.txt"})),
            tool("read_file", json!({"path":"missing.txt"})),
            say("first run done"),
        ],
    );
    let o = f.run("setup", None).await;
    let recs = f.records(&o.session_id);
    let attempt = |tool: &str, want_ok: bool| -> String {
        recs.iter()
            .filter_map(|r| match r {
                Record::ToolAttempt {
                    attempt_id, name, ..
                } if name == tool => Some(attempt_id.clone()),
                _ => None,
            })
            .find(|id| {
                recs.iter().any(|r| {
                    matches!(r, Record::ToolResult { attempt_id, status, .. }
                    if attempt_id == id && (status == "ok") == want_ok)
                })
            })
            .unwrap()
    };
    let (good, bad, add) = (
        attempt("read_file", true),
        attempt("read_file", false),
        attempt("task_list", true),
    );
    // A second run on the same session tries every forbidden form, then one valid one.
    let steps2: VecDeque<Step> = VecDeque::from(vec![
        tool(
            "task_list",
            json!({"op":"update","id":"t1","status":"done"}),
        ),
        tool(
            "task_list",
            json!({"op":"update","id":"t1","status":"done","evidence":["no-such-id"]}),
        ),
        tool(
            "task_list",
            json!({"op":"update","id":"t1","status":"done","evidence":[bad]}),
        ),
        tool(
            "task_list",
            json!({"op":"update","id":"t1","status":"done","evidence":[add]}),
        ),
        tool(
            "task_list",
            json!({"op":"update","id":"t1","status":"done","evidence":[good.clone(), good.clone()]}),
        ),
        tool(
            "task_list",
            json!({"op":"update","id":"t1","status":"in_progress","evidence":[good.clone()]}),
        ),
        tool(
            "task_list",
            json!({"op":"update","id":"t9","status":"done","evidence":[good.clone()]}),
        ),
        tool(
            "task_list",
            json!({"op":"update","id":"t1","status":"done","evidence":[good.clone()]}),
        ),
        say("second run done"),
    ]);
    *f.prov.steps.lock().unwrap() = steps2;
    let o2 = f.run("try to cheat", Some(&o.session_id)).await;
    assert_eq!(o2.status, RunStatus::Completed, "{o2:?}");
    let results = f.tool_results(&o.session_id);
    // run 1: three ok; run 2: seven refusals then one accepted
    let second: Vec<&str> = results[3..].iter().map(|(s, _)| s.as_str()).collect();
    assert_eq!(
        second,
        ["error", "error", "error", "error", "error", "error", "error", "ok"],
        "{results:?}"
    );
    let list = replay(&f.records(&o.session_id));
    assert_eq!(list[0].status, "done");
    assert_eq!(
        list[0].evidence,
        vec![good],
        "only the valid citation was applied"
    );
    let updates = f
        .records(&o.session_id)
        .iter()
        .filter(|r| matches!(r, Record::TaskEvent { op, .. } if op == "update"))
        .count();
    assert_eq!(updates, 1, "refused updates leave no record");
}

#[tokio::test]
async fn the_checklist_survives_a_restart_and_a_real_compaction_unchanged() {
    let title = |n: u32| format!("task number {n}: {}", "detail ".repeat(20));
    let f = fx(
        "",
        TOOLS,
        vec![
            tool("task_list", json!({"op":"add","title":title(1)})),
            tool("task_list", json!({"op":"add","title":title(2)})),
            tool("task_list", json!({"op":"add","title":title(3)})),
            tool(
                "task_list",
                json!({"op":"update","id":"t1","status":"blocked","note":"waiting on review"}),
            ),
            tool("read_file", json!({"path":"big.txt"})),
            tool("read_file", json!({"path":"big.txt"})),
            say("run one"),
            // the explicit compaction's summary request
            say("Summary: three tasks were planned and one is blocked."),
            // fresh process: the list is read back from the journal
            tool("task_list", json!({"op":"list"})),
            say("run two"),
        ],
    );
    std::fs::write(f.dir.join("ws/big.txt"), "x".repeat(6000)).unwrap();
    let o = f.run("plan", None).await;
    assert_eq!(o.status, RunStatus::Completed, "{o:?}");
    let before = replay(&f.records(&o.session_id));
    assert_eq!(before.len(), 3);

    // The task events are INSIDE the compacted prefix (original records 1..=9).
    let sel = f
        .engine
        .compact(
            RunRequest {
                task: String::new(),
                session_id: Some(o.session_id.clone()),
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("compaction over a prefix containing task events");
    assert_eq!(
        sel.covered_messages, 9,
        "user + four task_list call/result pairs"
    );
    let recs = f.records(&o.session_id);
    let first_event = recs
        .iter()
        .position(|r| matches!(r, Record::TaskEvent { .. }))
        .unwrap();
    assert!(
        first_event < sel.covered_records,
        "task events are in the covered prefix"
    );

    // A brand-new Engine over the same home (a restart) reads the list from the journal.
    let mut e2 = {
        let mut s = Setup::new(&f.dir, "http://127.0.0.1:1/v1");
        s.tools = TOOLS;
        s.engine().0
    };
    let steps: VecDeque<Step> = std::mem::take(&mut *f.prov.steps.lock().unwrap());
    let prov2 = Arc::new(Scripted {
        inner: e2.provider.clone(),
        steps: Mutex::new(steps),
        seen_tool: Mutex::new(vec![]),
    });
    e2.provider = prov2.clone();
    let o2 = e2
        .run(
            RunRequest {
                task: "what is open?".into(),
                session_id: Some(o.session_id.clone()),
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(o2.status, RunStatus::Completed, "{o2:?}");
    assert!(
        f.records(&o.session_id)
            .iter()
            .any(|r| matches!(r, Record::CompactionUsed { .. })),
        "the continuation really ran on the compacted selection"
    );
    let shown: Value =
        serde_json::from_str(prov2.seen_tool.lock().unwrap().last().unwrap()).unwrap();
    assert_eq!(shown["count"], 3);
    assert_eq!(shown["tasks"][0]["status"], "blocked");
    assert_eq!(shown["tasks"][0]["note"], "waiting on review");
    // The journal, not any summary, is the source: the replay is identical.
    assert_eq!(replay(&f.records(&o.session_id)), before);
}

#[tokio::test]
async fn shape_and_size_limits_and_the_grant_are_enforced() {
    let mut steps: Vec<Step> = (0..64)
        .map(|i| {
            Box::new(move |_: &ModelRequest| {
                resp(
                    None,
                    vec![ToolCall {
                        id: "c".into(),
                        name: "task_list".into(),
                        arguments: json!({"op":"add","title":format!("task {i}")}).to_string(),
                    }],
                )
            }) as Step
        })
        .collect();
    steps.extend([
        tool("task_list", json!({"op":"add","title":"one too many"})),
        tool(
            "task_list",
            json!({"op":"update","id":"t1","status":"finished?"}),
        ),
        tool("task_list", json!({"op":"add","title":"x".repeat(201)})),
        tool("task_list", json!({"op":"bogus"})),
        tool("task_list", json!({"op":"update","id":"t1"})),
        tool("task_list", json!({"op":"list","surprise":1})),
        tool(
            "task_list",
            json!({"op":"add","title":"ok","note":"ignored?"}),
        ),
        tool(
            "task_list",
            json!({"op":"update","id":"t1","title":"renamed?","note":"n"}),
        ),
        tool(
            "task_list",
            json!({"op":"update","id":"t1","status":"done","evidence":["x".repeat(65)]}),
        ),
        say("done"),
    ]);
    let f = fx("max_turns = 100\nmax_tool_calls = 100", TOOLS, steps);
    let o = f.run("fill it", None).await;
    assert_eq!(o.status, RunStatus::Completed, "{o:?}");
    let results = f.tool_results(&o.session_id);
    assert!(results[..64].iter().all(|(s, _)| s == "ok"));
    assert_eq!(results[64].0, "error", "a 65th task is refused");
    assert!(results[64].1.contains("full"));
    // Shape errors are refused before the call (denied), never recorded.
    // Every later call is refused: an ignored key is an error, not a silent no-op.
    assert_eq!(results.len(), 64 + 9, "{results:?}");
    assert!(
        results[65..]
            .iter()
            .all(|(s, _)| s == "denied" || s == "error"),
        "{results:?}"
    );
    assert_eq!(replay(&f.records(&o.session_id)).len(), 64);

    // Not granted: the tool is refused, nothing is recorded.
    let g = fx(
        "",
        &["read_file"],
        vec![tool("task_list", json!({"op":"list"})), say("x")],
    );
    let o = g.run("try", None).await;
    let granted_results = g.tool_results(&o.session_id);
    assert!(
        granted_results.iter().any(|(s, _)| s == "denied")
            && granted_results.iter().all(|(s, _)| s != "ok"),
        "{granted_results:?}"
    );
    assert!(replay(&g.records(&o.session_id)).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn show_reports_the_checklist() {
    let f = fx(
        "",
        TOOLS,
        vec![
            tool("task_list", json!({"op":"add","title":"Inspect the build"})),
            say("done"),
        ],
    );
    let o = f.run("plan", None).await;
    let cfg = f.dir.join("tester.toml");
    let cli = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .args([
                "--config",
                cfg.to_str().unwrap(),
                "--home",
                f.dir.join("home").to_str().unwrap(),
            ])
            .args(args)
            .output()
            .unwrap()
    };
    let raw = cli(&["show", &o.session_id]);
    let shown: Value = serde_json::from_slice(&raw.stdout).unwrap();
    assert_eq!(
        shown["tasks"][0]["id"],
        "t1",
        "{shown} / {}",
        String::from_utf8_lossy(&raw.stderr)
    );
    assert_eq!(shown["tasks"][0]["status"], "pending");
    let human = String::from_utf8(cli(&["show", "--human", &o.session_id]).stdout).unwrap();
    assert!(
        human.contains("tasks:") && human.contains("t1 [pending]"),
        "{human}"
    );
    assert!(human.contains("Inspect the build"), "{human}");
}

#[tokio::test]
async fn the_model_facing_list_stays_valid_json_under_the_output_limit() {
    let mut steps: Vec<Step> = vec![];
    for n in 0..64 {
        steps.push(tool(
            "task_list",
            json!({"op":"add","title":format!("{n:02}{}", "t".repeat(198))}),
        ));
    }
    for n in 1..=64 {
        steps.push(tool(
            "task_list",
            json!({"op":"update","id":format!("t{n}"),"note":"n".repeat(500)}),
        ));
    }
    steps.push(tool("task_list", json!({"op":"list"})));
    steps.push(say("done"));
    let f = fx("max_turns = 200\nmax_tool_calls = 200", TOOLS, steps);
    let o = f.run("fill it completely", None).await;
    assert_eq!(o.status, RunStatus::Completed, "{o:?}");
    let results = f.tool_results(&o.session_id);
    let last = &results[results.len() - 1];
    assert_eq!(last.0, "ok");
    assert!(last.1.len() <= 32 * 1024, "{} bytes", last.1.len());
    let v: Value = serde_json::from_str(&last.1).expect("never truncated into invalid JSON");
    assert_eq!(v["count"], 64);
    assert_eq!(
        v["notes_omitted"], true,
        "full notes would exceed the bound"
    );
    // The records keep everything.
    let full = replay(&f.records(&o.session_id));
    assert_eq!(full.len(), 64);
    assert_eq!(full[63].note.as_deref().map(str::len), Some(500));
}

#[tokio::test]
async fn a_tiny_output_limit_never_yields_a_list_with_a_broken_shape_for_small_lists() {
    // Three tasks always fit even a 1 KiB limit at some tier.
    let list: Vec<soulsteads_harness::tasks::Task> = (1..=3)
        .map(|n| soulsteads_harness::tasks::Task {
            id: format!("t{n}"),
            title: "T".repeat(200),
            status: "pending".into(),
            note: Some("n".repeat(500)),
            evidence: vec![],
            added_in_run: "r".into(),
            updated_in_run: "r".into(),
        })
        .collect();
    for limit in [1024usize, 4096, 32768] {
        let out = soulsteads_harness::tasks::render(&list, limit);
        let v: Value = serde_json::from_str(&out).expect("valid JSON");
        assert_eq!(v["count"], 3);
        assert!(out.len() <= limit, "{} > {limit}", out.len());
    }
    // A note-free list never claims notes were omitted.
    let bare: Vec<_> = list
        .iter()
        .cloned()
        .map(|mut t| {
            t.note = None;
            t
        })
        .collect();
    let v: Value = serde_json::from_str(&soulsteads_harness::tasks::render(&bare, 1024)).unwrap();
    assert_eq!(v["notes_omitted"], false);
}

#[tokio::test(flavor = "multi_thread")]
async fn show_human_escapes_bidi_titles_from_journals_written_before_the_tool_refused_them() {
    let d = tempfile::tempdir().unwrap();
    let s = Setup::new(d.path(), "http://127.0.0.1:1/v1");
    let sid = "11111111-2222-3333-4444-555555555555";
    s.seed(
        sid,
        &[rec(
            "task_event",
            json!({"run_id":"r1","op":"add","task_id":"t1","title":"legacy \u{202e}evil"}),
        )],
    );
    let cfg = s.config_path();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
        ])
        .args(["show", "--human", sid])
        .output()
        .unwrap();
    let human = String::from_utf8(out.stdout).unwrap();
    assert!(
        human.contains("t1 [pending]"),
        "{human} / {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !human.contains('\u{202e}') && human.contains("\\u{202e}"),
        "{human}"
    );
}

/// The exact call that failed live: the TASK TITLE as the evidence filter.
#[tokio::test]
async fn evidence_menu_accepts_a_natural_language_hint_ranks_and_never_returns_an_unexplained_empty(
) {
    let ask = |title: &'static str| tool("task_list", json!({"op":"evidence","title":title}));
    let f = fx(
        "",
        TOOLS,
        vec![
            // 0: nothing recorded yet
            ask("read notes/a.txt"),
            tool("read_file", json!({"path":"a.txt"})),
            tool("read_file", json!({"path":"b.txt"})),
            // the exact failing shape, a task title that is not a substring of any call
            ask("read b.txt"),
            // best match first even though a.txt is older
            ask("please read a.txt"),
            // no word matches: the newest are shown and the filter is flagged
            ask("deploy the production cluster"),
            // tiny words only: treated as no filter
            ask("do it"),
            say("done"),
        ],
    );
    std::fs::write(f.dir.join("ws/b.txt"), "beta").unwrap();
    let o = f.run("find evidence", None).await;
    assert_eq!(o.status, RunStatus::Completed, "{o:?}");
    let r: Vec<Value> = f
        .tool_results(&o.session_id)
        .iter()
        .filter(|(_, c)| c.contains("citable_tool_results"))
        .map(|(_, c)| serde_json::from_str(c).unwrap())
        .collect();
    assert_eq!(r.len(), 5);
    assert_eq!(r[0]["citable_tool_results"].as_array().unwrap().len(), 0);
    assert!(r[0]["note"]
        .as_str()
        .unwrap()
        .contains("make the tool call first"));
    let args = |v: &Value| -> Vec<String> {
        v["citable_tool_results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["arguments"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(r[1]["filter"], "matched");
    assert!(
        args(&r[1])[0].contains("b.txt"),
        "best match first: {:?}",
        args(&r[1])
    );
    assert_eq!(r[2]["filter"], "matched");
    assert!(
        args(&r[2])[0].contains("a.txt"),
        "a.txt ranks first although older: {:?}",
        args(&r[2])
    );
    assert_eq!(r[3]["filter"], "no_match_showing_newest");
    assert_eq!(args(&r[3]).len(), 2);
    assert!(r[3]["note"].as_str().unwrap().contains("nothing matched"));
    assert_eq!(r[4]["filter"], "none");
    // Discovery never weakens the gate: citing the menu's id is accepted, nothing else is.
    let id = r[1]["citable_tool_results"][0]["attempt_id"]
        .as_str()
        .unwrap()
        .to_string();
    let recs = f.records(&o.session_id);
    assert!(soulsteads_harness::tasks::validate_evidence(&recs, &[id]).is_ok());
}

#[tokio::test]
async fn invisible_and_bidirectional_characters_are_refused_and_ordinary_text_is_not() {
    let bad = [
        ("zero width", "zero\u{200b}width"),
        ("zwj", "a\u{200d}b"),
        ("bidi override", "bidi \u{202e}evil"),
        ("bidi isolate", "iso \u{2066}late"),
        ("tag character", "tag a\u{e0041}b"),
        ("soft hyphen", "soft\u{ad}hyphen"),
        ("line separator", "line\u{2028}sep"),
        ("bom", "bom\u{feff}x"),
        ("control", "tab\tcontrol"),
    ];
    let mut steps: Vec<Step> = bad
        .iter()
        .map(|(_, t)| tool("task_list", json!({"op":"add","title":t})))
        .collect();
    // Ordinary text with accents, emoji and a no-break space is accepted.
    steps.push(tool(
        "task_list",
        json!({"op":"add","title":"caf\u{e9} \u{2615} na\u{ef}ve\u{a0}plan"}),
    ));
    steps.push(tool("task_list", json!({"op":"list"})));
    steps.push(say("done"));
    let f = fx("max_turns = 40\nmax_tool_calls = 40", TOOLS, steps);
    let o = f.run("try", None).await;
    assert_eq!(o.status, RunStatus::Completed, "{o:?}");
    let results = f.tool_results(&o.session_id);
    for (i, (what, _)) in bad.iter().enumerate() {
        assert_eq!(
            results[i].0, "denied",
            "{what} must be refused before any call: {results:?}"
        );
    }
    assert_eq!(results[bad.len()].0, "ok", "ordinary text is accepted");
    let list = replay(&f.records(&o.session_id));
    assert_eq!(list.len(), 1, "refused titles left no record");
    assert!(list[0].title.contains('\u{e9}') && list[0].title.contains('\u{2615}'));
}

#[test]
fn render_flags_report_what_actually_happened() {
    let task = |n: u32, title: String, note: Option<&str>| soulsteads_harness::tasks::Task {
        id: format!("t{n}"),
        title,
        status: "pending".into(),
        note: note.map(str::to_string),
        evidence: vec![],
        added_in_run: "r".into(),
        updated_in_run: "r".into(),
    };
    let render = |l: &[soulsteads_harness::tasks::Task], limit| -> Value {
        serde_json::from_str(&soulsteads_harness::tasks::render(l, limit)).unwrap()
    };
    // The smallest tier with only short titles shortens nothing and omits no notes.
    let short = [task(1, "tiny".into(), None)];
    let v = render(&short, 0);
    assert_eq!(
        (v["titles_shortened"].clone(), v["notes_omitted"].clone()),
        (json!(false), json!(false))
    );
    // A long title at the smallest tier is shortened; a dropped note is reported.
    let long = [task(1, "x".repeat(200), Some("a note"))];
    let v = render(&long, 0);
    assert_eq!(
        (v["titles_shortened"].clone(), v["notes_omitted"].clone()),
        (json!(true), json!(true))
    );
    // With room, nothing is shortened or omitted.
    let v = render(&long, 32768);
    assert_eq!(
        (v["titles_shortened"].clone(), v["notes_omitted"].clone()),
        (json!(false), json!(false))
    );
}

fn truncated_empty() -> Step {
    Box::new(move |_| ModelResponse {
        finish_reason: Some("length".into()),
        content: Some("   ".into()),
        tool_calls: vec![],
        usage: Usage::default(),
        served_model: Some("scripted".into()),
    })
}

#[tokio::test]
async fn an_empty_length_completion_is_reported_as_a_max_token_limit() {
    let f = fx(
        "",
        TOOLS,
        vec![truncated_empty(), say("must not be requested")],
    );
    let o = f.run("report the result", None).await;
    assert_eq!(o.status, RunStatus::LimitExceeded, "{o:?}");
    assert_eq!(o.reason.as_deref(), Some("max_tokens"), "{o:?}");
    assert_eq!(o.final_text.as_deref(), None, "{o:?}");
    assert_eq!(o.error.as_ref().unwrap()["finish_reason"], json!("length"));
    assert_eq!(
        f.prov.seen_tool.lock().unwrap().len(),
        1,
        "an empty length completion must not receive a follow-up request"
    );
    let finished = f
        .records(&o.session_id)
        .into_iter()
        .find_map(|r| match r {
            Record::RunFinished {
                status,
                reason,
                provider_failure,
                ..
            } => Some((status, reason, provider_failure)),
            _ => None,
        })
        .expect("terminal run record");
    assert_eq!(finished.0, "limit_exceeded");
    assert_eq!(finished.1.as_deref(), Some("max_tokens"));
    assert!(finished.2.is_none(), "provider transport did not fail");
}

#[tokio::test]
async fn evidence_hints_split_on_punctuation_count_each_word_once_and_empty_is_not_a_match() {
    let ask = |title: &'static str| tool("task_list", json!({"op":"evidence","title":title}));
    let f = fx(
        "",
        TOOLS,
        vec![
            // nothing recorded: a word-bearing hint on an empty journal is not a "match"
            ask("read a.txt"),
            tool("read_file", json!({"path":"a.txt"})),
            tool("read_file", json!({"path":"b.txt"})),
            // backticks, a trailing period and a question mark do not stop a match
            ask("Please re-read `a.txt`."),
            ask("is b.txt done?"),
            // repeating a word does not outweigh matching two different ones
            ask("b.txt b.txt b.txt a.txt read_file"),
            say("done"),
        ],
    );
    std::fs::write(f.dir.join("ws/b.txt"), "beta").unwrap();
    let o = f.run("hints", None).await;
    assert_eq!(o.status, RunStatus::Completed, "{o:?}");
    let r: Vec<Value> = f
        .tool_results(&o.session_id)
        .iter()
        .filter(|(_, c)| c.contains("citable_tool_results"))
        .map(|(_, c)| serde_json::from_str(c).unwrap())
        .collect();
    assert_eq!(r.len(), 4);
    assert_eq!(r[0]["filter"], "none");
    assert_eq!(r[0]["citable_tool_results"].as_array().unwrap().len(), 0);
    let first = |v: &Value| {
        v["citable_tool_results"][0]["arguments"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(r[1]["filter"], "matched");
    assert!(first(&r[1]).contains("a.txt"), "{}", first(&r[1]));
    assert_eq!(r[2]["filter"], "matched");
    assert!(first(&r[2]).contains("b.txt"), "{}", first(&r[2]));
    // a.txt and b.txt each match two distinct words (file + read_file): ties keep newest first
    assert_eq!(r[3]["filter"], "matched");
}
