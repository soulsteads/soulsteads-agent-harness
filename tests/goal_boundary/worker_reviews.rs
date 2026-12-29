use super::*;
use soulsteads_harness::journal::{Record, SessionStore};

struct Fixture {
    _dir: tempfile::TempDir,
    board: Board,
    model: FakeServer,
    cli: WorkerCli,
    workspace: std::path::PathBuf,
}

async fn fixture(ask_only: bool) -> Fixture {
    fixture_with_content(ask_only, "accepted").await
}

async fn fixture_with_content(ask_only: bool, content: &str) -> Fixture {
    let board = board(vec![current(epic("in_review", 2))]).await;
    let model = start(vec![
        ok(text_body("Await review.")),
        ok(calls_body(&[(
            "write-1",
            "write_file",
            &serde_json::json!({"path":"reviewed.txt", "content":content}).to_string(),
        )])),
        ok(text_body("Finished the reviewed fixture.")),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &model.url);
    if ask_only {
        setup.tools = &["write_file"];
    }
    setup.grants_extra = "approval = { write_file = 'ask' }";
    let cli = WorkerCli::seed(&board, &mut setup).await;
    let workspace = setup.workspace();
    assert!(cli
        .worker("enroll")
        .output()
        .await
        .unwrap()
        .status
        .success());
    board.seen.lock().unwrap().expected = worker_ready_goal_reads(3)
        .into_iter()
        .chain([current(epic("in_review", 4))])
        .collect();
    Fixture {
        _dir: dir,
        board,
        model,
        cli,
        workspace,
    }
}

fn pending_review(f: &Fixture) -> std::path::PathBuf {
    SessionStore::new(&f.cli.home, "tester")
        .inbox_dir(&f.cli.session)
        .unwrap()
        .with_extension("worker.review.json")
}

async fn start_reviewed(f: &Fixture) -> Child {
    let output = std::fs::File::create(f._dir.path().join("worker.log")).unwrap();
    f.cli
        .worker("run")
        .args(["--review", "--wait-seconds", "15"])
        .stdout(Stdio::from(output.try_clone().unwrap()))
        .stderr(Stdio::from(output))
        .spawn()
        .unwrap()
}

async fn review(f: &Fixture, child: &mut Child) -> Value {
    let pending = pending_review(f);
    let worker_log =
        || std::fs::read_to_string(f._dir.path().join("worker.log")).unwrap_or_default();
    // Wait for the durable offer before exercising a live review. A separate
    // test checks polling while the worker holds its admission lock.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!(
                    "worker exited before publishing a review for {}: {status}\n{}",
                    f.cli.session,
                    worker_log()
                );
            }
            if pending.try_exists().unwrap() {
                let out = f.cli.worker("review").output().await.unwrap();
                assert!(
                    out.status.success(),
                    "published review could not be read for {}: {out:?}\n{}",
                    f.cli.session,
                    worker_log()
                );
                return serde_json::from_slice(&out.stdout).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "worker did not publish a review for {}\n{}",
            f.cli.session,
            worker_log()
        )
    })
}
async fn decide(f: &Fixture, kind: &str, id: &str) -> Output {
    f.cli.worker(kind).arg(id).output().await.unwrap()
}
async fn finish(child: &mut Child) {
    tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn polling_before_a_review_is_published_does_not_contend_with_admission() {
    let f = fixture(true).await;
    let control = SessionStore::new(&f.cli.home, "tester")
        .inbox_dir(&f.cli.session)
        .unwrap()
        .with_extension("worker.control.lock");
    let admission = std::fs::File::open(control).unwrap();
    admission.try_lock().unwrap();
    let out = f.cli.worker("review").output().await.unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("no pending review"),
        "{out:?}"
    );
    assert!(!pending_review(&f).exists());
    assert_eq!(f.model.requests.lock().unwrap().len(), 1);
    assert!(!f.workspace.join("reviewed.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn ask_only_profile_needs_review_and_exact_one_time_approval() {
    let f = fixture(true).await;
    let no_review = f.cli.worker("run").output().await.unwrap();
    assert!(!no_review.status.success());
    assert!(String::from_utf8_lossy(&no_review.stdout).contains("--review"));
    assert_eq!(f.model.requests.lock().unwrap().len(), 1);
    let mut child = start_reviewed(&f).await;
    let offer = review(&f, &mut child).await;
    assert_eq!(offer["session_id"], f.cli.session);
    assert_eq!(offer["tool"], "write_file");
    assert!(offer["details"].as_str().unwrap().contains("reviewed.txt"));
    assert!(!f.workspace.join("reviewed.txt").exists());
    let id = offer["request"].as_str().unwrap();
    assert!(!decide(&f, "approve", &uuid::Uuid::new_v4().to_string())
        .await
        .status
        .success());
    let wrong_session = WorkerCli {
        home: f.cli.home.clone(),
        config: f.cli.config.clone(),
        session: uuid::Uuid::new_v4().to_string(),
    };
    assert!(!wrong_session
        .worker("approve")
        .arg(id)
        .output()
        .await
        .unwrap()
        .status
        .success());
    // Draining stops further admissions but preserves an already admitted decision.
    assert!(f
        .cli
        .worker("drain")
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert!(decide(&f, "approve", id).await.status.success());
    assert!(!decide(&f, "deny", id).await.status.success());
    finish(&mut child).await;
    assert_eq!(
        std::fs::read_to_string(f.workspace.join("reviewed.txt")).unwrap(),
        "accepted"
    );
    assert!(!decide(&f, "approve", id).await.status.success());
    let store = SessionStore::new(&f.cli.home, "tester");
    let records = store.records(&f.cli.session).unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r, Record::ToolAttempt { name, .. } if name == "write_file"))
            .count(),
        1
    );
    assert!(records.iter().any(|r| matches!(r, Record::ApprovalDecision { decision, source, .. } if decision == "allow" && source == "goal_worker_review")));
    assert_eq!(f.board.seen.lock().unwrap().requests.len(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn denial_and_cancelled_or_exited_worker_do_not_write() {
    let f = fixture(true).await;
    let mut child = start_reviewed(&f).await;
    let offer = review(&f, &mut child).await;
    let id = offer["request"].as_str().unwrap();
    assert!(f
        .cli
        .worker("drain")
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert!(decide(&f, "deny", id).await.status.success());
    assert!(!decide(&f, "approve", id).await.status.success());
    finish(&mut child).await;
    assert!(!f.workspace.join("reviewed.txt").exists());
    let records = SessionStore::new(&f.cli.home, "tester")
        .records(&f.cli.session)
        .unwrap();
    assert!(records.iter().any(|r| matches!(r, Record::ApprovalDecision { decision, source, .. } if decision == "deny" && source == "goal_worker_review")));

    let f = fixture(true).await;
    let mut child = start_reviewed(&f).await;
    let offer = review(&f, &mut child).await;
    let id = offer["request"].as_str().unwrap();
    assert!(f
        .cli
        .worker("cancel")
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert!(!decide(&f, "approve", id).await.status.success());
    finish(&mut child).await;
    assert!(!decide(&f, "approve", id).await.status.success());
    assert!(!f.workspace.join("reviewed.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_offer_and_replaced_workspace_are_never_authorized() {
    let f = fixture(true).await;
    let mut child = start_reviewed(&f).await;
    let offer = review(&f, &mut child).await;
    let pending = pending_review(&f);
    let id = offer["request"].as_str().unwrap();
    let mut raw: Value = serde_json::from_slice(&std::fs::read(&pending).unwrap()).unwrap();
    raw["details"] = "changed details".into();
    std::fs::write(&pending, serde_json::to_vec(&raw).unwrap()).unwrap();
    assert!(!decide(&f, "approve", id).await.status.success());
    assert!(!f.workspace.join("reviewed.txt").exists());
    let _ = f.cli.worker("cancel").output().await;
    finish(&mut child).await;

    let f = fixture(true).await;
    let mut child = start_reviewed(&f).await;
    let offer = review(&f, &mut child).await;
    let id = offer["request"].as_str().unwrap();
    let old = f._dir.path().join("moved-workspace");
    std::fs::rename(&f.workspace, &old).unwrap();
    std::fs::create_dir(&f.workspace).unwrap();
    assert!(!decide(&f, "approve", id).await.status.success());
    assert!(!f.workspace.join("reviewed.txt").exists());
    assert!(!old.join("reviewed.txt").exists());
    let _ = f.cli.worker("cancel").output().await;
    finish(&mut child).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_review_worker_keeps_ask_fail_closed() {
    let f = fixture(false).await;
    let mut child = f.cli.start().await;
    // The ask operation must be denied without creating a pending review.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let records = SessionStore::new(&f.cli.home, "tester").records(&f.cli.session).unwrap();
            if records.iter().any(|r| matches!(r, Record::ApprovalDecision { decision, source, .. } if decision == "deny" && source == "no_approver")) { break; }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }).await.unwrap();
    assert!(!f
        .cli
        .worker("review")
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert!(!f.workspace.join("reviewed.txt").exists());
    let _ = f.cli.worker("drain").output().await;
    finish(&mut child).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mixed_profile_reviews_ask_write_without_broadening_grants() {
    let f = fixture(false).await;
    let mut child = start_reviewed(&f).await;
    let offer = review(&f, &mut child).await;
    let id = offer["request"].as_str().unwrap();
    assert_eq!(offer["tool"], "write_file");
    assert!(f
        .cli
        .worker("drain")
        .output()
        .await
        .unwrap()
        .status
        .success());
    let out = decide(&f, "approve", id).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    finish(&mut child).await;
    assert_eq!(
        std::fs::read_to_string(f.workspace.join("reviewed.txt")).unwrap(),
        "accepted"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn killed_worker_or_changed_profile_never_accepts_old_review() {
    let f = fixture(false).await;
    let mut child = start_reviewed(&f).await;
    let offer = review(&f, &mut child).await;
    let id = offer["request"].as_str().unwrap();
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    assert!(!f
        .cli
        .worker("review")
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert!(!decide(&f, "approve", id).await.status.success());
    assert!(!f.workspace.join("reviewed.txt").exists());
    assert!(pending_review(&f).is_file());
    {
        let mut board = f.board.seen.lock().unwrap();
        assert_eq!(board.requests, ["DEMO-1", "DEMO-1", "DEMO-2"]);
        assert_eq!(board.expected.len(), 1);
        // The remaining response observes the epic still in review. The
        // next poll sees an unavailable Workboard and stops the worker.
        board.expected.push_back((
            "DEMO-1",
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error":"fixture unavailable"}),
            None,
        ));
    }
    let restarted = f
        .cli
        .worker("run")
        .args(["--review", "--wait-seconds", "5"])
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&restarted.stdout);
    assert!(!restarted.status.success(), "{restarted:?}");
    assert!(stdout.contains("goal_awaiting_review:"), "{restarted:?}");
    assert!(
        stdout.contains("goal_evidence_unavailable:"),
        "{restarted:?}"
    );
    {
        let board = f.board.seen.lock().unwrap();
        assert_eq!(
            board.requests,
            ["DEMO-1", "DEMO-1", "DEMO-2", "DEMO-1", "DEMO-1"]
        );
        assert!(board.expected.is_empty());
    }
    assert!(!pending_review(&f).exists());
    assert!(!decide(&f, "approve", id).await.status.success());
    let records = SessionStore::new(&f.cli.home, "tester")
        .records(&f.cli.session)
        .unwrap();
    let attempt = offer["attempt_id"].as_str().unwrap();
    assert!(records.iter().any(|record| matches!(
        record,
        Record::ToolResult { attempt_id, status, .. }
            if attempt_id == attempt && status == "not_executed"
    )));
    assert!(!records.iter().any(|record| matches!(
        record,
        Record::ToolAttempt { attempt_id, .. } if attempt_id == attempt
    )));
    assert!(
        !f.workspace.join("reviewed.txt").exists(),
        "a stale review must never be replayed"
    );
    assert_eq!(
        f.model.requests.lock().unwrap().len(),
        2,
        "no new model dispatch after worker loss"
    );

    let f = fixture(false).await;
    let mut child = start_reviewed(&f).await;
    let offer = review(&f, &mut child).await;
    let id = offer["request"].as_str().unwrap();
    let original = std::fs::read_to_string(&f.cli.config).unwrap();
    std::fs::write(
        &f.cli.config,
        format!("{original}\n# changed after review\n"),
    )
    .unwrap();
    assert!(!decide(&f, "approve", id).await.status.success());
    assert!(!f.workspace.join("reviewed.txt").exists());
    let _ = f.cli.worker("cancel").output().await;
    finish(&mut child).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn competing_decisions_have_one_winner_and_private_review() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture(true).await;
    let mut child = start_reviewed(&f).await;
    let offer = review(&f, &mut child).await;
    let id = offer["request"].as_str().unwrap();
    let store = SessionStore::new(&f.cli.home, "tester");
    let pending = pending_review(&f);
    assert_eq!(
        std::fs::metadata(&pending).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let ordinary = f.cli.worker("status").output().await.unwrap();
    assert!(!String::from_utf8_lossy(&ordinary.stdout).contains("reviewed.txt"));
    assert!(f
        .cli
        .worker("drain")
        .output()
        .await
        .unwrap()
        .status
        .success());
    let (allow, deny) = tokio::join!(decide(&f, "approve", id), decide(&f, "deny", id));
    assert_ne!(
        allow.status.success(),
        deny.status.success(),
        "allow={allow:?}, deny={deny:?}, worker={}",
        std::fs::read_to_string(f._dir.path().join("worker.log")).unwrap_or_default()
    );
    finish(&mut child).await;
    assert_eq!(
        f.workspace.join("reviewed.txt").exists(),
        allow.status.success()
    );
    let records = store.records(&f.cli.session).unwrap();
    assert_eq!(records.iter().filter(|r| matches!(r, Record::ApprovalDecision { source, .. } if source == "goal_worker_review")).count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_review_is_denied_without_publishing_or_writing() {
    let f = fixture_with_content(true, &"x".repeat(9000)).await;
    let mut child = start_reviewed(&f).await;
    let store = SessionStore::new(&f.cli.home, "tester");
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let records = store.records(&f.cli.session).unwrap();
            if records.iter().any(|r| matches!(r, Record::ApprovalDecision { decision, source, .. } if decision == "deny" && source == "goal_worker_review")) { break; }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }).await.unwrap();
    assert!(!f
        .cli
        .worker("review")
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert!(!f.workspace.join("reviewed.txt").exists());
    let _ = f.cli.worker("drain").output().await;
    finish(&mut child).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn changing_checkpoint_policy_invalidates_existing_worker_enrollment() {
    let f = fixture(false).await;
    let old = std::fs::read_to_string(&f.cli.config).unwrap();
    std::fs::write(
        &f.cli.config,
        format!("{old}\n[goal.checkpoints]\ntrigger_bytes=4096\nmax_output_tokens=1024\n"),
    )
    .unwrap();
    let refused = f
        .cli
        .worker("run")
        .args(["--review", "--wait-seconds", "1"])
        .output()
        .await
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stdout).contains("policy changed"));
    assert_eq!(f.model.requests.lock().unwrap().len(), 1);
    assert!(!f.workspace.join("reviewed.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_valid_request_from_another_active_goal_cannot_authorize_this_one() {
    let first = fixture(true).await;
    let second = fixture(true).await;
    let mut first_child = start_reviewed(&first).await;
    let mut second_child = start_reviewed(&second).await;
    let first_offer = review(&first, &mut first_child).await;
    let second_offer = review(&second, &mut second_child).await;
    let first_id = first_offer["request"].as_str().unwrap();
    let second_id = second_offer["request"].as_str().unwrap();
    assert_ne!(first_offer["goal_id"], second_offer["goal_id"]);
    assert!(!decide(&second, "approve", first_id).await.status.success());
    assert!(!decide(&first, "approve", second_id).await.status.success());
    assert!(!first.workspace.join("reviewed.txt").exists());
    assert!(!second.workspace.join("reviewed.txt").exists());
    assert!(first
        .cli
        .worker("cancel")
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert!(second
        .cli
        .worker("cancel")
        .output()
        .await
        .unwrap()
        .status
        .success());
    finish(&mut first_child).await;
    finish(&mut second_child).await;
    assert!(!first.workspace.join("reviewed.txt").exists());
    assert!(!second.workspace.join("reviewed.txt").exists());
}
