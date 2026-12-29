use serde_json::{json, Value};
use soulsteads_harness::goal::WorkboardGoalConfig;
use soulsteads_harness::instructions::sha256_hex;
use soulsteads_harness::journal::{
    goals::{Binding, Disposition, Resource},
    Journal, Record, SessionIdentity, SessionStore,
};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output};

const SESSION: &str = "37c8c53a-f5ad-4355-b07a-91185520d94d";
const RUN: &str = "cd567410-923d-467c-8475-dda30ad8d7f5";
const GOAL: &str = "4a0b8b5b-283f-447d-a815-56617db573a6";
const CHILD: &str = "78e4b060-0e39-4f43-80db-ce734fe1ca05";
const ATTEMPT: &str = "df5aefd3-1305-476b-8533-8663d8911c37";
const PRIVATE: &str = "<script>private test text</script>\u{1b}[0m";

struct Fixture {
    _dir: tempfile::TempDir,
    config: PathBuf,
    home: PathBuf,
    store: SessionStore,
    journal: Journal,
}

impl Fixture {
    fn new(deadline_ms: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("state");
        let store = SessionStore::new(&home, "fixture");
        let config = dir.path().join("agent.toml");
        let workboard = WorkboardGoalConfig {
            url: "http://127.0.0.1:1".into(),
            viewer_key_env: "TEST_VIEWER_KEY".into(),
            project: "QA".into(),
            epic: "QA-1".into(),
            created_at: 42,
            worker: "fixture-worker".into(),
            wait_for_review: false,
            delegate_group: false,
            writer_mcp_server: None,
            writer_origin: None,
            artifact_paths: vec![],
            independent_reviewer: None,
            checkpoints: None,
        };
        let settings = format!(
            "[agent]\nid = \"fixture\"\ninstructions = \"Synthetic goal inspection\"\n\
             [provider]\nkind = \"openai-compat\"\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"fixture\"\n\
             [goal]\n{}",
            toml::to_string(&workboard).unwrap()
        );
        fs::write(&config, settings).unwrap();
        let mut journal = store
            .create(
                SESSION,
                &SessionIdentity {
                    provider: "openai-compat".into(),
                    endpoint_sha256: "a".repeat(64),
                    model: "fixture".into(),
                    system_sha256: "b".repeat(64),
                    instructions: vec![],
                    workspace: None,
                    tools: vec![],
                },
            )
            .unwrap();
        journal
            .append(&Record::GoalBound {
                binding: Binding {
                    version: 1,
                    goal_id: GOAL.into(),
                    verifier_sha256: sha256_hex(workboard.identity().as_bytes()),
                    deadline_ms,
                    max_requests: 3,
                    max_tools: 5,
                },
            })
            .unwrap();
        Self {
            _dir: dir,
            config,
            home,
            store,
            journal,
        }
    }

    fn append(&mut self, record: Record) {
        self.journal.append(&record).unwrap();
    }

    fn read(&self, format: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .env_clear()
            .arg("--config")
            .arg(&self.config)
            .arg("--home")
            .arg(&self.home)
            .args(["goal-status", SESSION])
            .args(format)
            .output()
            .unwrap()
    }

    fn view(&self, format: &str) -> String {
        let output = self.read(&["--format", format]);
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty());
        String::from_utf8(output.stdout).unwrap()
    }

    fn journal_bytes(&self) -> Vec<u8> {
        fs::read(self.store.path(SESSION).unwrap()).unwrap()
    }
}

#[test]
fn local_views_keep_exact_goal_and_safe_facts_across_fresh_reads() {
    let mut fixture = Fixture::new(soulsteads_harness::events::now_ms() as u64 + 300_000);
    let lock = fixture.store.lock(SESSION).unwrap();
    fixture.append(Record::RunStarted {
        run_id: RUN.into(),
        system_sha256: "b".repeat(64),
    });
    fixture.append(Record::UserMessage {
        run_id: RUN.into(),
        content: PRIVATE.into(),
        images: vec![],
        a2a: None,
    });
    fixture.append(Record::GoalReserved {
        resource: Resource::ModelRequest,
        ordinal: 1,
    });
    fixture.append(Record::GoalDecision {
        run_id: RUN.into(),
        decision: "wait".into(),
        feedback: Some(format!("goal_awaiting_review: {PRIVATE}")),
    });
    fixture.append(Record::GoalDisposition {
        disposition: Disposition::Waiting,
        revision: 1,
        reason: None,
    });
    let before = fixture.journal_bytes();
    let waiting = fixture.view("html");
    assert!(waiting.contains("<h1>Waiting</h1>"));
    assert!(waiting.contains("Held when sampled"));
    assert!(waiting.contains("Independent Workboard reviewer"));
    assert!(waiting.contains("upcoming at capture"));
    assert!(waiting.contains("2 unreserved of 3 · 1 reserved"));
    assert!(waiting.contains("Historical snapshot"));
    assert!(waiting.contains(RUN));
    assert!(waiting.contains(GOAL));
    assert!(!waiting.contains("private test text"));
    assert!(!waiting.contains("<script"));
    assert_eq!(before, fixture.journal_bytes());
    let original_json = fixture.read(&[]);
    assert!(original_json.status.success());
    assert_eq!(
        original_json.stdout,
        fixture.read(&["--format", "json"]).stdout
    );
    let json: Value = serde_json::from_slice(&original_json.stdout).unwrap();
    assert_eq!(json["type"], "durable_goal_status");
    assert_eq!(json["version"], 1);
    assert_eq!(json["goal_id"], GOAL);
    assert_eq!(json["disposition"], "waiting");

    let correction = Record::GoalEvidence {
        observation: serde_json::from_value(json!({
            "revisions": {"QA-1": [5, "in_review"]},
            "last_step": ["QA-1", 5]
        }))
        .unwrap(),
    };
    fixture.append(correction.clone());
    fixture.append(correction);
    let correction = fixture.view("html");
    assert!(correction.contains("<h1>Waiting</h1>"));
    assert!(correction.contains("<dt>Latest recorded Workboard issue</dt><dd>QA-1 · revision 5 · in review · correction selected at this revision</dd>"));
    assert!(correction.contains("the owner must confirm progress before further work"));
    assert_eq!(correction.matches("Correction requested").count(), 1);

    fixture.append(Record::GoalEvidence {
        observation: serde_json::from_value(json!({
            "revisions": {"QA-1": [7, "in_review"]},
            "last_step": ["QA-1", 5]
        }))
        .unwrap(),
    });
    let replacement = fixture.view("text");
    assert!(
        replacement.contains("Latest recorded Workboard issue: QA-1 · revision 7 · in review\n")
    );
    assert!(!replacement.contains("correction selected at this revision"));
    assert_eq!(replacement.matches("Correction requested").count(), 1);

    fixture.append(Record::ChildStarted {
        group_id: None,
        role: Some("reviewer".into()),
        parent_session: SESSION.into(),
        parent_attempt: ATTEMPT.into(),
        task_id: CHILD.into(),
        child_session: CHILD.into(),
        child_agent: PRIVATE.into(),
        home: PRIVATE.into(),
        workspace: PRIVATE.into(),
        requests_remaining: 2,
        tools_remaining: 5,
        deadline_ms: 1234,
    });
    fixture.append(Record::ChildFinished {
        parent_attempt: ATTEMPT.into(),
        task_id: CHILD.into(),
        result: json!({"child_status":"completed","effects_unknown":false,"summary":PRIVATE}),
    });
    fixture.append(Record::RunFinished {
        run_id: RUN.into(),
        status: "completed".into(),
        reason: Some(format!("goal_verified_done: {PRIVATE}")),
        provider_failure: None,
        context_limit: None,
    });
    fixture.append(Record::GoalDisposition {
        disposition: Disposition::Verified,
        revision: 2,
        reason: None,
    });
    drop(lock);
    let after = fixture.journal_bytes();
    for format in ["text", "html"] {
        let verified = fixture.view(format);
        assert_eq!(verified.matches("Correction requested").count(), 1);
        assert!(verified.contains("Workboard revision 5"));
        assert!(verified.contains("Child outcome recorded"));
        assert!(verified.contains("Local reviewer"));
        assert!(verified.contains("Independent approval recorded"));
        assert!(verified.contains("Absent when sampled"));
        assert!(verified.contains("reviewer identity and submission details are unavailable"));
        assert!(!verified.contains("private test text"));
    }
    let settings = fs::read_to_string(&fixture.config).unwrap();
    fs::write(
        &fixture.config,
        settings.replace("fixture-worker", "other-worker"),
    )
    .unwrap();
    let unmatched = fixture.view("text");
    assert!(unmatched.contains("original verification scope is unavailable"));
    assert!(unmatched.contains("Recorded verifier scope: Original verifier binding unavailable"));
    assert!(!unmatched.contains("QA-1"));
    assert!(!unmatched.contains("other-worker"));
    assert!(!unmatched.contains("Correction requested"));
    assert_eq!(after, fixture.journal_bytes());
    assert!(!waiting.contains("Correction requested"));
}

#[test]
fn rich_text_watch_reports_changes_without_replaying_or_duplicate_snapshots() {
    use std::io::{BufRead, BufReader, Read};
    use std::process::Stdio;
    use std::time::Duration;

    let mut fixture = Fixture::new(soulsteads_harness::events::now_ms() as u64 + 300_000);
    fixture.append(Record::GoalDisposition {
        disposition: Disposition::Waiting,
        revision: 1,
        reason: None,
    });
    let unchanged = fixture.journal_bytes();
    let idle = fixture.read(&["--format", "text", "--watch-secs", "1"]);
    assert!(idle.status.success(), "{idle:?}");
    let idle = String::from_utf8(idle.stdout).unwrap();
    assert_eq!(
        idle.matches("Harness goal inspection · Waiting").count(),
        1,
        "{idle}"
    );
    assert_eq!(fixture.journal_bytes(), unchanged);
    let html = fixture.read(&["--format", "html", "--watch-secs", "1"]);
    assert!(!html.status.success(), "HTML remains a static snapshot");

    // A fresh CLI process follows the original local journal while the writer
    // records the terminal disposition. Only the fixture owns the write.
    let lock = fixture.store.lock(SESSION).unwrap();
    let mut watcher = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .env_clear()
        .arg("--config")
        .arg(&fixture.config)
        .arg("--home")
        .arg(&fixture.home)
        .args([
            "goal-status",
            SESSION,
            "--format",
            "text",
            "--watch-secs",
            "5",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stream = BufReader::new(watcher.stdout.take().unwrap());
    let mut first = String::new();
    assert_ne!(stream.read_line(&mut first).unwrap(), 0);
    assert!(
        first.contains("Harness goal inspection · Waiting"),
        "{first}"
    );
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(fixture.journal_bytes(), unchanged);
    fixture.append(Record::GoalDisposition {
        disposition: Disposition::Verified,
        revision: 2,
        reason: None,
    });
    let expected = fixture.journal_bytes();
    stream.read_to_string(&mut first).unwrap();
    assert!(watcher.wait().unwrap().success(), "{first}");
    assert_eq!(
        first.matches("Harness goal inspection · Waiting").count(),
        1,
        "{first}"
    );
    assert_eq!(
        first.matches("Harness goal inspection · Verified").count(),
        1,
        "{first}"
    );
    assert!(
        first.contains("Terminal · this goal cannot start further work"),
        "{first}"
    );
    assert_eq!(fixture.journal_bytes(), expected);
    drop(lock);
}

#[test]
fn a_partial_tail_is_a_coverage_gap_and_stays_on_disk() {
    let mut fixture = Fixture::new(1234);
    fixture.append(Record::RunStarted {
        run_id: RUN.into(),
        system_sha256: "b".repeat(64),
    });
    let path = fixture.store.path(SESSION).unwrap();
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(b"{\"kind\":\"goal_disposition").unwrap();
    let before = fixture.journal_bytes();
    let view = fixture.view("text");
    assert!(view.contains("Run state: Unavailable with incomplete coverage"));
    assert!(view.contains("Some journal records were omitted from this snapshot."));
    assert!(view.contains("Absent when sampled"));
    assert!(view.contains("Generate a fresh snapshot"));
    assert!(
        view.contains("Reservations in the available records. Remaining budget is unavailable.")
    );
    assert!(view.contains("Execution eligibility: Unavailable with incomplete coverage."));
    assert!(view.contains("1970-01-01 00:00:01.234 UTC · passed at capture"));
    assert!(!view.contains("Verified"));
    assert_eq!(before, fixture.journal_bytes());
    assert!(!path.with_extension("lock").exists());
}

#[test]
fn incomplete_snapshots_keep_verification_after_an_interior_gap_or_torn_tail() {
    use soulsteads_harness::journal::evidence::{MAX_RECORD_BYTES, MAX_SCAN_BYTES};

    for oversized_interior in [false, true] {
        let mut fixture = Fixture::new(1234);
        if oversized_interior {
            fixture.append(Record::UserMessage {
                run_id: RUN.into(),
                content: "PRIVATE_OVERSIZED_MESSAGE".repeat(MAX_RECORD_BYTES / 25 + 1),
                images: vec![],
                a2a: None,
            });
        }
        fixture.append(Record::GoalEvidence {
            observation: serde_json::from_value(json!({"revisions": {"QA-1": [6, "done"]}}))
                .unwrap(),
        });
        fixture.append(Record::GoalDisposition {
            disposition: Disposition::Verified,
            revision: 1,
            reason: None,
        });
        let path = fixture.store.path(SESSION).unwrap();
        if oversized_interior {
            let bytes = fixture.journal_bytes();
            assert!(bytes.len() < MAX_SCAN_BYTES);
            let records: Vec<_> = bytes
                .split(|&byte| byte == b'\n')
                .filter(|record| !record.is_empty())
                .collect();
            let oversized = records
                .iter()
                .position(|line| line.len() > MAX_RECORD_BYTES)
                .unwrap();
            let record: Value = serde_json::from_slice(records[oversized]).unwrap();
            assert_eq!(record["kind"], "user_message");
            assert!(oversized > 0 && oversized + 2 < records.len());
            assert_eq!(bytes.last(), Some(&b'\n'));
        } else {
            let complete = fixture.view("html");
            assert!(complete.contains("<h1>Verified</h1>"));
            assert!(complete.contains(
                "<dt>Latest recorded Workboard issue</dt><dd>QA-1 · revision 6 · closed</dd>"
            ));
            let mut file = OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(b"{\"kind\":\"unfinished").unwrap();
        }

        let before = fixture.journal_bytes();
        let html = fixture.view("html");
        assert!(html.contains("<h1>Incomplete snapshot</h1>"));
        assert!(html.contains(
            "<dt>Workboard issue in available records</dt><dd>QA-1 · revision 6 · closed</dd>"
        ));
        assert!(html.contains(
            "<dt>Verification in available records</dt><dd>Independent approval recorded."
        ));
        assert!(html
            .contains("<dt>Execution eligibility</dt><dd>Unavailable with incomplete coverage."));
        let text = fixture.view("text");
        assert!(text.contains("Harness goal inspection · Incomplete snapshot"));
        assert!(text.contains("Verification in available records: Independent approval recorded."));
        for rendered in [&html, &text] {
            assert!(rendered.contains("Some journal records were omitted from this snapshot."));
            assert!(rendered.contains("Last goal disposition in the available records: Verified."));
            assert!(rendered.contains(
                "Reservations in the available records. Remaining budget is unavailable."
            ));
            assert!(rendered.contains("Activity shown here comes from the available records."));
            for unsupported in [
                "prefix",
                "partial tail",
                "scan limit",
                "Later records",
                "unreserved",
                "PRIVATE_OVERSIZED_MESSAGE",
            ] {
                assert!(!rendered.contains(unsupported), "{unsupported}");
            }
        }
        let json: Value = serde_json::from_slice(&fixture.read(&[]).stdout).unwrap();
        assert_eq!(json["version"], 1);
        assert_eq!(json["disposition"], "verified");
        assert_eq!(before, fixture.journal_bytes());
    }
}

#[test]
fn an_owner_readback_replaces_the_wait_reason_without_a_new_run() {
    for (disposition, board_cancelled) in [
        (Disposition::Verified, false),
        (Disposition::Cancelled, false),
        (Disposition::Blocked, false),
        (Disposition::Blocked, true),
    ] {
        let mut fixture = Fixture::new(1234);
        fixture.append(Record::RunStarted {
            run_id: RUN.into(),
            system_sha256: "b".repeat(64),
        });
        fixture.append(Record::GoalReserved {
            resource: Resource::ModelRequest,
            ordinal: 1,
        });
        fixture.append(Record::RunFinished {
            run_id: RUN.into(),
            status: "blocked".into(),
            reason: Some(format!("goal_awaiting_review: {PRIVATE}")),
            provider_failure: None,
            context_limit: None,
        });
        fixture.append(Record::GoalDisposition {
            disposition: Disposition::Waiting,
            revision: 1,
            reason: None,
        });
        assert!(fixture.view("text").contains(
            "Execution eligibility: Deadline passed · this goal cannot start further work."
        ));
        let expected_reason = match disposition {
            Disposition::Verified => {
                fixture.append(Record::GoalEvidence {
                    observation: serde_json::from_value(json!({"revisions":{"QA-1":[6,"done"]}}))
                        .unwrap(),
                });
                "The bound verifier recorded completion."
            }
            Disposition::Cancelled => "Harness cancellation was recorded.",
            Disposition::Blocked if board_cancelled => {
                fixture.append(Record::GoalEvidence {
                    observation: serde_json::from_value(
                        json!({"revisions":{"QA-1":[5,"canceled"]}}),
                    )
                    .unwrap(),
                });
                "Workboard cancellation was recorded."
            }
            Disposition::Blocked => {
                fixture.append(Record::GoalDecision {
                    run_id: String::new(),
                    decision: "readback".into(),
                    feedback: Some(format!("goal_evidence_unavailable: {PRIVATE}")),
                });
                "Required verifier evidence was unavailable."
            }
            _ => unreachable!(),
        };
        fixture.append(Record::GoalDisposition {
            disposition,
            revision: 2,
            reason: None,
        });
        let before = fixture.journal_bytes();
        let text = fixture.view("text");
        let html = fixture.view("html");
        assert!(text.contains(&format!("Recorded reason: {expected_reason}")));
        assert!(html.contains(&format!(
            "<dt>Recorded reason</dt><dd>{expected_reason}</dd>"
        )));
        assert!(text.contains("Run state: Run end recorded"));
        assert!(text.contains("Run result · blocked. Awaiting independent review or closure."));
        assert!(html.contains("Run result · blocked. Awaiting independent review or closure."));
        assert!(text.contains("1970-01-01 00:00:01.234 UTC · passed at capture"));
        assert!(text.contains("2 unreserved of 3 · 1 reserved"));
        assert!(!text.contains("private test text"));
        assert!(!html.contains("private test text"));
        if disposition == Disposition::Verified {
            assert!(text.contains("Next action: Read the independently approved Workboard report."));
            assert!(!text.contains("check current file bytes"));
        }
        if disposition == Disposition::Cancelled || board_cancelled {
            let default = fixture.read(&[]);
            assert_eq!(default.stdout, fixture.read(&["--format", "json"]).stdout);
            let status: Value = serde_json::from_slice(&default.stdout).unwrap();
            assert_eq!(
                status["reason"],
                if board_cancelled {
                    "goal_canceled"
                } else {
                    "goal_cancelled"
                }
            );
            assert!(status["next_action"]
                .as_str()
                .unwrap()
                .contains("cancellation"));
        }
        assert_eq!(before, fixture.journal_bytes());
    }
}

#[test]
fn disconnected_goal_inspection_preserves_same_session_recovery_without_writes() {
    for disposition in [Disposition::Waiting, Disposition::Blocked] {
        let mut fixture = Fixture::new(soulsteads_harness::events::now_ms() as u64 + 300_000);
        fixture.append(Record::RunStarted {
            run_id: RUN.into(),
            system_sha256: "b".repeat(64),
        });
        fixture.append(Record::GoalReserved {
            resource: Resource::ModelRequest,
            ordinal: 1,
        });
        fixture.append(Record::GoalDecision {
            run_id: RUN.into(),
            decision: "readback".into(),
            feedback: Some("acp_transport_disconnected".into()),
        });
        fixture.append(Record::GoalDisposition {
            disposition,
            revision: 1,
            reason: None,
        });
        fixture.append(Record::RunFinished {
            run_id: RUN.into(),
            status: "cancelled".into(),
            reason: Some("acp_transport_disconnected".into()),
            provider_failure: None,
            context_limit: None,
        });

        let before = fixture.journal_bytes();
        let reason = "The ACP connection ended before the Workboard goal finished.";
        let action = "Check Workboard for uncertain effects, reconnect to this ACP session, and send /retry to recover the recorded submission.";
        for format in ["text", "html"] {
            let view = fixture.view(format);
            assert!(view.contains(reason), "{format}: {view}");
            assert!(view.contains(action), "{format}: {view}");
        }
        let json: Value = serde_json::from_str(&fixture.view("json")).unwrap();
        assert_eq!(json["reason"], "acp_transport_disconnected");
        assert_eq!(json["next_action"], action);
        assert_eq!(before, fixture.journal_bytes());
        fixture.append(Record::GoalDisposition {
            disposition: Disposition::Cancelled,
            revision: 2,
            reason: None,
        });
        let text = fixture.view("text");
        assert!(text.contains("Recorded reason: Harness cancellation was recorded."));
        assert!(!text.contains(action));
    }
}
