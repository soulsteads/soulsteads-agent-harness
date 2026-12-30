//! Operator workflow across fresh CLI processes, including loss of the worker.
mod common;
use common::{calls_body, ok, rec, start, start_with_response_gate, text_body, Setup, Step};
use serde_json::{json, Value};
use soulsteads_harness::{
    background::QUESTION_TOOL,
    journal::{Record, SessionStore},
};
use std::{
    os::unix::fs::{MetadataExt, PermissionsExt},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
};

const BIN: &str = env!("CARGO_BIN_EXE_soulsteads-harness");
const WRITE: &str = r#"{"path":"receipt.txt","content":"PRIVATE-CONTENT"}"#;
const ASK: &str =
    r#"{"question":"Which fixture layout should I use?","choices":["Compact","Detailed"]}"#;

fn fixture<'a>(dir: &'a std::path::Path, url: &'a str) -> Setup<'a> {
    let mut setup = Setup::new(dir, url);
    setup.grants_extra = r#"approval = {write_file = "ask"}"#;
    setup.limits = "deadline_secs=30";
    setup
}

fn command(setup: &Setup<'_>) -> Command {
    let mut cmd = local_command(setup);
    cmd.arg("background");
    cmd
}

fn local_command(setup: &Setup<'_>) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.arg("--config")
        .arg(setup.config_path())
        .arg("--home")
        .arg(setup.home())
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .kill_on_drop(true);
    cmd
}

async fn work(setup: &Setup<'_>, args: &[&str]) -> Value {
    let output = local_command(setup)
        .args(["work", "--json"])
        .args(args)
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

async fn cli(setup: &Setup<'_>, args: &[&str], success: bool) -> Value {
    let output = tokio::time::timeout(Duration::from_secs(15), command(setup).args(args).output())
        .await
        .unwrap_or_else(|_| panic!("timed out: {args:?}"))
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        output.status.success(),
        success,
        "{args:?}: {text} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_str(&text).unwrap_or_else(|_| panic!("expected one receipt: {text}"))
}

async fn launch(setup: &Setup<'_>) -> String {
    let response = cli(setup, &["start", "PRIVATE-INSTRUCTION"], true).await;
    assert_eq!(response["status"], "accepted");
    response["id"].as_str().unwrap().to_owned()
}

async fn wait(setup: &Setup<'_>, id: &str) -> Value {
    cli(setup, &["wait", id, "--seconds", "8", "--result"], true).await
}

fn folder(setup: &Setup<'_>, id: &str) -> std::path::PathBuf {
    setup
        .home()
        .join("agents")
        .join(setup.agent)
        .join("background")
        .join(id)
}

fn ask() -> Step {
    ok(calls_body(&[("write", "write_file", WRITE)]))
}

fn worker(setup: &Setup<'_>, id: &str) -> Child {
    command(setup)
        .args(["worker", id])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

fn launch_record(setup: &Setup<'_>, id: &str) -> Value {
    json!({"id":id,"task":"start","agent":setup.agent,
           "source_sha256":setup.loaded().source_sha256,"session":null})
}

async fn worker_exits(worker: &mut Child) -> bool {
    tokio::time::timeout(Duration::from_secs(10), worker.wait())
        .await
        .expect("worker should exit")
        .unwrap()
        .success()
}

#[tokio::test]
async fn work_reports_live_detached_states_without_disclosing_or_changing_work() {
    let (server, received, release) = start_with_response_gate(
        vec![
            ok(calls_body(&[("private-call", QUESTION_TOOL, ASK)])),
            ask(),
            ok(text_body("finished")),
        ],
        0,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut s = fixture(tmp.path(), &server.url);
    s.tools = &[QUESTION_TOOL, "write_file"];
    let accepted = cli(
        &s,
        &["start", "--label", "PRIVATE-LABEL", "PRIVATE-INSTRUCTION"],
        true,
    )
    .await;
    let id = accepted["id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(5), received)
        .await
        .unwrap()
        .unwrap();
    let running = work(&s, &[]).await;
    assert_eq!(running["version"], 1);
    assert_eq!(running["limited"], false);
    let rows = running["work"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{running}");
    let row = &rows[0];
    assert_eq!(row["status"], "running");
    assert_eq!(row["task_id"], id);
    assert_eq!(row["evidence"], "live_worker_and_journal");
    assert_eq!(row["last_recorded_action"], "run_started");
    assert_eq!(row["active_tools"], json!([]));
    assert!(row["last_prompt_tokens"].is_null());
    assert_eq!(row["next_action"], json!(["background", "status", id]));
    let sid = row["session_id"].as_str().unwrap();
    let status = cli(&s, &["status", id], true).await;
    assert_eq!(status["progress"]["run_id"], row["run_id"]);
    release.send(()).unwrap();

    for (expected, last_action, inspect) in [
        ("needs_input", "tool_attempt_recorded", vec!["question", id]),
        (
            "needs_approval",
            "model_replied",
            vec!["status", id, "--review"],
        ),
    ] {
        assert_eq!(wait(&s, id).await["status"], expected);
        let original = std::fs::read(s.session_path(sid)).unwrap();
        let calls = server.requests.lock().unwrap().len();
        let report = work(&s, &[]).await;
        assert_eq!(report["work"].as_array().unwrap().len(), 1, "{report}");
        let row = &report["work"][0];
        assert_eq!(row["evidence"], "live_worker_and_journal");
        assert_eq!(row["status"], expected, "{report}");
        assert_eq!(row["last_recorded_action"], last_action);
        if expected == "needs_input" {
            assert_eq!(row["active_tools"], json!([QUESTION_TOOL]));
        } else {
            assert_eq!(row["active_tools"], json!([]));
        }
        assert_eq!(row["session_id"], sid);
        let action: Vec<_> = std::iter::once("background")
            .chain(inspect.iter().copied())
            .collect();
        assert_eq!(row["next_action"], json!(action));
        let human = local_command(&s).arg("work").output().await.unwrap();
        assert!(human.status.success(), "{human:?}");
        let human = String::from_utf8(human.stdout).unwrap();
        assert!(human.contains(&action.join(" ")), "{human}");
        for output in [report.to_string(), human] {
            for private in [
                "PRIVATE-LABEL",
                "PRIVATE-INSTRUCTION",
                "PRIVATE-CONTENT",
                "fixture layout",
                "Detailed",
                "private-call",
                "receipt.txt",
                s.workspace().to_str().unwrap(),
            ] {
                assert!(!output.contains(private), "{output}");
            }
        }
        let detail = cli(&s, &inspect, true).await;
        assert_eq!(std::fs::read(s.session_path(sid)).unwrap(), original);
        assert_eq!(server.requests.lock().unwrap().len(), calls);
        assert!(!s.workspace().join("receipt.txt").exists());
        if expected == "needs_input" {
            assert_eq!(detail["question"], "Which fixture layout should I use?");
            cli(
                &s,
                &["answer", id, detail["request"].as_str().unwrap(), "2"],
                true,
            )
            .await;
        } else {
            assert!(detail["review"].is_object(), "{detail}");
            cli(&s, &["cancel", id], true).await;
        }
    }
    assert_eq!(wait(&s, id).await["status"], "cancelled");
    assert_eq!(work(&s, &[]).await["work"], json!([]));
}

#[tokio::test]
async fn work_limits_exact_project_journal_rows_and_preserves_torn_bytes() {
    let server = start(vec![]).await;
    let tmp = tempfile::tempdir().unwrap();
    let s = fixture(tmp.path(), &server.url);
    let nested = s.workspace().join("other-project");
    std::fs::create_dir(&nested).unwrap();
    let sid = uuid::Uuid::new_v4().to_string();
    let goal_sid = uuid::Uuid::new_v4().to_string();
    let other = uuid::Uuid::new_v4().to_string();
    let run = uuid::Uuid::new_v4().to_string();
    let goal = uuid::Uuid::new_v4().to_string();
    let admitted = rec("run_admitted", json!({"run_id":run}));
    let journal = s.seed(&sid, std::slice::from_ref(&admitted));
    let goal_journal = s.seed(
        &goal_sid,
        &[
            rec("goal_bound", json!({"binding":{"version":1,"goal_id":goal,
                "verifier_sha256":"a".repeat(64),"deadline_ms":100,"max_requests":3,"max_tools":1}})),
            rec("goal_disposition", json!({"disposition":"waiting","revision":1,"reason":"independent_review"})),
        ],
    );
    // Real session headers store the canonical workspace, even when the CLI
    // is later given an alias such as macOS /var for /private/var.
    let canonical_nested = nested.canonicalize().unwrap();
    s.seed_with(&other, json!({"workspace":canonical_nested}), &[admitted]);
    let original = std::fs::read(&journal).unwrap();
    let goal_bytes = std::fs::read(&goal_journal).unwrap();
    let report = work(&s, &[]).await;
    assert_eq!(report["limited"], false, "{report}");
    let rows = report["work"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{report}");
    assert!(!report.to_string().contains(&other));
    let interrupted = rows.iter().find(|row| row["session_id"] == sid).unwrap();
    assert_eq!(interrupted["status"], "interrupted");
    assert_eq!(interrupted["last_recorded_action"], "run_admitted");
    assert_eq!(interrupted["task_id"], Value::Null);
    assert_eq!(interrupted["evidence"], "journal");
    assert_eq!(interrupted["next_action"], json!(["show", sid]));
    let goal_row = rows
        .iter()
        .find(|row| row["session_id"] == goal_sid)
        .unwrap();
    assert_eq!(goal_row["status"], "waiting_goal");
    assert_eq!(goal_row["goal_id"], goal);
    assert_eq!(goal_row["next_action"], json!(["goal-status", goal_sid]));
    for row in [interrupted, goal_row] {
        let args = row["next_action"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap());
        let output = local_command(&s).args(args).output().await.unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    let report = work(&s, &["--limit", "1"]).await;
    assert_eq!(report["limited"], true, "{report}");
    assert_eq!(report["work"].as_array().unwrap().len(), 1);
    let report = work(&s, &["--workspace", nested.to_str().unwrap()]).await;
    assert_eq!(report["work"].as_array().unwrap().len(), 1, "{report}");
    assert_eq!(report["work"][0]["session_id"], other);
    assert_eq!(std::fs::read(&journal).unwrap(), original);
    assert_eq!(std::fs::read(&goal_journal).unwrap(), goal_bytes);
    assert!(!journal.with_extension("lock").exists());
    assert!(!goal_journal.with_extension("lock").exists());

    let mut torn = original;
    torn.extend_from_slice(br#"{"kind":"tool_attempt","arguments":"PRIVATE-TAIL"#);
    std::fs::write(&journal, &torn).unwrap();
    let report = work(&s, &[]).await;
    assert_eq!(report["limited"], true);
    let row = report["work"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["session_id"] == sid)
        .unwrap();
    assert_eq!(row["status"], "journal_needs_inspection", "{report}");
    assert_eq!(row["next_action"], json!(["show", sid]));
    assert!(!report.to_string().contains("PRIVATE-TAIL"));
    assert_eq!(std::fs::read(&journal).unwrap(), torn);
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn work_names_built_in_skill_attempts_but_not_unknown_tools() {
    let tmp = tempfile::tempdir().unwrap();
    let s = fixture(tmp.path(), "http://127.0.0.1:1/v1");
    let sid = uuid::Uuid::new_v4().to_string();
    let run = uuid::Uuid::new_v4().to_string();
    let mut rows = vec![rec("run_admitted", json!({"run_id":run}))];
    for name in ["skill_activate", "skill_read", "PRIVATE-TOOL-NAME"] {
        let id = uuid::Uuid::new_v4().to_string();
        rows.push(rec(
            "assistant_message",
            json!({"run_id":run,"content":null,
            "tool_calls":[{"id":id,"name":name,"arguments":"{}"}],"attempt_ids":[id]}),
        ));
        rows.push(rec(
            "tool_attempt",
            json!({"run_id":run,"attempt_id":id,
            "call_id":id,"name":name,"arguments":"{}","effect":"read"}),
        ));
    }
    let journal = s.seed(&sid, &rows);
    let before = std::fs::read(&journal).unwrap();
    let store = SessionStore::new(&s.home(), s.agent);
    let guard = store.lock(&sid).unwrap();
    let report = work(&s, &[]).await;
    assert_eq!(report["work"][0]["status"], "active_run", "{report}");
    assert_eq!(
        report["work"][0]["active_tools"],
        json!(["skill_activate", "skill_read", "other"])
    );
    assert!(!report.to_string().contains("PRIVATE-TOOL-NAME"));
    drop(guard);
    assert_eq!(work(&s, &[]).await["work"][0]["active_tools"], json!([]));
    assert_eq!(std::fs::read(journal).unwrap(), before);
}

#[tokio::test]
async fn work_on_a_missing_home_needs_no_provider_credentials() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = fixture(tmp.path(), "http://127.0.0.1:1/v1");
    s.provider_extra = r#"api_key_env = "HARNESS_WORK_INVENTORY_TEST_MISSING_KEY""#;
    assert_eq!(
        work(&s, &[]).await,
        json!({"version":1,"limited":false,"work":[]})
    );
    assert!(!s.home().exists());
}

#[tokio::test]
async fn operator_choice_is_private_exact_and_never_approves_a_file_tool() {
    let server = start(vec![
        ok(calls_body(&[("question", QUESTION_TOOL, ASK)])),
        ask(),
        ok(text_body("finished")),
    ])
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut s = fixture(tmp.path(), &server.url);
    s.tools = &[QUESTION_TOOL, "write_file"];
    let id = launch(&s).await;
    let waiting = wait(&s, &id).await;
    assert_eq!(waiting["status"], "needs_input", "{waiting}");
    let listed = cli(&s, &["list"], true).await;
    let approval_view = cli(&s, &["status", &id, "--review"], true).await;
    for row in [&waiting, &listed, &approval_view] {
        assert!(!row.to_string().contains("fixture layout"));
        assert!(!row.to_string().contains("Detailed"));
    }

    let question = cli(&s, &["question", &id], true).await;
    assert_eq!(question["question"], "Which fixture layout should I use?");
    assert_eq!(
        question["choices"],
        json!([{"choice":1,"label":"Compact"}, {"choice":2,"label":"Detailed"}])
    );
    assert_eq!(question["session_id"], waiting["progress"]["session_id"]);
    assert_eq!(question["run_id"], waiting["progress"]["run_id"]);
    let request = question["request"].as_str().unwrap();
    let unrelated = uuid::Uuid::new_v4().to_string();
    cli(&s, &["approve", &id, request], false).await;
    cli(&s, &["deny", &id, request], false).await;
    cli(&s, &["answer", &id, request, "3"], false).await;
    cli(&s, &["answer", &id, &unrelated, "2"], false).await;
    cli(&s, &["answer", &unrelated, request, "2"], false).await;

    let pending = folder(&s, &id).join("question.json");
    let original = std::fs::read(&pending).unwrap();
    assert_eq!(pending.metadata().unwrap().permissions().mode() & 0o077, 0);
    let mut changed: Value = serde_json::from_slice(&original).unwrap();
    changed["prompt"]["choices"][1] = "Changed".into();
    std::fs::write(&pending, changed.to_string()).unwrap();
    cli(&s, &["question", &id], false).await;
    cli(&s, &["answer", &id, request, "2"], false).await;
    std::fs::write(&pending, original).unwrap();

    s.instructions = "Changed profile.";
    cli(&s, &["question", &id], false).await;
    cli(&s, &["answer", &id, request, "2"], false).await;
    s.instructions = "Be brief.";
    let response = cli(&s, &["answer", &id, request, "2"], true).await;
    assert_eq!(response["status"], "answer_submitted");
    assert_eq!(response["choice"], 2);
    cli(&s, &["answer", &id, request, "1"], false).await;

    let waiting = wait(&s, &id).await;
    assert_eq!(waiting["status"], "needs_approval", "{waiting}");
    assert!(!s.workspace().join("receipt.txt").exists());
    let review = cli(&s, &["status", &id, "--review"], true).await;
    let write_request = review["review"]["request"].as_str().unwrap();
    cli(&s, &["answer", &id, write_request, "2"], false).await;
    cli(&s, &["approve", &id, write_request], true).await;
    assert_eq!(wait(&s, &id).await["status"], "completed");
    assert_eq!(
        std::fs::read(s.workspace().join("receipt.txt")).unwrap(),
        b"PRIVATE-CONTENT"
    );
    assert!(!pending.exists());
    let wire = server.requests.lock().unwrap();
    assert_eq!(wire.len(), 3);
    let next: Value = serde_json::from_str(&wire[1]).unwrap();
    assert!(next["messages"].as_array().unwrap().iter().any(|message| {
        message["role"] == "tool"
            && message["tool_call_id"] == "question"
            && message["content"] == r#"{"choice":2}"#
    }));
}

#[tokio::test]
async fn cancelling_a_pending_question_settles_the_attempt_without_an_answer() {
    let server = start(vec![ok(calls_body(&[("question", QUESTION_TOOL, ASK)]))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut s = fixture(tmp.path(), &server.url);
    s.tools = &[QUESTION_TOOL];
    s.grants_extra = "";
    let id = launch(&s).await;
    assert_eq!(wait(&s, &id).await["status"], "needs_input");
    let prompt = cli(&s, &["question", &id], true).await;
    let request = prompt["request"].as_str().unwrap();
    cli(&s, &["cancel", &id], true).await;
    let done = wait(&s, &id).await;
    assert_eq!(done["status"], "cancelled", "{done}");
    cli(&s, &["answer", &id, request, "1"], false).await;
    assert!(!folder(&s, &id).join("question.json").exists());
    assert!(!folder(&s, &id)
        .join(format!("answer-{request}.json"))
        .exists());
    let store = SessionStore::new(&s.home(), s.agent);
    let session = prompt["session_id"].as_str().unwrap();
    assert!(store.inspect(session).unwrap().dangling.is_empty());
    assert!(store.records(session).unwrap().iter().any(|record| {
        matches!(record, Record::ToolResult { attempt_id, status, content, .. }
            if attempt_id == prompt["attempt_id"].as_str().unwrap()
                && status == "cancelled" && content.contains("no choice was delivered"))
    }));
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn malformed_or_unequipped_questions_do_not_create_operator_requests() {
    let invalid =
        r#"{"question":"Choose a mode","choices":["Compact","Detailed"],"free_text":true}"#;
    for (tools, args, offered) in [
        (&[QUESTION_TOOL][..], invalid, true),
        (&["read_file"][..], ASK, false),
    ] {
        let server = start(vec![
            ok(calls_body(&[("question", QUESTION_TOOL, args)])),
            ok(text_body("finished")),
        ])
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let mut s = fixture(tmp.path(), &server.url);
        s.tools = tools;
        s.grants_extra = "";
        let id = launch(&s).await;
        assert_eq!(wait(&s, &id).await["status"], "completed");
        cli(&s, &["question", &id], false).await;
        assert!(!folder(&s, &id).join("question.json").exists());
        let requests = server.requests.lock().unwrap();
        let first: Value = serde_json::from_str(&requests[0]).unwrap();
        assert_eq!(
            first["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == QUESTION_TOOL),
            offered
        );
    }
}

#[tokio::test]
async fn a_background_run_only_publishes_four_operator_questions() {
    let mut replies: Vec<_> = (0..5)
        .map(|index| {
            ok(calls_body(&[(
                &format!("question_{index}"),
                QUESTION_TOOL,
                ASK,
            )]))
        })
        .collect();
    replies.push(ok(text_body("finished")));
    let server = start(replies).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut s = fixture(tmp.path(), &server.url);
    s.tools = &[QUESTION_TOOL];
    s.grants_extra = "";
    let id = launch(&s).await;
    for _ in 0..4 {
        assert_eq!(wait(&s, &id).await["status"], "needs_input");
        let question = cli(&s, &["question", &id], true).await;
        cli(
            &s,
            &["answer", &id, question["request"].as_str().unwrap(), "1"],
            true,
        )
        .await;
    }
    let done = wait(&s, &id).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["progress"]["tool_attempts"], 4);
    assert_eq!(done["progress"]["tool_denials"], 1);
    assert_eq!(server.requests.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn a_foreground_profile_grant_does_not_equip_the_operator_question_tool() {
    let server = start(vec![
        ok(calls_body(&[("question", QUESTION_TOOL, ASK)])),
        ok(text_body("finished")),
    ])
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut s = fixture(tmp.path(), &server.url);
    s.tools = &[QUESTION_TOOL];
    s.grants_extra = "";
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new(BIN)
            .arg("--config")
            .arg(s.config_path())
            .arg("--home")
            .arg(s.home())
            .args(["run", "Synthetic fixture instruction"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    let wire = server.requests.lock().unwrap();
    let first: Value = serde_json::from_str(&wire[0]).unwrap();
    assert!(first["tools"].is_null());
    assert_eq!(wire.len(), 2);
}

#[tokio::test]
async fn question_controls_cannot_be_written_through_the_file_workspace() {
    let server = start(vec![]).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut s = fixture(tmp.path(), &server.url);
    s.tools = &[QUESTION_TOOL, "write_file"];
    let inside_workspace = s.workspace().join("nested-harness-home");
    let output = Command::new(BIN)
        .arg("--config")
        .arg(s.config_path())
        .arg("--home")
        .arg(&inside_workspace)
        .args(["background", "start", "Synthetic fixture instruction"])
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains("workspace separate from the Harness home and profile"));
    assert!(!inside_workspace.exists());
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_late_worker_keeps_one_lease_when_the_launcher_closes_its_reader() {
    let server = start(vec![ok(text_body("late result"))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let s = fixture(tmp.path(), &server.url);
    let id = uuid::Uuid::new_v4().to_string();
    let record = launch_record(&s, &id).to_string();
    let mut child = worker(&s, &id);
    let mut input = child.stdin.take().unwrap();
    input.write_all(record.as_bytes()).await.unwrap();
    input.write_all(b"\n").await.unwrap();

    // The complete write can land just before the launcher times out. Hold
    // EOF until its acknowledgement reader has been closed.
    drop(child.stdout.take());
    assert_eq!(cli(&s, &["list"], true).await["tasks"], json!([]));
    drop(input);

    assert!(worker_exits(&mut child).await);
    let status = wait(&s, &id).await;
    assert_eq!(status["id"], id);
    assert_eq!(status["terminal"], true);
    assert_eq!(status["status"], "completed", "{status}");
    assert_eq!(status["result"], "late result");
    assert_eq!(status["progress"]["model_requests"], 1);
    let receipt = folder(&s, &id).join("finished.json");
    let original = std::fs::read(&receipt).unwrap();

    let mut duplicate = worker(&s, &id);
    duplicate
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{record}\n").as_bytes())
        .await
        .unwrap();
    assert!(!worker_exits(&mut duplicate).await);
    assert_eq!(std::fs::read(&receipt).unwrap(), original);
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_complete_json_body_without_the_handoff_delimiter_never_dispatches() {
    let server = start(vec![]).await;
    let tmp = tempfile::tempdir().unwrap();
    let s = fixture(tmp.path(), &server.url);
    let id = uuid::Uuid::new_v4().to_string();
    let mut child = worker(&s, &id);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(launch_record(&s, &id).to_string().as_bytes())
        .await
        .unwrap();
    assert!(!worker_exits(&mut child).await);
    assert!(!folder(&s, &id).exists());
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn detached_approval_is_scoped_one_time_and_resumes_original_history() {
    let server = start(vec![
        ask(),
        ok(text_body("PRIVATE-FINAL")),
        ok(text_body("continued")),
    ])
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let s = fixture(tmp.path(), &server.url);
    assert_eq!(cli(&s, &["list"], true).await["tasks"], json!([]));
    let id = launch(&s).await;
    let pending = wait(&s, &id).await;
    assert_eq!(pending["status"], "needs_approval", "{pending}");
    assert!(!pending.to_string().contains("PRIVATE-"));
    assert!(!s.workspace().join("receipt.txt").exists());
    let sid = pending["progress"]["session_id"].as_str().unwrap();
    let list = cli(&s, &["list", "--limit", "1"], true).await;
    assert_eq!(list["tasks"][0]["id"], id);
    assert!(!list.to_string().contains("PRIVATE-"));
    let review = cli(&s, &["status", &id, "--review"], true).await;
    let offer = &review["review"];
    assert!(offer["details"]
        .as_str()
        .unwrap()
        .contains("PRIVATE-CONTENT"));
    assert_eq!(offer["session_id"], sid);
    assert_eq!(offer["run_id"], pending["progress"]["run_id"]);
    let request = offer["request"].as_str().unwrap();
    let other = uuid::Uuid::new_v4().to_string();
    cli(&s, &["approve", &id, &other], false).await;
    cli(&s, &["approve", &other, request], false).await;
    for e in std::fs::read_dir(folder(&s, &id)).unwrap() {
        let md = e.unwrap().metadata().unwrap();
        assert_eq!(md.nlink(), 1);
        assert_eq!(md.permissions().mode() & 0o077, 0);
    }
    assert!(!s.workspace().join("receipt.txt").exists());
    let accepted = cli(&s, &["approve", &id, request], true).await;
    assert_eq!(accepted["status"], "decision_submitted");
    cli(&s, &["deny", &id, request], false).await;
    let done = wait(&s, &id).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["result"], "PRIVATE-FINAL");
    assert_eq!(done["progress"]["tool_attempts"], 1);
    assert_eq!(done["progress"]["tool_results"], 1);
    assert_eq!(done["progress"]["model_requests"], 2);
    assert_eq!(
        std::fs::read(s.workspace().join("receipt.txt")).unwrap(),
        b"PRIVATE-CONTENT"
    );
    assert!(!folder(&s, &id).join("pending.json").exists());
    let private = cli(&s, &["status", &id], true).await;
    assert!(!private.to_string().contains("PRIVATE-"));
    assert!(private["result"].is_null());
    cli(&s, &["approve", &id, request], false).await;
    cli(&s, &["cancel", &id], false).await;
    let bytes = std::fs::read(s.session_path(sid)).unwrap();
    let next = cli(&s, &["start", "--session", sid, "continue"], true).await;
    let more = wait(&s, next["id"].as_str().unwrap()).await;
    assert_eq!(more["status"], "completed", "{more}");
    assert_eq!(more["progress"]["session_id"], sid);
    assert_ne!(more["progress"]["run_id"], done["progress"]["run_id"]);
    assert!(std::fs::read(s.session_path(sid))
        .unwrap()
        .starts_with(&bytes));
    let calls = server.requests.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(calls[2].contains("PRIVATE-FINAL"));
}

#[tokio::test]
async fn denial_cancellation_and_timeout_never_allow_a_write() {
    for mode in ["deny", "cancel", "timeout"] {
        let server = start(vec![ask(), ok(text_body("declined"))]).await;
        let tmp = tempfile::tempdir().unwrap();
        let mut s = fixture(tmp.path(), &server.url);
        if mode == "timeout" {
            s.limits = "deadline_secs=2";
        }
        let id = launch(&s).await;
        assert_eq!(wait(&s, &id).await["status"], "needs_approval");
        let review = cli(&s, &["status", &id, "--review"], true).await;
        let request = review["review"]["request"].as_str().unwrap();
        let expected = match mode {
            "deny" => {
                cli(&s, &["deny", &id, request], true).await;
                "completed"
            }
            "cancel" => {
                cli(&s, &["cancel", &id], true).await;
                "cancelled"
            }
            _ => {
                tokio::time::sleep(Duration::from_millis(2200)).await;
                "timed_out"
            }
        };
        let row = wait(&s, &id).await;
        assert_eq!(row["status"], expected, "{mode} {row}");
        cli(&s, &["approve", &id, request], false).await;
        assert!(!s.workspace().join("receipt.txt").exists());
        let rows = std::fs::read_to_string(
            s.session_path(row["progress"]["session_id"].as_str().unwrap()),
        )
        .unwrap();
        assert!(!rows.contains("\"kind\":\"tool_attempt\""), "{mode}");
        assert_eq!(
            server.requests.lock().unwrap().len(),
            if mode == "deny" { 2 } else { 1 }
        );
    }
}

#[tokio::test]
async fn killed_worker_is_interrupted_and_old_review_cannot_be_applied() {
    let server = start(vec![ask()]).await;
    let tmp = tempfile::tempdir().unwrap();
    let s = fixture(tmp.path(), &server.url);
    let id = uuid::Uuid::new_v4().to_string();
    // Own a worker directly so this test can kill only its own process.
    let mut worker = worker(&s, &id);
    let launch = launch_record(&s, &id);
    worker
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{launch}\n").as_bytes())
        .await
        .unwrap();
    let mut lines = BufReader::new(worker.stdout.take().unwrap()).lines();
    assert_eq!(lines.next_line().await.unwrap().unwrap(), id);
    assert_eq!(wait(&s, &id).await["status"], "needs_approval");
    let review = cli(&s, &["status", &id, "--review"], true).await;
    let sid = review["progress"]["session_id"].as_str().unwrap();
    worker.kill().await.unwrap();
    let after = wait(&s, &id).await;
    assert_eq!(after["status"], "interrupted", "{after}");
    assert_eq!(after["terminal"], true);
    assert!(after["review"].is_null());
    let original = std::fs::read(s.session_path(sid)).unwrap();
    let report = work(&s, &[]).await;
    assert_eq!(report["work"].as_array().unwrap().len(), 1, "{report}");
    assert_eq!(report["work"][0]["status"], "interrupted");
    assert_eq!(report["work"][0]["evidence"], "stopped_worker_and_journal");
    assert_eq!(report["work"][0]["task_id"], id);
    assert_eq!(report["work"][0]["next_action"], json!(["show", sid]));
    // A different live lock holder cannot turn a stopped task into a live review.
    {
        let lock = std::fs::File::open(s.session_path(sid).with_extension("lock")).unwrap();
        lock.try_lock().unwrap();
        let report = work(&s, &[]).await;
        assert_eq!(
            report["work"][0]["status"], "receipt_unconfirmed",
            "{report}"
        );
        assert_eq!(report["work"][0]["evidence"], "stale_worker_receipt");
        assert_eq!(report["work"][0]["next_action"], json!(["show", sid]));
    }
    cli(
        &s,
        &[
            "approve",
            &id,
            review["review"]["request"].as_str().unwrap(),
        ],
        false,
    )
    .await;
    cli(&s, &["start", "--session", sid, "retry"], false).await;
    assert_eq!(std::fs::read(s.session_path(sid)).unwrap(), original);
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    assert!(!s.workspace().join("receipt.txt").exists());
}

#[tokio::test]
async fn background_cli_refuses_untrusted_receipt_aliases_and_oversized_decisions() {
    let content = "x".repeat(9000);
    let args = json!({"path":"receipt.txt","content":content}).to_string();
    let server = start(vec![
        ok(calls_body(&[("huge", "write_file", &args)])),
        ok(text_body("denied")),
    ])
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let s = fixture(tmp.path(), &server.url);
    cli(&s, &["start", "  "], false).await;
    let id = launch(&s).await;
    let status = wait(&s, &id).await;
    assert_eq!(status["status"], "completed", "{status}");
    assert_eq!(status["result"], "denied");
    assert!(!s.workspace().join("receipt.txt").exists());
    let receipt = folder(&s, &id).join("finished.json");
    let outside = tmp.path().join("outside.json");
    std::fs::hard_link(&receipt, &outside).unwrap();
    cli(&s, &["status", &id], false).await;
    std::fs::remove_file(&receipt).unwrap();
    std::os::unix::fs::symlink(&outside, &receipt).unwrap();
    cli(&s, &["status", &id], false).await;
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn steer_only_the_live_task_and_confirm_delivery_after_exit() {
    let server = start(vec![
        ask(),
        ok(text_body("updated")),
        ask(),
        ok(text_body("next")),
    ])
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let s = fixture(tmp.path(), &server.url);
    for label in [
        "",
        " title",
        "two\nlines",
        "\u{202e}invisible",
        &"a".repeat(81),
    ] {
        let error = cli(&s, &["start", "--label", label, "private"], false).await;
        assert!(error.to_string().contains("label"), "{error}");
    }
    assert_eq!(cli(&s, &["list"], true).await["tasks"], json!([]));
    let job = cli(&s, &["start", "--label", "Check receipts", "start"], true).await;
    let id = job["id"].as_str().unwrap();
    let row = wait(&s, id).await;
    assert_eq!(row["status"], "needs_approval");
    assert_eq!(row["label"], "Check receipts");
    assert_eq!(
        cli(&s, &["list"], true).await["tasks"][0]["label"],
        row["label"]
    );
    let sid = row["progress"]["session_id"].as_str().unwrap();
    cli(&s, &["steer", id, " "], false).await;
    cli(&s, &["steer", id, &"z".repeat(8193)], false).await;
    let queued = cli(&s, &["steer", id, "PRIVATE-CORRECTION"], true).await;
    assert_eq!(queued["status"], "queued");
    let correction = queued["followup_id"].as_str().unwrap();
    let queried = cli(&s, &["steer-status", id, correction], true).await;
    assert_eq!(queried["status"], "queued");
    assert!(!queried.to_string().contains("PRIVATE-"));
    let pending = cli(&s, &["status", id, "--review"], true).await;
    let request = pending["review"]["request"].as_str().unwrap();
    cli(&s, &["deny", id, request], true).await;
    let done = wait(&s, id).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["progress"]["tool_denials"], 1);
    assert_eq!(done["progress"]["tool_attempts"], 0);
    assert_eq!(done["progress"]["model_responses"], 2);
    assert_eq!(done["progress"]["usage_reports"], 1);
    assert_eq!(done["progress"]["reported_input_tokens"], 1);
    let delivered = cli(&s, &["steer-status", id, correction], true).await;
    assert_eq!(delivered["status"], "injected", "{delivered}");
    assert_eq!(delivered["source"], "journal");
    assert_eq!(
        server.requests.lock().unwrap()[1]
            .matches("PRIVATE-CORRECTION")
            .count(),
        1
    );
    let next = cli(&s, &["start", "--session", sid, "continue"], true).await;
    let next = next["id"].as_str().unwrap();
    assert_eq!(wait(&s, next).await["status"], "needs_approval");
    cli(&s, &["steer-status", next, correction], false).await;
    cli(&s, &["steer", id, "stale"], false).await;
    cli(&s, &["cancel", next], true).await;
    assert_eq!(wait(&s, next).await["status"], "cancelled");
    assert!(!s.workspace().join("receipt.txt").exists());
}

#[tokio::test]
async fn local_wait_expiry_is_not_cancellation_and_large_results_are_bounded() {
    let text = format!("\u{1b}[1m{}", "界".repeat(15_000));
    let server = start(vec![Step {
        delay_ms: 1850,
        ..ok(text_body(&text))
    }])
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let s = fixture(tmp.path(), &server.url);
    let id = launch(&s).await;
    let stream = command(&s)
        .args(["wait", &id, "--seconds", "1", "--follow", "--result"])
        .output()
        .await
        .unwrap();
    assert!(stream.status.success());
    let snapshots: Vec<Value> = String::from_utf8(stream.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(snapshots.len() >= 2, "{snapshots:?}");
    assert_eq!(snapshots.last().unwrap()["wait_expired"], true);
    assert!(snapshots
        .iter()
        .all(|row| row["terminal"] == false && row["id"] == id && row["result"].is_null()));
    let done = wait(&s, &id).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["result_truncated"], true);
    let answer = done["result"].as_str().unwrap();
    assert!(answer.len() <= 32 * 1024 && answer.len() >= 32 * 1024 - 3);
    assert!(!answer.contains('\u{1b}'));
    let journal =
        std::fs::read_to_string(s.session_path(done["progress"]["session_id"].as_str().unwrap()))
            .unwrap();
    assert!(journal.contains(&"界".repeat(15_000)));
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn changing_a_pending_review_invalidates_its_decision_code() {
    let server = start(vec![ask(), ok(text_body("refused"))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let s = fixture(tmp.path(), &server.url);
    let id = launch(&s).await;
    assert_eq!(wait(&s, &id).await["status"], "needs_approval");
    let path = folder(&s, &id).join("pending.json");
    let original = std::fs::read(&path).unwrap();
    let mut offer: Value = serde_json::from_slice(&original).unwrap();
    offer["details"] = json!("different content");
    std::fs::write(&path, serde_json::to_vec(&offer).unwrap()).unwrap();
    let request = offer["request"].as_str().unwrap();
    cli(&s, &["status", &id, "--review"], false).await;
    cli(&s, &["approve", &id, request], false).await;
    assert!(!s.workspace().join("receipt.txt").exists());
    cli(&s, &["cancel", &id], true).await;
    assert_eq!(wait(&s, &id).await["status"], "cancelled");
    assert!(!s.workspace().join("receipt.txt").exists());
}

#[tokio::test]
async fn missing_cloud_key_refuses_launch_without_disabling_offline_controls() {
    let server = start(vec![ok(text_body("hello"))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut s = fixture(tmp.path(), &server.url);
    let id = launch(&s).await;
    assert_eq!(wait(&s, &id).await["status"], "completed");
    s.provider_extra = r#"api_key_env = "SOULSTEADS_FIXTURE_BACKGROUND_ABSENT_CREDENTIAL_61287""#;
    let error = cli(&s, &["start", "private"], false).await;
    assert!(error.to_string().contains("credential"), "{error}");
    assert_eq!(
        cli(&s, &["list"], true).await["tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        cli(&s, &["status", &id, "--result"], true).await["result"],
        "hello"
    );
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn repeated_progress_snapshots_and_a_single_winning_decision() {
    let server = start(vec![ask(), ok(text_body("acknowledged"))]).await;
    let tmp = tempfile::tempdir().unwrap();
    let s = fixture(tmp.path(), &server.url);
    let id = launch(&s).await;
    assert_eq!(wait(&s, &id).await["status"], "needs_approval");
    let review = cli(&s, &["status", &id, "--review"], true).await;
    let request = review["review"]["request"].as_str().unwrap();
    let store = soulsteads_harness::background::Store::new(&s.home(), &s.loaded()).unwrap();
    let task = store.task(id.parse().unwrap());
    let sample = tokio::task::spawn_blocking(move || {
        let mut count = 0;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            let row = task.status(false, false).unwrap();
            assert!(row.review.is_none() && row.result.is_none());
            count += 1;
            if row.terminal {
                return count;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("worker never completed");
    });
    // Prepare both commands before starting either one. The shared fixture
    // rewrites a config file on command construction.
    let mut approve = command(&s);
    let mut deny = command(&s);
    approve.args(["approve", &id, request]);
    deny.args(["deny", &id, request]);
    let (a, d) = tokio::join!(approve.output(), deny.output());
    let allowed = a.unwrap().status.success();
    assert_ne!(allowed, d.unwrap().status.success());
    assert!(sample.await.unwrap() > 0);
    assert_eq!(s.workspace().join("receipt.txt").exists(), allowed);
    assert_eq!(
        wait(&s, &id).await["progress"]["tool_attempts"],
        u64::from(allowed)
    );
}
