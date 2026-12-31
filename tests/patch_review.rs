//! Isolated patch review through the built CLI and a disposable provider.
mod common;
use common::{calls_body, ok, start, start_with_response_gate, text_body, Setup};
use serde_json::{json, Value};
use std::{fs, path::Path, process::Output};
use tempfile::TempDir;
use tokio::process::Command;

struct Trial(TempDir);

impl Trial {
    fn new(url: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut author = Setup::new(root, "http://127.0.0.1:1/v1");
        author.instructions = "PRIVATE_AUTHOR_CONTEXT";
        author.tools = &["edit_files", "read_file"];
        author.config_path();
        fs::write(root.join("review.toml"),format!(
            "[agent]\nid='critic'\ninstructions='Check the migration.'\n[provider]\nmodel='review-model'\nbase_url='{url}'\n"
        )).unwrap();
        let ws = author.workspace();
        fs::create_dir(ws.join("src")).unwrap();
        fs::write(ws.join("private"), "PRIVATE_SIBLING").unwrap();
        fs::write(ws.join("src/file"), "one two three\n").unwrap();
        fs::write(
            root.join("patch.json"),
            json!({"edits":[
                {"path":"src/file","old_string":"three","new_string":"3"},
                {"path":"src/file","old_string":"one","new_string":"1"},
                {"path":"added","create":true,"new_string":"new file\n"}
            ]})
            .to_string(),
        )
        .unwrap();
        Self(dir)
    }
    fn root(&self) -> &Path {
        self.0.path()
    }
    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
        c.current_dir(self.root()).args([
            "--config",
            "tester.toml",
            "--home",
            "home",
            "workspace-edit",
        ]);
        c
    }
    fn verify(&self) -> Command {
        let mut c = self.command();
        c.args([
            "verify",
            "--edits",
            "patch.json",
            "--reviewer",
            "review.toml",
            "--criteria",
            "Use digits.",
        ]);
        c
    }
    async fn step(&self, args: &[&str]) -> Output {
        self.verify().args(args).output().await.unwrap()
    }
    async fn preview(&self) -> Value {
        success(self.step(&[]).await)
    }
    fn untouched(&self) {
        assert_eq!(
            fs::read(self.root().join("ws/src/file")).unwrap(),
            b"one two three\n"
        );
        assert!(!self.root().join("ws/added").exists());
        assert!(!self.root().join("home/workspace-edits").exists());
        if let Ok(entries) = fs::read_dir(self.root().join("home")) {
            assert!(entries.flatten().all(|e| !e
                .file_name()
                .to_string_lossy()
                .starts_with(".patch-review-")));
        }
    }
}

fn success(result: Output) -> Value {
    assert!(result.status.success(), "{result:?}");
    serde_json::from_slice(&result.stdout).unwrap()
}

fn verdict() -> Value {
    json!({"files":[
        {"path":"added","decision":"approve","reason":"This is the requested new file."},
        {"path":"src/file","decision":"approve","reason":"The surrounding text is preserved."}
    ]})
}

#[tokio::test]
async fn offline_preview_shows_resolved_base_path_and_binds_destination() {
    // No provider is started or contacted. Both invocations are offline previews.
    let base = "http://127.0.0.1:1/v1/first";
    let second = "http://127.0.0.1:1/v1/second";
    let t = Trial::new(base);
    let profile = t.root().join("review.toml");
    let original = fs::read_to_string(&profile).unwrap();
    fs::write(
        profile,
        original.replace(
            &format!("base_url='{base}'"),
            "base_url_env='PATCH_REVIEW_OFFLINE_DESTINATION'",
        ),
    )
    .unwrap();
    let first_preview = success(
        t.verify()
            .env("PATCH_REVIEW_OFFLINE_DESTINATION", base)
            .output()
            .await
            .unwrap(),
    );
    let second_preview = success(
        t.verify()
            .env("PATCH_REVIEW_OFFLINE_DESTINATION", second)
            .output()
            .await
            .unwrap(),
    );
    assert_eq!(first_preview["reviewer"]["base_url"], base);
    assert_eq!(second_preview["reviewer"]["base_url"], second);
    assert_eq!(
        first_preview["reviewer"]["origin"],
        second_preview["reviewer"]["origin"]
    );
    assert_ne!(
        first_preview["confirmation"],
        second_preview["confirmation"]
    );
    assert_eq!(first_preview["payload"], second_preview["payload"]);
    // A confirmation for the first path must fail before any review request
    // or state creation when the resolved destination is the second path.
    let stale = t
        .verify()
        .env("PATCH_REVIEW_OFFLINE_DESTINATION", second)
        .args(["--confirm", first_preview["confirmation"].as_str().unwrap()])
        .output()
        .await
        .unwrap();
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("Preview again."));
    assert!(!t.root().join("home").exists());
    t.untouched();
}

#[tokio::test]
async fn preview_rehearse_review_accept_once_and_recover() {
    let server = start(vec![ok(text_body(&verdict().to_string()))]).await;
    let t = Trial::new(&server.url);
    let preview = t.preview().await;
    assert_eq!(preview["status"], "review_preview");
    assert_eq!(preview["reviewer"]["id"], "critic");
    assert_eq!(preview["payload"]["files"][0]["after"], "1 two 3\n");
    assert!(preview["payload"]["files"][1]["before"].is_null());
    assert!(!t.root().join("home").exists());
    let code = preview["confirmation"].as_str().unwrap();
    assert!(!t.step(&["--accept", code]).await.status.success());
    assert!(!t
        .command()
        .args(["apply", "--edits", "patch.json", "--confirm", code])
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert!(server.requests.lock().unwrap().is_empty());

    let reviewed = success(t.step(&["--confirm", code]).await);
    t.untouched();
    assert_eq!(reviewed["status"], "reviewed");
    assert_eq!(reviewed["rehearsal"], "matched");
    let accept = reviewed["acceptance"].as_str().unwrap();
    assert_ne!(code, accept);
    {
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_str(&requests[0]).unwrap();
        assert_eq!(body["model"], "review-model");
        assert!(body.get("tools").is_none());
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
        assert_eq!(body["messages"][0]["content"], preview["system"]);
        let sent: Value =
            serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(sent, preview["payload"]);
        for protected in [
            "PRIVATE_SIBLING",
            "PRIVATE_AUTHOR_CONTEXT",
            code,
            accept,
            t.root().to_str().unwrap(),
        ] {
            assert!(!requests[0].contains(protected));
        }
    }
    let record = t.root().join("home/patch-reviews").join(accept);
    let raw = fs::read_to_string(&record).unwrap();
    assert!(!raw.contains("one two") && !raw.contains("surrounding text"));
    fs::write(&record, format!("{raw} ")).unwrap();
    assert!(!t.step(&["--accept", accept]).await.status.success());
    fs::write(&record, raw).unwrap();
    t.untouched();
    let applied = success(t.step(&["--accept", accept]).await);
    assert_eq!(applied["status"], "applied");
    assert_eq!(applied["review_id"], reviewed["review_id"]);
    assert_eq!(
        fs::read(t.root().join("ws/src/file")).unwrap(),
        b"1 two 3\n"
    );
    assert_eq!(fs::read(t.root().join("ws/added")).unwrap(), b"new file\n");
    let recovery = applied["recovery"].as_str().unwrap();
    let inverse = success(
        t.command()
            .args(["revert", recovery])
            .output()
            .await
            .unwrap(),
    );
    success(
        t.command()
            .args([
                "revert",
                recovery,
                "--confirm",
                inverse["confirmation"].as_str().unwrap(),
            ])
            .output()
            .await
            .unwrap(),
    );
    assert_eq!(
        fs::read(t.root().join("ws/src/file")).unwrap(),
        b"one two three\n"
    );
    assert!(!t.root().join("ws/added").exists());
    assert!(!t.step(&["--accept", accept]).await.status.success());
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn dissent_invalid_coverage_and_incomplete_responses_never_approve() {
    let mut dissent = verdict();
    dissent["files"][0]["decision"] = json!("request_changes");
    let single = verdict()["files"][0].clone();
    let responses = [
        text_body(&dissent.to_string()),
        text_body(&json!({"files":[single]}).to_string()),
        text_body(&json!({"files":[single,single]}).to_string()),
        text_body(&verdict().to_string()).replace("\"stop\"", "\"length\""),
        calls_body(&[("bad", "write_file", "{}")]),
        text_body("Approved!"),
    ];
    let n = responses.len();
    let server = start(responses.into_iter().map(ok).collect()).await;
    let t = Trial::new(&server.url);
    for i in 0..n {
        let p = t.preview().await;
        let result = t
            .step(&["--confirm", p["confirmation"].as_str().unwrap()])
            .await;
        assert!(!result.status.success(), "{result:?}");
        if i == 0 {
            let response: Value = serde_json::from_slice(&result.stdout).unwrap();
            assert_eq!(response["status"], "changes_requested");
            assert!(response.get("acceptance").is_none());
        }
        assert!(!t.root().join("home/patch-reviews").exists());
        t.untouched();
    }
    assert_eq!(server.requests.lock().unwrap().len(), n);
}

#[tokio::test]
async fn changes_to_authority_recipient_criteria_or_patch_require_new_consent() {
    let server = start(vec![ok(text_body(&verdict().to_string()))]).await;
    let t = Trial::new(&server.url);
    let first = t.preview().await;
    let code = first["confirmation"].as_str().unwrap();
    for (file, change) in [
        ("review.toml", "review-model"),
        ("tester.toml", "fake-model"),
        ("patch.json", "new file"),
    ] {
        let path = t.root().join(file);
        let original = fs::read_to_string(&path).unwrap();
        fs::write(&path, original.replace(change, "different")).unwrap();
        assert!(!t.step(&["--confirm", code]).await.status.success());
        fs::write(path, original).unwrap();
    }
    assert!(!t
        .command()
        .args([
            "verify",
            "--edits",
            "patch.json",
            "--reviewer",
            "review.toml",
            "--criteria",
            "Something else",
            "--confirm",
            code
        ])
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert!(server.requests.lock().unwrap().is_empty());
    let reviewed = success(t.step(&["--confirm", code]).await);
    let accept = reviewed["acceptance"].as_str().unwrap();
    let path = t.root().join("review.toml");
    let original = fs::read_to_string(&path).unwrap();
    fs::write(&path, original.replace("review-model", "different")).unwrap();
    assert!(!t.step(&["--accept", accept]).await.status.success());
    fs::write(path, original).unwrap();
    fs::write(t.root().join("ws/src/file"), "one different three\n").unwrap();
    assert!(!t.step(&["--accept", accept]).await.status.success());
    assert!(!t.root().join("ws/added").exists());
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn source_changed_while_reviewer_was_working_cannot_get_an_approval() {
    let (server, received, release) =
        start_with_response_gate(vec![ok(text_body(&verdict().to_string()))], 0).await;
    let t = Trial::new(&server.url);
    let preview = t.preview().await;
    let args = ["--confirm", preview["confirmation"].as_str().unwrap()];
    let review = t.step(&args);
    let change = async {
        tokio::time::timeout(std::time::Duration::from_secs(5), received)
            .await
            .unwrap()
            .unwrap();
        t.untouched();
        fs::write(t.root().join("ws/added"), "operator\n").unwrap();
        release.send(()).unwrap();
    };
    let (out, ()) = tokio::join!(review, change);
    assert!(!out.status.success());
    assert!(!t.root().join("home/patch-reviews").exists());
    assert_eq!(fs::read(t.root().join("ws/added")).unwrap(), b"operator\n");
}

#[tokio::test]
async fn closed_agent_proposal_is_rechecked_without_resuming_or_rewriting_the_session() {
    let reviewer = start(vec![ok(text_body(&verdict().to_string()))]).await;
    let t = Trial::new(&reviewer.url);
    let patch = fs::read_to_string(t.root().join("patch.json")).unwrap();
    let model = start(vec![
        ok(calls_body(&[("proposal", "edit_files", &patch)])),
        ok(text_body("Waiting for a decision.")),
    ])
    .await;
    let mut setup = Setup::new(t.root(), &model.url);
    setup.tools = &["read_file", "edit_files"];
    let (engine, _) = setup.engine();
    let run = engine
        .run(
            soulsteads_harness::RunRequest {
                task: "PRIVATE_TASK".into(),
                session_id: None,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
    let id = run.session_id;
    let path = setup.session_path(&id);
    let before = fs::read_to_string(&path).unwrap();
    let record = before
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|r| r["kind"] == "approval_decision" && r["decision"] == "deny")
        .unwrap();
    let attempt = record["attempt_id"].as_str().unwrap();
    let command = || {
        let mut c = t.command();
        c.args([
            "verify",
            "--session",
            &id,
            "--attempt",
            attempt,
            "--criteria",
            "Use digits.",
            "--reviewer",
            "review.toml",
        ]);
        c
    };
    t.untouched();
    let preview = success(command().output().await.unwrap());
    assert_eq!(preview["source"]["attempt"], attempt);
    assert_eq!(preview["source"]["run"], record["run_id"]);
    assert!(!preview.to_string().contains("PRIVATE_TASK"));
    let code = preview["confirmation"].as_str().unwrap();
    assert!(!t.step(&["--confirm", code]).await.status.success());
    let reviewed = success(command().args(["--confirm", code]).output().await.unwrap());
    let acceptance = reviewed["acceptance"].as_str().unwrap();
    t.untouched();
    assert!(!t.step(&["--accept", acceptance]).await.status.success());
    let result = success(
        command()
            .args(["--accept", acceptance])
            .output()
            .await
            .unwrap(),
    );
    assert_eq!(result["status"], "applied");
    assert_eq!(result["recovery"], reviewed["review_id"]);
    assert_eq!(fs::read_to_string(path).unwrap(), before);
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    let sent = reviewer.requests.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].contains("PRIVATE_TASK"));
    assert!(!sent[0].contains(attempt));
}

#[tokio::test]
async fn verification_needs_a_tool_free_reviewer_and_authorized_complete_reads() {
    let server = start(vec![]).await;
    let t = Trial::new(&server.url);
    let profile = t.root().join("review.toml");
    let original = fs::read_to_string(&profile).unwrap();
    for invalid in [
        original.replace("critic", "tester"),
        format!("{original}[limits]\nmax_context_bytes=100\n"),
        format!(
            "{original}[grants]\ntools=['read_file']\nworkspace='{}'\n",
            t.root().join("ws").display()
        ),
    ] {
        fs::write(&profile, invalid).unwrap();
        assert!(!t.step(&[]).await.status.success());
    }
    fs::write(profile, original).unwrap();
    let author = t.root().join("tester.toml");
    let base = fs::read_to_string(&author).unwrap();
    fs::write(
        author,
        format!("{base}[hooks.before_tool]\nread_only='ask'\n"),
    )
    .unwrap();
    assert!(!t.step(&[]).await.status.success());
    t.untouched();
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn creation_only_acceptance_is_spent_even_if_the_file_is_removed() {
    let single = json!({"files":[verdict()["files"][0]]});
    let server = start(vec![ok(text_body(&single.to_string()))]).await;
    let t = Trial::new(&server.url);
    fs::write(
        t.root().join("patch.json"),
        r#"{"edits":[{"path":"added","create":true,"new_string":"ok"}]}"#,
    )
    .unwrap();
    let preview = t.preview().await;
    let reviewed = success(
        t.step(&["--confirm", preview["confirmation"].as_str().unwrap()])
            .await,
    );
    let args = ["--accept", reviewed["acceptance"].as_str().unwrap()];
    success(t.step(&args).await);
    fs::remove_file(t.root().join("ws/added")).unwrap();
    assert!(!t.step(&args).await.status.success());
    assert!(!t.root().join("ws/added").exists());
}

#[tokio::test]
async fn offline_preview_and_acceptance_do_not_require_a_reviewer_secret() {
    let secret = "synthetic-credential-for-ephemeral-test";
    let mut unsafe_reply = verdict();
    unsafe_reply["files"][0]["reason"] = json!(secret);
    let server = start(vec![
        ok(text_body(&unsafe_reply.to_string())),
        ok(text_body(&verdict().to_string())),
    ])
    .await;
    let t = Trial::new(&server.url);
    let path = t.root().join("review.toml");
    fs::write(
        &path,
        format!(
            "{}api_key_env='TEST_PATCH_REVIEW_TOKEN'\n",
            fs::read_to_string(&path).unwrap()
        ),
    )
    .unwrap();
    for echoed in [true, false] {
        let preview = success(
            t.verify()
                .env_remove("TEST_PATCH_REVIEW_TOKEN")
                .output()
                .await
                .unwrap(),
        );
        let output = t
            .verify()
            .env("TEST_PATCH_REVIEW_TOKEN", secret)
            .args(["--confirm", preview["confirmation"].as_str().unwrap()])
            .output()
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&output.stdout).contains(secret));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(secret));
        if echoed {
            assert!(!output.status.success());
            t.untouched();
        } else {
            let reviewed = success(output);
            success(
                t.verify()
                    .env_remove("TEST_PATCH_REVIEW_TOKEN")
                    .args(["--accept", reviewed["acceptance"].as_str().unwrap()])
                    .output()
                    .await
                    .unwrap(),
            );
        }
    }
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}
