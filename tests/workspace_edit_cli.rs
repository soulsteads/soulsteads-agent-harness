//! Standalone approvals must keep the reviewed profile and recovery destination.
mod common;

use common::{calls_body, ok, rec, start, text_body, Setup};
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    process::{Command, Output},
};
use tempfile::TempDir;

struct Edit(TempDir);

impl Edit {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let mut setup = Setup::new(tmp.path(), "http://localhost:8000/v1");
        setup.tools = &["edit_files"];
        setup.config_path();
        fs::write(setup.workspace().join("note"), "first\n").unwrap();
        let request = json!({"edits":[{"path":"note","old_string":"first","new_string":"second"}]});
        fs::write(tmp.path().join("request.json"), request.to_string()).unwrap();
        Self(tmp)
    }

    fn run(&self, home: &str, profile: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .current_dir(self.0.path())
            .args(["--home", home, "--config", profile, "workspace-edit"])
            .args(args)
            .output()
            .unwrap()
    }

    fn preview(&self, home: &str) -> Value {
        success(self.run(home, "tester.toml", &["preview", "--edits", "request.json"]))
    }

    fn apply(&self, home: &str, profile: &str, review: &Value) -> Output {
        self.run(
            home,
            profile,
            &[
                "apply",
                "--edits",
                "request.json",
                "--confirm",
                review["confirmation"].as_str().unwrap(),
            ],
        )
    }

    fn stale(&self, home: &str, profile: &str, review: &Value) {
        let result = self.apply(home, profile, review);
        assert!(!result.status.success(), "{result:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("Preview again"),
            "{result:?}"
        );
        let dir = self.0.path();
        assert_eq!(fs::read_to_string(dir.join("ws/note")).unwrap(), "first\n");
        assert!(!dir.join(home).join("workspace-edits").exists());
    }
}

fn success(result: Output) -> Value {
    assert!(result.status.success(), "{result:?}");
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn mixed_batch_previews_creates_and_reverses_exact_files() {
    let edit = Edit::new();
    let root = edit.0.path();
    let note = root.join("ws/note");
    let new_file = root.join("ws/generated/init.rs");
    let empty = root.join("ws/generated/empty.rs");
    fs::create_dir(new_file.parent().unwrap()).unwrap();
    let contents = "pub const GREETING: &str = \"λ\";\n";
    let request = json!({"edits":[
        {"path":"note","old_string":"first","new_string":"second"},
        {"path":"generated/init.rs","create":true,"new_string":contents},
        {"path":"generated/empty.rs","create":true,"new_string":""},
    ]});
    fs::write(root.join("request.json"), request.to_string()).unwrap();

    let review = edit.preview("home");
    assert_eq!(review["files"].as_array().unwrap().len(), 3);
    assert!(review["files"][0].get("operation").is_none());
    assert_eq!(review["files"][1]["operation"], "create");
    assert_eq!(review["files"][1]["new_string"], contents);
    let diff = review["files"][1]["diff"].as_str().unwrap();
    assert!(diff.contains("create file") && diff.contains("+ 1 | ") && diff.contains("λ"));
    assert!(review["files"][2]["diff"]
        .as_str()
        .unwrap()
        .contains("+ (empty file)"));
    assert_eq!(fs::read(&note).unwrap(), b"first\n");
    assert!(!new_file.exists());
    assert!(!empty.exists());
    assert!(!root.join("home").exists());

    let applied = success(edit.apply("home", "tester.toml", &review));
    assert_eq!(applied["status"], "applied");
    let source = applied["recovery"].as_str().unwrap();
    assert_eq!(fs::read(&note).unwrap(), b"second\n");
    assert_eq!(fs::read_to_string(&new_file).unwrap(), contents);
    assert_eq!(
        fs::metadata(&new_file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read(&empty).unwrap(), b"");
    let evidence = success(edit.run("home", "missing.toml", &["recover", source]));
    assert_eq!(evidence["files"][1]["operation"], "create");
    assert_eq!(evidence["files"][1]["observed"]["current"], "proposed");
    assert_eq!(
        evidence["files"][1]["observed"]["preserved_name"],
        Value::Null
    );
    let no_original = edit.run(
        "home",
        "missing.toml",
        &["recover", source, "--original", "generated/init.rs"],
    );
    assert!(!no_original.status.success());

    let inverse = success(edit.run("home", "tester.toml", &["revert", source]));
    assert_eq!(inverse["files"][1]["operation"], "remove");
    assert_eq!(inverse["files"][1]["old_string"], contents);
    assert!(new_file.exists());
    let undone = success(edit.run(
        "home",
        "tester.toml",
        &[
            "revert",
            source,
            "--confirm",
            inverse["confirmation"].as_str().unwrap(),
        ],
    ));
    assert_eq!(undone["status"], "applied");
    let undo = undone["recovery"].as_str().unwrap();
    assert_eq!(fs::read(&note).unwrap(), b"first\n");
    assert!(!new_file.exists());
    assert!(!empty.exists());
    let evidence = success(edit.run("home", "missing.toml", &["recover", undo]));
    assert_eq!(evidence["files"][1]["operation"], "remove");
    assert_eq!(evidence["files"][1]["observed"]["current"], "proposed");
    let saved = evidence["files"][1]["observed"]["preserved_name"]
        .as_str()
        .unwrap();
    assert_eq!(
        fs::read_to_string(new_file.with_file_name(saved)).unwrap(),
        contents
    );

    let forward = success(edit.run("home", "tester.toml", &["revert", undo]));
    assert_eq!(forward["files"][1]["operation"], "create");
    let confirm = forward["confirmation"].as_str().unwrap();
    fs::write(&new_file, "other writer").unwrap();
    let stale = edit.run(
        "home",
        "tester.toml",
        &["revert", undo, "--confirm", confirm],
    );
    assert!(!stale.status.success());
    assert_eq!(fs::read(&note).unwrap(), b"first\n");
    assert_eq!(fs::read(&new_file).unwrap(), b"other writer");
    assert!(!empty.exists());
    fs::remove_file(&new_file).unwrap();
    let redone = success(edit.run(
        "home",
        "tester.toml",
        &["revert", undo, "--confirm", confirm],
    ));
    assert_eq!(redone["status"], "applied");
    assert_eq!(fs::read(&note).unwrap(), b"second\n");
    assert_eq!(fs::read_to_string(&new_file).unwrap(), contents);
    assert_eq!(fs::read(&empty).unwrap(), b"");
}

#[test]
fn creation_requires_an_absent_leaf_and_an_exact_installed_inode_for_undo() {
    let edit = Edit::new();
    let root = edit.0.path();
    let created = root.join("ws/created");
    fs::write(
        root.join("request.json"),
        json!({"edits":[
            {"path":"note","old_string":"first","new_string":"second"},
            {"path":"created","create":true,"new_string":"new\n"}
        ]})
        .to_string(),
    )
    .unwrap();
    let review = edit.preview("home");
    symlink("missing", &created).unwrap();
    let refused = edit.apply("home", "tester.toml", &review);
    assert!(!refused.status.success());
    assert_eq!(
        fs::read_link(&created).unwrap(),
        std::path::Path::new("missing")
    );
    assert_eq!(fs::read(root.join("ws/note")).unwrap(), b"first\n");
    assert!(!root.join("home").exists());
    fs::remove_file(&created).unwrap();

    let applied = success(edit.apply("home", "tester.toml", &review));
    let id = applied["recovery"].as_str().unwrap();
    let undo = success(edit.run("home", "tester.toml", &["revert", id]));
    fs::write(root.join("ws/replacement"), "new\n").unwrap();
    fs::set_permissions(
        root.join("ws/replacement"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    fs::rename(root.join("ws/replacement"), &created).unwrap();
    let refused = edit.run(
        "home",
        "tester.toml",
        &[
            "revert",
            id,
            "--confirm",
            undo["confirmation"].as_str().unwrap(),
        ],
    );
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("created: file changed"));
    assert_eq!(fs::read(&created).unwrap(), b"new\n");
    assert_eq!(fs::read(root.join("ws/note")).unwrap(), b"second\n");
}

#[test]
fn approval_rejects_another_home_or_a_relocated_or_replaced_home() {
    let edit = Edit::new();
    let dir = edit.0.path();
    fs::create_dir(dir.join("home")).unwrap();
    symlink("home", dir.join("current")).unwrap();
    let review = edit.preview("current");
    edit.stale("elsewhere", "tester.toml", &review);
    assert!(!dir.join("elsewhere").exists());
    fs::rename(dir.join("home"), dir.join("moved")).unwrap();
    edit.stale("moved", "tester.toml", &review);
    edit.stale("home", "tester.toml", &review);
    fs::create_dir(dir.join("home")).unwrap();
    edit.stale("current", "tester.toml", &review);
    assert!(!dir.join("moved/workspace-edits").exists());
}

#[test]
fn approval_rejects_a_copied_profile_or_changed_agent_or_source() {
    let edit = Edit::new();
    let dir = edit.0.path();
    let profile = dir.join("tester.toml");
    let text = fs::read_to_string(&profile).unwrap();
    let review = edit.preview("home");
    fs::copy(&profile, dir.join("copy.toml")).unwrap();
    edit.stale("home", "copy.toml", &review);
    for changed in [
        text.replace("id = \"tester\"", "id = \"editor\""),
        format!("{text}# revised\n"),
    ] {
        fs::write(&profile, changed).unwrap();
        edit.stale("home", "tester.toml", &review);
    }
    assert!(!dir.join("home").exists());
}

#[test]
fn a_retargeted_parent_alias_changes_even_a_missing_home() {
    let edit = Edit::new();
    let dir = edit.0.path();
    fs::create_dir(dir.join("one")).unwrap();
    fs::create_dir(dir.join("two")).unwrap();
    symlink("one", dir.join("current")).unwrap();
    let review = edit.preview("current/home");
    fs::remove_file(dir.join("current")).unwrap();
    symlink("two", dir.join("current")).unwrap();
    edit.stale("current/home", "tester.toml", &review);
    assert!(!dir.join("two/home").exists());
    success(edit.apply("one/home", "tester.toml", &review));
}

#[test]
fn unresolved_parent_in_a_missing_home_cannot_redirect_recovery() {
    let edit = Edit::new();
    let result = edit.run(
        "missing/../ws",
        "tester.toml",
        &["preview", "--edits", "request.json"],
    );
    assert!(!result.status.success(), "{result:?}");
    assert!(!edit.0.path().join("missing").exists());
}

#[test]
fn aliases_and_relative_paths_keep_the_same_selection_and_recovery() {
    let edit = Edit::new();
    let dir = edit.0.path().canonicalize().unwrap();
    fs::create_dir(dir.join("home")).unwrap();
    symlink("home", dir.join("current")).unwrap();
    symlink("tester.toml", dir.join("alias.toml")).unwrap();
    let review = edit.preview("./current");
    assert_eq!(review["home"], json!(dir.join("home")));
    assert_eq!(review["profile"], json!(dir.join("tester.toml")));
    assert_eq!(review["agent"], "tester");
    assert!(!review.to_string().contains("Be brief."));
    let applied = success(edit.apply(dir.join("home").to_str().unwrap(), "./alias.toml", &review));
    assert_eq!(fs::read_to_string(dir.join("ws/note")).unwrap(), "second\n");
    let id = applied["recovery"].as_str().unwrap();
    let original = success(edit.run(
        "current",
        "missing.toml",
        &["recover", id, "--original", "note"],
    ));
    assert_eq!(original, "first\n");
}

#[test]
fn missing_home_is_created_privately_only_at_apply() {
    let edit = Edit::new();
    let dir = edit.0.path();
    let home = "nested/home";
    let review = edit.preview(home);
    assert!(!dir.join("nested").exists());
    success(edit.apply("./nested/home", "tester.toml", &review));
    for path in ["nested", home, "nested/home/workspace-edits"] {
        assert_eq!(
            fs::metadata(dir.join(path)).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

#[test]
fn home_created_between_preview_and_apply_needs_a_fresh_review() {
    let edit = Edit::new();
    let review = edit.preview("home");
    fs::create_dir(edit.0.path().join("home")).unwrap();
    edit.stale("home", "tester.toml", &review);
    success(edit.apply("home", "tester.toml", &edit.preview("home")));
}

#[test]
fn recovery_reports_growth_and_preserves_the_displaced_file_location() {
    use std::os::unix::fs::MetadataExt;

    let edit = Edit::new();
    let applied = success(edit.apply("home", "tester.toml", &edit.preview("home")));
    let id = applied["recovery"].as_str().unwrap();
    let recover = || success(edit.run("home", "missing.toml", &["recover", id]));
    let original = || {
        success(edit.run(
            "home",
            "missing.toml",
            &["recover", id, "--original", "note"],
        ))
    };
    let workspace = edit.0.path().join("ws");
    let note = workspace.join("note");
    let initial = recover();
    let first = &initial["files"][0]["observed"];
    assert_eq!(first["current"], "proposed");
    let name = first["preserved_name"].as_str().unwrap();
    let displaced = workspace.join(name);
    let check = |expected: &str| {
        let report = recover();
        let observed = &report["files"][0]["observed"];
        assert_eq!(observed["current"], expected, "{report}");
        assert_eq!(observed["preserved_name"], name);
        assert_eq!(original(), "first\n");
        assert_eq!(fs::read(&displaced).unwrap(), b"first\n");
    };
    for (text, expected) in [
        ("second\n!", "changed"),
        ("second!", "changed"),
        ("x", "changed"),
        ("first\n", "original"),
    ] {
        fs::write(&note, text).unwrap();
        check(expected);
        assert_eq!(fs::read_to_string(&note).unwrap(), text);
    }

    // A sparse file much larger than an edit must not need a content read.
    fs::File::options()
        .write(true)
        .open(&note)
        .unwrap()
        .set_len(32 * 1024 * 1024)
        .unwrap();
    let before = fs::metadata(&note).unwrap();
    check("changed");
    let after = fs::metadata(&note).unwrap();
    assert_eq!((before.ino(), before.len()), (after.ino(), after.len()));
    fs::remove_file(&note).unwrap();
    check("unavailable");
    assert!(!note.exists());

    fs::remove_file(displaced).unwrap();
    let report = recover();
    assert!(report["files"][0]["observed"]["preserved_name"].is_null());
    assert_eq!(original(), "first\n");
    assert!(!note.exists());
}

#[test]
fn revert_and_reapply_reviewed_edits_with_adjacent_deletions_and_repeated_text() {
    let edit = Edit::new();
    let root = edit.0.path();
    let note = root.join("ws/note");
    let original = "λω\nsecond\nend\n";
    let changed = "\nsecond\nsecond\n";
    fs::write(&note, original).unwrap();
    let request = json!({"edits":[
        {"path":"note","old_string":"ω","new_string":""},
        {"path":"note","old_string":"end","new_string":"second"},
        {"path":"note","old_string":"λ","new_string":""},
    ]});
    fs::write(root.join("request.json"), request.to_string()).unwrap();
    let applied = success(edit.apply("home", "tester.toml", &edit.preview("home")));
    let source = applied["recovery"].as_str().unwrap();
    assert_eq!(fs::read_to_string(&note).unwrap(), changed);

    let preview = success(edit.run("home", "tester.toml", &["revert", source]));
    assert_eq!(preview["status"], "review");
    assert_eq!(preview["files"][0]["new_string"], "λ");
    assert_eq!(preview["files"][1]["new_string"], "ω");
    assert_eq!(preview["files"][2]["old_string"], "second");
    assert_eq!(fs::read_to_string(&note).unwrap(), changed);
    let reverted = success(edit.run(
        "home",
        "tester.toml",
        &[
            "revert",
            source,
            "--confirm",
            preview["confirmation"].as_str().unwrap(),
        ],
    ));
    assert_eq!(fs::read_to_string(&note).unwrap(), original);
    let undo = reverted["recovery"].as_str().unwrap();
    let recovery = success(edit.run("home", "missing.toml", &["recover", undo]));
    assert_eq!(recovery["reverts"], source);
    assert!(recovery["recorded"].get("installed").is_none());

    let redo = success(edit.run("home", "tester.toml", &["revert", undo]));
    success(edit.run(
        "home",
        "tester.toml",
        &[
            "revert",
            undo,
            "--confirm",
            redo["confirmation"].as_str().unwrap(),
        ],
    ));
    assert_eq!(fs::read_to_string(&note).unwrap(), changed);
}

#[test]
fn revert_refuses_an_identical_replacement_inode_and_leaves_the_whole_batch_alone() {
    let edit = Edit::new();
    let root = edit.0.path();
    fs::write(root.join("ws/other"), "before\n").unwrap();
    let request = json!({"edits":[
        {"path":"note","old_string":"first","new_string":"second"},
        {"path":"other","old_string":"before","new_string":"after"},
    ]});
    fs::write(root.join("request.json"), request.to_string()).unwrap();
    let applied = success(edit.apply("home", "tester.toml", &edit.preview("home")));
    let id = applied["recovery"].as_str().unwrap();
    let review = success(edit.run("home", "tester.toml", &["revert", id]));
    fs::write(root.join("ws/replaced"), "after\n").unwrap();
    fs::rename(root.join("ws/replaced"), root.join("ws/other")).unwrap();

    let refused = edit.run(
        "home",
        "tester.toml",
        &[
            "revert",
            id,
            "--confirm",
            review["confirmation"].as_str().unwrap(),
        ],
    );
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("other: file changed"));
    assert_eq!(fs::read(root.join("ws/note")).unwrap(), b"second\n");
    assert_eq!(fs::read(root.join("ws/other")).unwrap(), b"after\n");
    let ids = success(edit.run("home", "missing.toml", &["recover"]));
    assert_eq!(ids["recovery"], json!([id]));
}

#[test]
fn revert_previews_legacy_manifests_and_refuses_an_unrecorded_outcome() {
    let edit = Edit::new();
    let applied = success(edit.apply("home", "tester.toml", &edit.preview("home")));
    let id = applied["recovery"].as_str().unwrap();
    let dir = edit.0.path().join("home/workspace-edits").join(id);
    let manifest = dir.join("review.json");
    let outcome = dir.join("result.json");
    let strip = |path: &std::path::Path, update: fn(&mut Value)| {
        let mut record = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        update(&mut record);
        fs::write(path, record.to_string()).unwrap();
    };
    strip(&manifest, |record| {
        record["review"]["files"][0]
            .as_object_mut()
            .unwrap()
            .remove("offset");
    });
    strip(&outcome, |record| {
        record.as_object_mut().unwrap().remove("installed");
    });
    let review = success(edit.run("home", "tester.toml", &["revert", id]));
    assert_eq!(review["files"][0]["old_string"], "second");
    assert_eq!(review["files"][0]["new_string"], "first");
    fs::remove_file(outcome).unwrap();
    let refusal = edit.run(
        "home",
        "tester.toml",
        &[
            "revert",
            id,
            "--confirm",
            review["confirmation"].as_str().unwrap(),
        ],
    );
    assert!(!refusal.status.success());
    assert!(String::from_utf8_lossy(&refusal.stderr).contains("no durable outcome"));
    assert_eq!(
        fs::read(edit.0.path().join("ws/note")).unwrap(),
        b"second\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn turn_history_survives_truncated_output_and_reviews_only_linked_edits() {
    let temp = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(calls_body(&[(
            "edit",
            "edit_files",
            r#"{"edits":[{"path":"note","old_string":"first","new_string":"second"},{"path":"other","old_string":"before","new_string":"after"}]}"#,
        )])),
        ok(text_body("Edited.")),
        ok(text_body("No further edits.")),
    ]).await;
    let mut setup = Setup::new(temp.path(), &server.url);
    setup.tools = &["edit_files", "read_file"];
    setup.grants_extra = "approval = {edit_files = 'ask'}";
    setup.limits = "tool_output_max_bytes = 40";
    let (mut engine, _) = setup.engine();
    struct ReviewFixture;
    #[async_trait::async_trait]
    impl soulsteads_harness::policy::Approver for ReviewFixture {
        async fn approve(
            &self,
            request: &soulsteads_harness::policy::ApprovalRequest,
            _: &tokio_util::sync::CancellationToken,
        ) -> soulsteads_harness::policy::ApprovalDecision {
            assert_eq!(request.tool, "edit_files");
            assert_eq!(request.arguments["files"].as_array().unwrap().len(), 2);
            soulsteads_harness::policy::ApprovalDecision::Allow {
                source: "fixture".into(),
            }
        }
    }
    engine.approver = std::sync::Arc::new(ReviewFixture);
    let workspace = setup.workspace();
    let note = workspace.join("note");
    let other = workspace.join("other");
    fs::write(&note, "first\n").unwrap();
    fs::write(&other, "before\n").unwrap();
    let run = |task: &str, session_id| {
        engine.run(
            soulsteads_harness::RunRequest {
                task: task.into(),
                session_id,
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            },
            tokio_util::sync::CancellationToken::new(),
        )
    };
    let first = run("Edit both files. PRIVATE_PROMPT", None).await.unwrap();
    assert_eq!(first.status, soulsteads_harness::RunStatus::Completed);
    let session = first.session_id.as_str();
    let journal = setup.session_path(session);
    let second = run("No tool work in this turn.", Some(session.into()))
        .await
        .unwrap();
    assert_eq!(second.status, soulsteads_harness::RunStatus::Completed);
    let journal_bytes = fs::read(&journal).unwrap();
    let rows = std::str::from_utf8(&journal_bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let attempt = rows
        .iter()
        .find(|row| row["kind"] == "tool_attempt")
        .unwrap();
    let source = attempt["attempt_id"].as_str().unwrap();
    let run_id = attempt["run_id"].as_str().unwrap();
    let other_run = rows
        .iter()
        .filter(|row| row["kind"] == "user_message")
        .last()
        .unwrap()["run_id"]
        .as_str()
        .unwrap();
    assert!(rows
        .iter()
        .any(|row| row["kind"] == "tool_result" && row["truncated"] == true));

    let evidence = || common::agent_report(temp.path(), session);
    let files = |report: Value| {
        report["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["kind"] == "file")
            .cloned()
            .collect::<Vec<_>>()
    };
    let report = evidence();
    assert!(!report.to_string().contains("PRIVATE_PROMPT"));
    assert!(!report.to_string().contains("second"));
    let applied = files(report);
    assert_eq!(applied.len(), 2, "{}", evidence());
    assert!(applied.iter().all(|f| f["current"] == "matches_edit"
        && f["attempt_id"] == source
        && f["run_id"] == run_id));
    let profile = setup.config_path();
    let saved = fs::read_to_string(&profile).unwrap();
    fs::write(
        &profile,
        saved.replace(
            "edit_files = 'ask'",
            "edit_files = 'ask', read_file = 'ask'",
        ),
    )
    .unwrap();
    assert!(files(evidence()).is_empty());
    fs::write(profile, saved).unwrap();
    assert_eq!(fs::read(&journal).unwrap(), journal_bytes);

    let edit = Edit(temp);
    let cli = |args: &[&str]| edit.run("home", "tester.toml", args);
    let list = || success(cli(&["history", session]));
    let review = |id| success(cli(&["turn", session, run_id, id]));
    let apply = |id, preview: &Value| {
        cli(&[
            "turn",
            session,
            run_id,
            id,
            "--confirm",
            preview["confirmation"].as_str().unwrap(),
        ])
    };
    let history = list();
    let turn = &history["turns"][0];
    assert_eq!(history["turns"].as_array().unwrap().len(), 1);
    assert_eq!(turn["turn"], 1);
    assert_eq!(turn["run"], run_id);
    assert_eq!(turn["edits"][0]["recovery"], source);
    assert_eq!(turn["edits"][0]["recorded"]["files"][1]["path"], "other");
    assert!(!history.to_string().contains("PRIVATE_PROMPT"));
    assert!(!cli(&["turn", session, other_run, source]).status.success());
    let narrower = workspace.join("narrow");
    fs::create_dir(&narrower).unwrap();
    assert!(!cli(&[
        "turn",
        session,
        run_id,
        source,
        "--workspace",
        narrower.to_str().unwrap()
    ])
    .status
    .success());

    let undo = review(source);
    assert_eq!(undo["files"][0]["old_string"], "second");
    assert_eq!(undo["files"][0]["new_string"], "first");
    assert_eq!(fs::read(&note).unwrap(), b"second\n");
    let undo = success(apply(source, &undo));
    let undo_id = undo["recovery"].as_str().unwrap();
    assert_eq!(fs::read(&note).unwrap(), b"first\n");
    assert_eq!(fs::read(&other).unwrap(), b"before\n");
    assert_eq!(
        list()["turns"][0]["edits"][0]["revisions"][0]["recovery"],
        undo_id
    );
    let after_undo = files(common::agent_report(edit.0.path(), session));
    assert_eq!(after_undo.len(), 2);
    assert!(after_undo.iter().all(|f| f["current"] == "original"));
    let redo = success(apply(undo_id, &review(undo_id)));
    let redo_id = redo["recovery"].as_str().unwrap();
    assert_eq!(fs::read(&note).unwrap(), b"second\n");
    assert_eq!(fs::read(&other).unwrap(), b"after\n");
    assert!(!cli(&["turn", session, run_id, source]).status.success());

    let pending = review(redo_id);
    fs::write(&other, "manual\n").unwrap();
    assert!(files(common::agent_report(edit.0.path(), session))
        .iter()
        .any(|f| f["path"] == "other" && f["current"] == "changed"));
    let refused = apply(redo_id, &pending);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("file changed"));
    assert_eq!(fs::read(&note).unwrap(), b"second\n");
    assert_eq!(fs::read(&other).unwrap(), b"manual\n");
    assert_eq!(fs::read(journal).unwrap(), journal_bytes);
    assert_eq!(server.requests.lock().unwrap().len(), 3);
}

#[test]
fn turn_history_can_link_a_complete_legacy_recovery_receipt() {
    let edit = Edit::new();
    let applied = success(edit.apply("home", "tester.toml", &edit.preview("home")));
    let id = applied["recovery"].as_str().unwrap();
    let mut setup = Setup::new(edit.0.path(), "http://localhost:8000/v1");
    setup.tools = &["edit_files"];
    let session = "legacy-edit-session";
    let run = "legacy-run";
    let attempt = uuid::Uuid::new_v4().to_string();
    let journal = setup.seed(
        session,
        &[
            rec("run_admitted", json!({"run_id":run})),
            rec(
                "user_message",
                json!({"run_id":run,"content":"Replace first"}),
            ),
            rec("run_started", json!({"run_id":run,"system_sha256":"test"})),
            rec(
                "assistant_message",
                json!({"run_id":run,"content":null,"tool_calls":[
            {"id":"call","name":"edit_files","arguments":"{}"}], "attempt_ids":[attempt]}),
            ),
            rec(
                "tool_attempt",
                json!({"run_id":run,"attempt_id":attempt,"call_id":"call",
            "name":"edit_files","arguments":"{}","effect":"mutating"}),
            ),
            rec(
                "tool_result",
                json!({"run_id":run,"attempt_id":attempt,"call_id":"call","status":"ok",
            "truncated":false,"content":applied.to_string()}),
            ),
            rec(
                "run_finished",
                json!({"run_id":run,"status":"completed","reason":null}),
            ),
        ],
    );
    let cli = |args: &[&str]| edit.run("home", "tester.toml", args);
    let history = success(cli(&["history", session, "--run", run]));
    assert_eq!(history["turns"][0]["edits"][0]["recovery"], id);
    let review = success(cli(&["turn", session, run, id]));
    assert_eq!(review["files"][0]["new_string"], "first");

    let text = fs::read_to_string(&journal).unwrap();
    fs::write(
        journal,
        text.replace("\"truncated\":false", "\"truncated\":true"),
    )
    .unwrap();
    let hidden = success(cli(&["history", session, "--run", run]));
    assert!(hidden["turns"][0]["edits"][0]["recovery"].is_null());
    assert!(!cli(&["turn", session, run, id]).status.success());
}
