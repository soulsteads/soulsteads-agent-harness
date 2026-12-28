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

#[tokio::test]
async fn model_continuation_checks_the_reviewed_snapshot_and_never_replays_tool_calls() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let initial = start(vec![
        ok(calls_body(&[(
            "one",
            "write_file",
            r#"{"path":"a","content":"original"}"#,
        )])),
        ok(text_body("completed first")),
        ok(text_body("new answer")),
    ])
    .await;
    let second = start(vec![ok(text_body("second model answer"))]).await;
    let s = Setup::new(dir.path(), &initial.url);
    let cfg = s.config_path();
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o600)).unwrap();
    let alternate = dir.path().join("alternate.toml");
    let mut other = Setup::new(dir.path(), &second.url);
    other.model = "next-model";
    std::fs::write(&alternate, other.toml()).unwrap();
    std::fs::set_permissions(&alternate, std::fs::Permissions::from_mode(0o600)).unwrap();
    let first = cli(&s, &["run", "original question"]).await;
    assert!(first.status.success(), "{first:?}");
    let id = String::from_utf8(first.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|row| row["type"] == "session_started")
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let journal = s.session_path(&id);
    let file = s.workspace().join("a");
    assert_eq!(std::fs::read(&file).unwrap(), b"original");
    std::fs::write(&file, b"new bytes").unwrap();
    let preview = ["continue", &id, "--profile", "alternate.toml"];
    let before = std::fs::read(&journal).unwrap();
    let first = output(cli(&s, &preview).await);
    assert_eq!(first["status"], "review");
    assert_eq!(first["transfer"]["tool_results"], 1);
    assert_eq!(first["transfer"]["messages"], 4);
    assert!(!first.to_string().contains("original question"));
    let confirm = first["transfer"]["confirmation"].as_str().unwrap();
    let mut submit = preview.to_vec();
    submit.extend(["--confirm", confirm]);
    std::fs::write(&alternate, format!("{}\n", other.toml())).unwrap();
    assert!(!cli(&s, &submit).await.status.success());
    std::fs::write(&alternate, other.toml()).unwrap();
    let lock = s.engine().0.store.lock(&id).unwrap();
    assert!(!cli(&s, &submit).await.status.success());
    drop(lock);
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    let updated = cli(&s, &["run", "one more turn", "--session", &id]).await;
    assert!(updated.status.success());
    assert!(!cli(&s, &submit).await.status.success());
    let before = std::fs::read(&journal).unwrap();
    let next = output(cli(&s, &preview).await);
    *submit.last_mut().unwrap() = next["transfer"]["confirmation"].as_str().unwrap();
    let result = output(cli(&s, &submit).await);
    let child = result["transfer"]["session_id"].as_str().unwrap();
    let child_rows = rows(&s.session_path(child));
    assert_eq!(child_rows[0]["model"], other.model);
    assert_eq!(child_rows[1]["lineage"]["parent_session_id"], id);
    assert!(child_rows
        .iter()
        .skip(2)
        .all(|row| row["kind"] == "fork_context"));
    assert!(second.requests.lock().unwrap().is_empty());
    assert!(!cli(&s, &["run", "wrong profile", "--session", child])
        .await
        .status
        .success());
    assert!(
        cli(&other, &["run", "explicit follow-up", "--session", child])
            .await
            .status
            .success()
    );
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert_eq!(std::fs::read(&file).unwrap(), b"new bytes");
    let sent = second.requests.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].contains("original question")
            && sent[0].contains("one more turn")
            && sent[0].contains("explicit follow-up")
    );
}

#[tokio::test]
async fn model_continuation_requires_supported_images_and_rejects_a2a_history() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("saw it"))]).await;
    let mut setup = Setup::new(dir.path(), &srv.url);
    setup.provider_extra = "vision=true";
    let png = dir.path().join("red.png");
    let bytes = soulsteads_harness::image::base64_decode(PNG64, 1024).unwrap();
    std::fs::write(&png, &bytes).unwrap();
    let first = cli(
        &setup,
        &["run", "describe", "--image", png.to_str().unwrap()],
    )
    .await;
    assert!(first.status.success(), "{first:?}");
    let id = setup.engine().0.store.list().unwrap().pop().unwrap();
    let journal = setup.session_path(&id);
    let mut second = Setup::new(dir.path(), &srv.url);
    second.model = "different";
    let alt = dir.path().join("second.toml");
    std::fs::write(&alt, second.toml()).unwrap();
    std::fs::set_permissions(&alt, std::fs::Permissions::from_mode(0o600)).unwrap();
    let args = ["continue", &id, "--profile", "second.toml"];
    assert!(!cli(&setup, &args).await.status.success());
    second.provider_extra = "vision=true";
    std::fs::write(&alt, second.toml()).unwrap();
    let accepted = output(cli(&setup, &args).await);
    assert_eq!(accepted["transfer"]["images"], 1);
    assert_eq!(accepted["transfer"]["image_bytes"], bytes.len());
    assert!(!accepted.to_string().contains(PNG64));
    let mut submit = args.to_vec();
    submit.extend([
        "--confirm",
        accepted["transfer"]["confirmation"].as_str().unwrap(),
    ]);
    let created = output(cli(&setup, &submit).await);
    let child = created["transfer"]["session_id"].as_str().unwrap();
    let stored = std::fs::read_dir(setup.engine().0.store.images_dir(child).unwrap())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(std::fs::read(stored).unwrap(), bytes);
    let mut records = rows(&journal);
    records
        .iter_mut()
        .find(|row| row["kind"] == "user_message")
        .unwrap()["a2a"] = json!({"message_id":"inbound"});
    let raw = records
        .iter()
        .map(|record| format!("{record}\n"))
        .collect::<String>();
    std::fs::write(&journal, &raw).unwrap();
    let refused = cli(&setup, &args).await;
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stdout).contains("completed local conversation"));
    assert_eq!(std::fs::read_to_string(&journal).unwrap(), raw);
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn model_continuation_preserves_the_tool_free_project_boundary() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let initial = start(vec![ok(text_body("alpha recorded"))]).await;
    let second = start(vec![ok(text_body("not expected"))]).await;
    let mut setup = Setup::new(dir.path(), &initial.url);
    setup.tools = &[];
    let cfg = setup.config_path();
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut other = Setup::new(dir.path(), &second.url);
    other.model = "alternate";
    other.tools = &[];
    let profile = dir.path().join("alt.toml");
    std::fs::write(&profile, other.toml()).unwrap();
    std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o600)).unwrap();
    let project = setup.workspace().canonicalize().unwrap();
    let beta = project.join("beta");
    std::fs::create_dir(&beta).unwrap();
    let b = beta.to_str().unwrap();
    assert!(cli(&setup, &["run", "alpha only"]).await.status.success());
    let id = setup.engine().0.store.list().unwrap().pop().unwrap();
    let parent = std::fs::read(setup.session_path(&id)).unwrap();
    let review = ["continue", &id, "--profile", "alt.toml"];
    let mut other_review = review.to_vec();
    other_review.extend(["--workspace", b]);
    assert!(!cli(&setup, &other_review).await.status.success());
    let preview = output(cli(&setup, &review).await);
    let mut confirm = review.to_vec();
    confirm.extend([
        "--confirm",
        preview["transfer"]["confirmation"].as_str().unwrap(),
    ]);
    let result = output(cli(&setup, &confirm).await);
    let child = result["transfer"]["session_id"].as_str().unwrap();
    let header = &rows(&setup.session_path(child))[0];
    assert_eq!(header["local_project"], project.to_str().unwrap());
    assert_eq!(header["tools"], json!([]));
    assert!(header["workspace"].is_null());
    assert!(!cli(
        &other,
        &["run", "--session", child, "--workspace", b, "wrong project"]
    )
    .await
    .status
    .success());
    assert!(second.requests.lock().unwrap().is_empty());
    assert_eq!(std::fs::read(setup.session_path(&id)).unwrap(), parent);
}
