mod common;
use common::*;
use serde_json::Value;
use soulsteads_harness::journal::{catalog::Change, SessionStore};
use std::{fs, path::Path, process::Output};
use tokio::process::Command;

async fn cli(s: &Setup<'_>, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .arg("--config")
        .arg(s.config_path())
        .arg("--home")
        .arg(s.home())
        .args(args)
        .output()
        .await
        .unwrap()
}

fn value(out: Output) -> Value {
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

async fn start_session(s: &Setup<'_>, project: &Path, prompt: &str) -> String {
    let out = cli(
        s,
        &[
            "run",
            "--format",
            "jsonl",
            "--workspace",
            project.to_str().unwrap(),
            prompt,
        ],
    )
    .await;
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|v| v["type"] == "session_started")
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn relative_configured_project_matches_the_invoking_directory() {
    let root = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("Project answer"))]).await;
    let s = Setup::new(root.path(), &server.url);
    let config = root.path().join("profiles/test.toml");
    fs::create_dir_all(root.path().join("profiles/ws")).unwrap();
    fs::write(
        &config,
        s.toml().replace(s.workspace().to_str().unwrap(), "ws"),
    )
    .unwrap();
    let invoke = async |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .current_dir(root.path())
            .arg("--config")
            .arg(&config)
            .arg("--home")
            .arg(s.home())
            .args(args)
            .output()
            .await
            .unwrap()
    };
    let run = invoke(&["run", "First question"]).await;
    assert!(run.status.success(), "{run:?}");
    let list = value(invoke(&["sessions", "list"]).await);
    let session = &list["sessions"][0];
    assert_eq!(
        session["project"],
        s.workspace().canonicalize().unwrap().to_str().unwrap()
    );
    let id = session["session_id"].as_str().unwrap();
    value(invoke(&["sessions", "rename", id, "My project"]).await);
    let fork = value(invoke(&["fork", id]).await);
    let branches = value(invoke(&["sessions", "list", "--branches-of", id]).await);
    assert_eq!(branches["sessions"][0]["session_id"], fork["session_id"]);
    value(invoke(&["sessions", "archive", id]).await);
    let hidden = value(invoke(&["sessions", "list", "--archived"]).await);
    assert_eq!(hidden["sessions"][0]["title"], "My project");
    value(invoke(&["sessions", "restore", id]).await);
    // CLI overrides remain absolute and can only narrow the configured root.
    for path in ["ws", root.path().to_str().unwrap()] {
        let denied = invoke(&["sessions", "list", "--workspace", path]).await;
        assert!(!denied.status.success(), "{denied:?}");
    }
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn project_inventory_scopes_tool_free_sessions_and_preserves_lineage() {
    let root = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(text_body("Alpha answer")),
        ok(text_body("Beta answer")),
    ])
    .await;
    let mut s = Setup::new(root.path(), &server.url);
    s.tools = &[];
    let alpha = s.workspace().join("alpha");
    let beta = s.workspace().join("beta");
    for path in [&alpha, &beta] {
        fs::create_dir_all(path).unwrap();
    }
    let parent = start_session(&s, &alpha, "Alpha marker").await;
    let other = start_session(&s, &beta, "Beta marker").await;
    let a = alpha.to_str().unwrap();
    let b = beta.to_str().unwrap();
    let original = fs::read(s.session_path(&parent)).unwrap();
    let header: Value =
        serde_json::from_slice(original.split(|x| *x == b'\n').next().unwrap()).unwrap();
    assert!(header["workspace"].is_null());
    assert_eq!(
        header["local_project"],
        alpha.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(header["tools"], serde_json::json!([]));
    let list = value(cli(&s, &["sessions", "list", "--workspace", a]).await);
    assert_eq!(list["sessions"][0]["session_id"], parent);
    assert!(!list.to_string().contains("Beta marker"));
    let all = value(cli(&s, &["sessions", "list", "--all-projects"]).await);
    assert_eq!(all["sessions"].as_array().unwrap().len(), 2);
    assert!(all.to_string().contains(&other));
    for args in [
        vec!["sessions", "rename", &parent, "new", "--workspace", b],
        vec![
            "sessions",
            "rename",
            &parent,
            "two\nlines",
            "--workspace",
            a,
        ],
        vec!["sessions", "archive", &parent, "--workspace", b],
        vec!["run", "--session", &parent, "--workspace", b, "leak"],
        vec!["fork", &parent, "--workspace", b],
    ] {
        assert!(!cli(&s, &args).await.status.success(), "{args:?}");
    }
    value(
        cli(
            &s,
            &[
                "sessions",
                "rename",
                &parent,
                "Fresh title",
                "--workspace",
                a,
            ],
        )
        .await,
    );
    let fork = value(cli(&s, &["fork", &parent, "--workspace", a]).await);
    let child = fork["session_id"].as_str().unwrap();
    let family = value(
        cli(
            &s,
            &[
                "sessions",
                "list",
                "--workspace",
                a,
                "--branches-of",
                &parent,
            ],
        )
        .await,
    );
    assert_eq!(family["sessions"][0]["session_id"], child);
    assert_eq!(family["sessions"][0]["parent_session_id"], parent);
    let archived = ["sessions", "archive", &parent, "--workspace", a];
    for _ in 0..2 {
        value(cli(&s, &archived).await);
    }
    let active = value(cli(&s, &["sessions", "list", "--workspace", a]).await);
    assert_eq!(active["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(active["sessions"][0]["session_id"], child);
    let hidden = value(cli(&s, &["sessions", "list", "--archived", "--workspace", a]).await);
    assert_eq!(hidden["sessions"][0]["title"], "Fresh title");
    assert_eq!(hidden["sessions"][0]["archived"], true);
    let raw = value(cli(&s, &["sessions"]).await);
    assert_eq!(raw["sessions"].as_array().unwrap().len(), 3);
    value(cli(&s, &["sessions", "restore", &parent, "--workspace", a]).await);
    let active = value(cli(&s, &["sessions", "list", "--workspace", a]).await);
    assert!(active.to_string().contains("Fresh title"));
    assert_eq!(fs::read(s.session_path(&parent)).unwrap(), original);
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[test]
fn locked_foreign_and_malformed_metadata_are_refused_without_replacing_files() {
    let root = tempfile::tempdir().unwrap();
    let s = Setup::new(root.path(), "http://127.0.0.1:1/v1");
    let id = "session-one";
    let journal = s.seed(id, &[]);
    let store = SessionStore::new(&s.home(), s.agent);
    let ws = s.workspace().canonicalize().unwrap();
    let project = Some(ws.as_path());
    let original = fs::read(&journal).unwrap();
    let lock = store.lock(id).unwrap();
    assert!(store.change_session(id, project, Change::Archive).is_err());
    assert!(store
        .change_session(id, project, Change::Rename("blocked"))
        .is_err());
    drop(lock);
    assert!(SessionStore::new(&s.home(), "other")
        .change_session(id, project, Change::Restore)
        .is_err());
    let outside = root.path().join("outside");
    fs::write(&outside, "active").unwrap();
    std::os::unix::fs::symlink(&outside, journal.with_extension("archive")).unwrap();
    fs::hard_link(&outside, journal.with_extension("title")).unwrap();
    assert!(store.change_session(id, project, Change::Archive).is_err());
    assert!(store
        .change_session(id, project, Change::Rename("blocked"))
        .is_err());
    assert_eq!(fs::read_to_string(&outside).unwrap(), "active");
    assert_eq!(fs::read(&journal).unwrap(), original);
}

#[tokio::test]
async fn dropping_file_grants_keeps_the_project_on_resume_and_fork() {
    let root = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("first")), ok(text_body("second"))]).await;
    let mut s = Setup::new(root.path(), &server.url);
    s.tools = &["read_file"];
    let alpha = s.workspace().canonicalize().unwrap();
    let beta = alpha.join("beta");
    fs::create_dir(&beta).unwrap();
    let b = beta.to_str().unwrap();
    let parent = start_session(&s, &alpha, "alpha private").await;
    s.tools = &[];
    let before = fs::read(s.session_path(&parent)).unwrap();
    let refused = cli(
        &s,
        &[
            "run",
            "--workspace",
            b,
            "--session",
            &parent,
            "--allow-grants-change",
            "wrong project",
        ],
    )
    .await;
    assert!(!refused.status.success(), "{refused:?}");
    assert_eq!(fs::read(s.session_path(&parent)).unwrap(), before);
    let accepted = cli(
        &s,
        &[
            "run",
            "--session",
            &parent,
            "--allow-grants-change",
            "drop tools",
        ],
    )
    .await;
    assert!(accepted.status.success(), "{accepted:?}");
    let original = fs::read(s.session_path(&parent)).unwrap();
    let listed = value(cli(&s, &["sessions", "list"]).await);
    assert_eq!(listed["sessions"][0]["session_id"], parent);
    assert_eq!(listed["sessions"][0]["project"], alpha.to_str().unwrap());
    let fork = value(cli(&s, &["fork", &parent]).await);
    let child = fork["session_id"].as_str().unwrap();
    let forked = fs::read(s.session_path(child)).unwrap();
    let header: Value =
        serde_json::from_slice(forked.split(|x| *x == b'\n').next().unwrap()).unwrap();
    assert!(header["workspace"].is_null());
    assert_eq!(header["tools"], serde_json::json!([]));
    assert_eq!(header["local_project"], alpha.to_str().unwrap());
    for id in [&*parent, child] {
        for args in [
            vec!["run", "--workspace", b, "--session", id, "wrong project"],
            vec!["fork", id, "--workspace", b],
            vec!["sessions", "archive", id, "--workspace", b],
        ] {
            let out = cli(&s, &args).await;
            assert!(!out.status.success(), "{args:?} {out:?}");
        }
    }
    assert_eq!(fs::read(s.session_path(&parent)).unwrap(), original);
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        serde_json::from_str::<Value>(&requests[1]).unwrap()["tools"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
}

// Use a different cwd so the test also checks config-relative resolution.
async fn hermes_cli(s: &Setup<'_>, project: &str, workspace: &str, args: &[&str]) -> Output {
    let config = s.dir.join("hermes.toml");
    let text = format!(
        "[agent]\nid='tester'\n[agent.context]\nformat='hermes'\nroot='profile'\n{project}\n\
         [provider]\nbase_url='{}'\nmodel='fake-model'\n[grants]\ntools=[]\n{workspace}\n",
        s.url
    );
    fs::write(&config, text).unwrap();
    Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .current_dir(s.workspace())
        .arg("--config")
        .arg(config)
        .arg("--home")
        .arg(s.home())
        .args(args)
        .output()
        .await
        .unwrap()
}

#[tokio::test]
async fn hermes_project_scopes_local_history_without_granting_a_workspace() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let server = start((0..3).map(|_| ok(text_body("Recorded"))).collect()).await;
    let s = Setup::new(dir, &server.url);
    fs::create_dir_all(dir.join("profile")).unwrap();
    fs::write(dir.join("profile/SOUL.md"), "Test assistant").unwrap();
    for project in ["alpha", "beta"] {
        fs::create_dir_all(dir.join(project).join("api")).unwrap();
        fs::write(dir.join(project).join("AGENTS.md"), "Shared rules").unwrap();
    }
    let invoke = async |project: &str, workspace: &str, args: &[&str]| {
        hermes_cli(&s, project, workspace, args).await
    };
    let alpha = "project='alpha'\nproject_subdir='api'";
    let beta = "project='beta'";
    let run = invoke(alpha, "", &["run", "Alpha notes"]).await;
    assert!(run.status.success(), "{run:?}");
    let list = value(invoke(alpha, "", &["sessions", "list"]).await);
    let row = &list["sessions"][0];
    let id = row["session_id"].as_str().unwrap();
    assert_eq!(
        row["project"],
        dir.join("alpha").canonicalize().unwrap().to_str().unwrap()
    );
    let original = fs::read(s.session_path(id)).unwrap();
    let header: Value =
        serde_json::from_slice(original.split(|&x| x == b'\n').next().unwrap()).unwrap();
    assert_eq!(header["local_project"], row["project"]);
    assert!(header["workspace"].is_null());
    assert!(header.get("acp_cwd").is_none());
    assert_eq!(header["tools"], serde_json::json!([]));
    assert!(
        value(invoke(beta, "", &["sessions", "list"]).await)["sessions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let all = value(invoke(beta, "", &["sessions", "list", "--all-projects"]).await);
    assert_eq!(all["sessions"][0]["session_id"], id);
    for args in [
        vec![
            "run",
            "--session",
            id,
            "--allow-instruction-change",
            "--allow-grants-change",
            "Wrong project",
        ],
        vec!["fork", id],
        vec!["sessions", "rename", id, "Wrong title"],
        vec!["sessions", "archive", id],
        vec!["sessions", "list", "--branches-of", id],
        vec!["sessions", "list", "--workspace", dir.to_str().unwrap()],
    ] {
        let out = invoke(beta, "", &args).await;
        assert!(!out.status.success(), "{args:?} {out:?}");
    }
    assert_eq!(fs::read(s.session_path(id)).unwrap(), original);
    value(invoke(alpha, "", &["sessions", "rename", id, "Alpha title"]).await);
    let fork = value(invoke(alpha, "", &["fork", id]).await);
    let child = fork["session_id"].as_str().unwrap();
    let branch = value(
        invoke(
            "project='alpha'",
            "",
            &["sessions", "list", "--branches-of", id],
        )
        .await,
    );
    assert_eq!(branch["sessions"][0]["session_id"], child);
    let resume = invoke(alpha, "", &["run", "--session", child, "Continue"]).await;
    assert!(resume.status.success(), "{resume:?}");
    // When configured, the working checkout takes precedence over the rules tree.
    let run = invoke(alpha, "workspace='.'", &["run", "Working notes"]).await;
    assert!(run.status.success(), "{run:?}");
    let current = value(invoke(beta, "workspace='.'", &["sessions", "list"]).await);
    assert_eq!(current["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(
        current["sessions"][0]["project"],
        s.workspace().canonicalize().unwrap().to_str().unwrap()
    );
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for request in requests.iter() {
        let body: Value = serde_json::from_str(request).unwrap();
        assert!(body["tools"].as_array().is_none_or(Vec::is_empty));
    }
}

#[tokio::test]
async fn a_hermes_project_does_not_adopt_an_unscoped_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("Saved")), ok(text_body("Resumed"))]).await;
    let s = Setup::new(dir.path(), &server.url);
    fs::create_dir(dir.path().join("profile")).unwrap();
    fs::write(dir.path().join("profile/SOUL.md"), "Assistant").unwrap();
    fs::create_dir(dir.path().join("alpha")).unwrap();
    let invoke = async |project: &str, args: &[&str]| hermes_cli(&s, project, "", args).await;
    let run = invoke("", &["run", "Old notes"]).await;
    assert!(run.status.success(), "{run:?}");
    let project = "project='alpha'";
    let all = value(invoke(project, &["sessions", "list", "--all-projects"]).await);
    let old = &all["sessions"][0];
    assert!(old["project"].is_null());
    let id = old["session_id"].as_str().unwrap();
    let before = fs::read(s.session_path(id)).unwrap();
    for args in [
        vec!["run", "--session", id, "Continue"],
        vec!["fork", id],
        vec!["sessions", "rename", id, "Claimed"],
    ] {
        let out = invoke(project, &args).await;
        assert!(!out.status.success(), "{args:?} {out:?}");
    }
    assert_eq!(fs::read(s.session_path(id)).unwrap(), before);
    let resume = invoke("", &["run", "--session", id, "Continue"]).await;
    assert!(resume.status.success(), "{resume:?}");
    let list = value(invoke("", &["sessions", "list"]).await);
    assert_eq!(list["sessions"][0]["session_id"], id);
    assert!(list["sessions"][0]["project"].is_null());
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[path = "catalog/search.rs"]
mod search;
