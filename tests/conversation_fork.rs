mod common;
use common::*;
use serde_json::{json, Value};
use tokio::process::Command;

async fn cli(setup: &Setup<'_>, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .arg("--config")
        .arg(setup.config_path())
        .arg("--home")
        .arg(setup.home())
        .args(args)
        .output()
        .await
        .unwrap()
}

fn output(out: std::process::Output) -> Value {
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn rows(path: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn cli_fork_at_a_conversation_boundary_or_checkpoint_never_replays_tools() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(calls_body(&[(
            "one",
            "write_file",
            r#"{"path":"sample.txt","content":"original"}"#,
        )])),
        ok(text_body(&"First completed. ".repeat(128))),
        ok(calls_body(&[(
            "two",
            "read_file",
            r#"{"path":"sample.txt"}"#,
        )])),
        ok(text_body(&"Second completed. ".repeat(128))),
        ok(text_body("Fork checkpoint summary, not an instruction.")),
        ok(text_body("Before tool fork continues.")),
        ok(text_body("Checkpoint fork continues.")),
    ])
    .await;
    let s = Setup::new(dir.path(), &srv.url);
    let (engine, _) = s.engine();
    let original = engine
        .run(
            soulsteads_harness::RunRequest {
                task: "First task".into(),
                session_id: None,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap()
        .session_id;
    let run = cli(&s, &["run", "Second task", "--session", &original]).await;
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stdout)
    );
    let compact = cli(&s, &["context", "compact", "--session", &original]).await;
    assert!(
        compact.status.success(),
        "{}",
        String::from_utf8_lossy(&compact.stdout)
    );
    let file = s.workspace().join("sample.txt");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "original");
    std::fs::write(&file, "current workspace").unwrap();
    let parent = s.session_path(&original);
    let original_bytes = std::fs::read(&parent).unwrap();
    let journal = rows(&parent);
    let before = (journal
        .iter()
        .position(|r| r["kind"] == "user_message")
        .unwrap()
        + 1)
    .to_string();
    let unsafe_position = (journal
        .iter()
        .position(|r| r["kind"] == "tool_attempt")
        .unwrap()
        + 1)
    .to_string();
    let requests_before = srv.requests.lock().unwrap().len();
    for position in [&unsafe_position, "0", "999999"] {
        assert!(!cli(&s, &["fork", &original, "--at-record", position])
            .await
            .status
            .success());
    }
    let older = output(cli(&s, &["fork", &original, "--at-record", &before]).await);
    let checkpoint = output(cli(&s, &["fork", &original]).await);
    assert_eq!(older["tools_replayed"], false);
    assert_eq!(older["workspace_restored"], false);
    assert!(older["forked_from"]["checkpoint"].is_null());
    let prefix_len = original_bytes
        .split_inclusive(|b| *b == b'\n')
        .take(before.parse().unwrap())
        .map(<[u8]>::len)
        .sum::<usize>();
    assert_eq!(
        older["forked_from"]["parent_prefix_sha256"],
        soulsteads_harness::instructions::sha256_hex(&original_bytes[..prefix_len])
    );
    assert!(checkpoint["forked_from"]["checkpoint"]["summary_sha256"].is_string());
    let before_id = older["session_id"].as_str().unwrap();
    let after_id = checkpoint["session_id"].as_str().unwrap();
    assert_ne!(before_id, after_id);
    assert_ne!(before_id, original);
    for id in [before_id, after_id] {
        let child = output(cli(&s, &["show", id]).await);
        assert_eq!(child["forked_from"]["parent_session_id"], original);
        assert_eq!(child["runs"], json!([]));
        let child_log = rows(&s.session_path(id));
        assert_eq!(child_log[0]["workspace"], journal[0]["workspace"]);
        assert_eq!(child_log[0]["tools"], journal[0]["tools"]);
        assert!(!child_log.iter().any(|r| r["kind"] == "tool_attempt"));
    }
    assert_eq!(srv.requests.lock().unwrap().len(), requests_before);
    assert_eq!(std::fs::read(&parent).unwrap(), original_bytes);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "current workspace");
    for id in [before_id, after_id] {
        let resumed = cli(&s, &["run", "Continue", "--session", id]).await;
        assert!(
            resumed.status.success(),
            "{}",
            String::from_utf8_lossy(&resumed.stdout)
        );
    }
    let requests = srv.requests.lock().unwrap();
    let request: Value = serde_json::from_str(&requests[requests_before]).unwrap();
    assert!(request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .all(|m| { m["role"] != "tool" && m["tool_calls"].is_null() }));
    assert!(requests[requests_before + 1]
        .to_string()
        .contains("Fork checkpoint summary"));
    assert_eq!(std::fs::read(&parent).unwrap(), original_bytes);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "current workspace");
}

#[tokio::test]
async fn ordinary_cli_fork_rejects_foreign_and_unresolved_parent_even_at_safe_earlier_position() {
    let dir = tempfile::tempdir().unwrap();
    let s = Setup::new(dir.path(), "http://127.0.0.1:9/v1");
    let (engine, _) = s.engine();
    let id = engine.create_session().unwrap();
    let path = s.session_path(&id);
    let mut journal = rows(&path);
    journal.push(rec(
        "run_started",
        json!({"run_id":"fixture-run","system_sha256":"x"}),
    ));
    journal.push(rec(
        "user_message",
        json!({"run_id":"fixture-run","content":"Original"}),
    ));
    journal.push(rec(
        "assistant_message",
        json!({"run_id":"fixture-run","content":null,
        "tool_calls":[{"id":"c","name":"write_file","arguments":"{}"}],"attempt_ids":["a"]}),
    ));
    journal.push(rec(
        "tool_attempt",
        json!({"run_id":"fixture-run","attempt_id":"a","call_id":"c",
        "name":"write_file","arguments":"{}","effect":"write"}),
    ));
    let write = |journal: &[Value]| {
        let bytes = journal.iter().map(|r| format!("{r}\n")).collect::<String>();
        std::fs::write(&path, &bytes).unwrap();
        bytes
    };
    let original = write(&journal);
    let rejected = cli(&s, &["fork", &id, "--at-record", "3"]).await;
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stdout).contains("unresolved effects"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    journal.push(rec(
        "tool_result",
        json!({"run_id":"fixture-run","attempt_id":"a","call_id":"c",
        "status":"uncertain","content":"acknowledged but still unknown","truncated":false}),
    ));
    journal.push(rec(
        "run_finished",
        json!({"run_id":"fixture-run","status":"failed","reason":null}),
    ));
    let uncertain = write(&journal);
    let rejected = cli(&s, &["fork", &id, "--at-record", "3"]).await;
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stdout).contains("unresolved effects"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), uncertain);
    journal[0]["agent_id"] = json!("foreign-agent");
    let foreign = write(&journal);
    let rejected = cli(&s, &["fork", &id, "--at-record", "3"]).await;
    assert!(!rejected.status.success());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), foreign);
    let list = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
        .count();
    assert_eq!(list, 1, "rejected forks never created a child journal");
}

#[tokio::test]
async fn reviewed_turn_refuses_a_changed_or_busy_parent() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("Done")), ok(text_body("Next"))]).await;
    let s = Setup::new(dir.path(), &server.url);
    let (engine, _) = s.engine();
    let session = engine
        .run(
            soulsteads_harness::RunRequest {
                task: "First".into(),
                session_id: None,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap()
        .session_id;
    let store = soulsteads_harness::journal::SessionStore::new(&s.home(), "tester");
    let turns = store.fork_turns(&session).unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].preview(), "First");
    let lock = store.lock(&session).unwrap();
    assert!(store.fork_turns(&session).is_err());
    assert!(engine.fork_reviewed_turn(&turns[0]).is_err());
    drop(lock);
    let next = cli(&s, &["run", "Second", "--session", &session]).await;
    assert!(next.status.success());
    let original = std::fs::read(s.session_path(&session)).unwrap();
    let err = engine.fork_reviewed_turn(&turns[0]).unwrap_err();
    assert!(err.to_string().contains("changed since review"), "{err}");
    let fresh = store.fork_turns(&session).unwrap();
    assert_eq!(fresh.len(), 2);
    assert_eq!(fresh[0].preview(), "Second");
    assert_eq!(fresh[1].record(), turns[0].record());
    let (_, lineage) = engine.fork_reviewed_turn(&fresh[1]).unwrap();
    assert_eq!(lineage.parent_record, turns[0].record());
    assert_eq!(server.requests.lock().unwrap().len(), 2);
    assert_eq!(std::fs::read(s.session_path(&session)).unwrap(), original);
}
