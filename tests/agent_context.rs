//! Direct, opt-in OpenClaw workspace and Hermes profile loading.
mod common;

use common::{ok, start, text_body, Setup};
use soulsteads_harness::config::Config;
use soulsteads_harness::instructions::sha256_hex;
use soulsteads_harness::{build_offline_engine, Engine, HarnessError, RunRequest};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use tokio_util::sync::CancellationToken;

const OPENCLAW: &str = "[agent.context]\nformat='openclaw'\nroot='profile'\n";
const HERMES: &str = "[agent.context]\nformat='hermes'\nroot='profile'\nproject='project'\nproject_subdir='app/sub'\n";

fn write(dir: &Path, name: &str, text: &str) {
    let p = dir.join(name);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn engine(dir: &Path, context: &str) -> Result<Engine, HarnessError> {
    let mut s = Setup::new(dir, "http://localhost:8000/v1");
    s.extra_toml = context;
    let config = Config::load(&s.config_path())?;
    build_offline_engine(&config, &s.home(), None)
}

fn refused(dir: &Path, context: &str) {
    match engine(dir, context) {
        Ok(_) => panic!("unexpectedly loaded {context}"),
        Err(e) => assert!(e.to_string().contains("[agent.context]"), "{e}"),
    }
}

#[test]
fn openclaw_default_and_private_context_are_separate_from_event_guidance() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for name in [
        "AGENTS",
        "SOUL",
        "TOOLS",
        "IDENTITY",
        "BOOT",
        "BOOTSTRAP",
        "HEARTBEAT",
        "MEMORY",
        "USER",
    ] {
        write(
            dir,
            &format!("profile/{name}.md"),
            &format!("marker-{name}."),
        );
    }
    write(dir, "profile/memory/2026-05-28.md", "requested day");
    write(dir, "profile/memory/2026-05-27.md", "unselected day");
    write(dir, "profile/.env", "unrelated file");
    let plain = engine(dir, "").unwrap();
    assert!(!plain.system_prompt.contains("marker-"));
    let standard = engine(dir, OPENCLAW).unwrap();
    assert_eq!(standard.grants.tools, plain.grants.tools);
    assert_eq!(
        standard
            .instruction_provenance
            .iter()
            .map(|(s, _)| s.as_str())
            .collect::<Vec<_>>(),
        [
            "openclaw:AGENTS.md",
            "openclaw:SOUL.md",
            "openclaw:TOOLS.md",
            "openclaw:IDENTITY.md",
            "config:agent.instructions"
        ]
    );
    assert!(standard.system_prompt.ends_with("Be brief."));
    assert!(!standard.system_prompt.contains("requested day"));
    for event in ["boot", "bootstrap", "heartbeat"] {
        let e = engine(
            dir,
            &format!("{OPENCLAW}event='{event}'\nprivate_memory=true\ndaily_memory=['2026-05-28']"),
        )
        .unwrap();
        for name in ["USER", "MEMORY", &event.to_uppercase()] {
            let marker = format!("marker-{name}.");
            assert!(e.system_prompt.contains(&marker));
            assert!(!standard.system_prompt.contains(&marker));
        }
        assert_eq!(e.system_prompt.matches("marker-").count(), 7);
        assert!(e.system_prompt.contains("requested day"));
        assert!(!e.system_prompt.contains("unselected day"));
        assert!(!e.system_prompt.contains("unrelated file"));
        assert!(dir.join("profile/BOOTSTRAP.md").is_file());
    }
}

#[test]
fn hermes_nearest_project_file_wins_then_agents_chain_then_claude_then_cursor() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let profile = "profile/SOUL.md";
    write(dir, profile, "Persona");
    write(dir, "profile/memories/MEMORY.md", "durable facts");
    write(dir, "profile/memories/USER.md", "private preferences");
    write(dir, "project/.hermes.md", "root project");
    write(dir, "project/app/HERMES.md", "parent project");
    write(
        dir,
        "project/app/sub/.hermes.md",
        "\u{feff}---\r\ntags: [ignore]\r\n---\r\nlocal project",
    );
    write(dir, "project/AGENTS.md", "repo guidance");
    write(dir, "project/app/AGENTS.override.md", "override");
    write(dir, "project/app/AGENTS.md", "shadowed");
    write(dir, "project/app/sub/AGENTS.md", "\n ");
    write(dir, "project/app/sub/agents.md", "repo guidance\n");
    write(dir, "project/app/sub/CLAUDE.md", "tertiary");
    write(dir, "project/app/sub/.cursorrules", "fallback");
    write(dir, "project/app/sub/.cursor/rules/b.mdc", "rule B");
    write(dir, "project/app/sub/.cursor/rules/a.mdc", "rule A");
    let e = engine(dir, HERMES).unwrap();
    assert!(e.system_prompt.contains("Persona"));
    assert!(e.system_prompt.contains("local project"));
    for absent in [
        "durable facts",
        "private preferences",
        "ignore",
        "root project",
        "parent project",
        "repo guidance",
        "tertiary",
        "fallback",
    ] {
        assert!(!e.system_prompt.contains(absent), "{absent}");
    }
    fs::remove_file(dir.join("project/app/sub/.hermes.md")).unwrap();
    let e = engine(dir, &format!("{HERMES}private_memory=true")).unwrap();
    for expected in ["parent project", "private preferences", "durable facts"] {
        assert!(e.system_prompt.contains(expected));
    }
    for name in [".hermes.md", "app/HERMES.md"] {
        fs::remove_file(dir.join("project").join(name)).unwrap();
    }
    let text = engine(dir, HERMES).unwrap().system_prompt;
    assert_eq!(text.matches("repo guidance").count(), 1);
    assert!(text.find("repo guidance").unwrap() < text.find("override").unwrap());
    assert!(!text.contains("shadowed"));
    assert!(!text.contains("tertiary"));
    for name in [
        "AGENTS.md",
        "app/AGENTS.override.md",
        "app/AGENTS.md",
        "app/sub/agents.md",
    ] {
        fs::remove_file(dir.join("project").join(name)).unwrap();
    }
    let text = engine(dir, HERMES).unwrap().system_prompt;
    assert!(text.contains("tertiary"));
    assert!(!text.contains("fallback"));
    fs::remove_file(dir.join("project/app/sub/CLAUDE.md")).unwrap();
    let text = engine(dir, HERMES).unwrap().system_prompt;
    assert!(text.find("fallback").unwrap() < text.find("rule A").unwrap());
    assert!(text.find("rule A").unwrap() < text.find("rule B").unwrap());
}

#[test]
fn untrusted_paths_and_invalid_mix_of_options_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write(dir, "profile/SOUL.md", "Explicit only");
    write(dir, "project/app/sub/AGENTS.md", "guidance");
    for extra in [
        "daily_memory=['2026-05-28']",
        "private_memory=true\ndaily_memory=['2026-02-30']",
        "private_memory=true\ndaily_memory=['../outside']",
        "project='project'",
        "private_memory=true\n[a2a]\nenabled=true",
    ] {
        refused(dir, &format!("{OPENCLAW}{extra}"));
    }
    refused(dir, &HERMES.replace("app/sub", "../outside"));
    refused(dir, &HERMES.replace("app/sub", "/tmp"));
    refused(dir, &format!("{HERMES}event='heartbeat'"));
    refused(dir, &OPENCLAW.replace("profile", "ws"));
    symlink(dir.join("profile"), dir.join("ws/link")).unwrap();
    refused(dir, &OPENCLAW.replace("profile", "ws/link"));
    let mut setup = Setup::new(dir, "http://localhost:8000/v1");
    setup.extra_toml = OPENCLAW;
    assert!(
        build_offline_engine(&setup.loaded(), &setup.home(), Some(dir.join("profile"))).is_err()
    );
    symlink(dir.join("profile"), dir.join("project/link")).unwrap();
    refused(dir, &HERMES.replace("app/sub", "link"));
}

#[test]
fn selected_hermes_project_can_be_the_read_only_workspace_but_never_a_writer_or_profile_root() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write(dir, "profile/SOUL.md", "reviewer");
    write(dir, "ws/app/sub/HERMES.md", "review this package");
    let context = HERMES.replace("project='project'", "project='ws'");
    let mut setup = Setup::new(dir, "http://localhost:8000/v1");
    setup.tools = &["read_file", "list_dir", "search_files", "read_batch"];
    setup.extra_toml = &context;
    let e = build_offline_engine(&setup.loaded(), &setup.home(), None).unwrap();
    assert!(e.system_prompt.contains("review this package"));
    for tool in ["write_file", "edit_file"] {
        let grants = ["read_file", tool];
        let mut loaded = setup.loaded();
        loaded.config.grants.tools = grants.map(str::to_owned).to_vec();
        assert!(build_offline_engine(&loaded, &setup.home(), None).is_err());
    }
    let profile_overlap = context.replace("root='profile'", "root='ws'");
    setup.extra_toml = &profile_overlap;
    assert!(build_offline_engine(&setup.loaded(), &setup.home(), None).is_err());
}

#[test]
fn reads_are_bounded_regular_single_link_and_never_follow_descendant_links() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    write(dir, "profile/SOUL.md", "Good");
    write(dir, "outside", "Must not load");
    let path = dir.join("profile/TOOLS.md");
    symlink(dir.join("outside"), &path).unwrap();
    refused(dir, OPENCLAW);
    fs::remove_file(&path).unwrap();
    fs::hard_link(dir.join("outside"), &path).unwrap();
    refused(dir, OPENCLAW);
    fs::remove_file(&path).unwrap();
    fs::write(&path, [0xff]).unwrap();
    refused(dir, OPENCLAW);
    fs::write(&path, "a".repeat(64 * 1024 + 1)).unwrap();
    refused(dir, OPENCLAW);
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    refused(dir, OPENCLAW);
    fs::remove_dir(&path).unwrap();
    for name in ["AGENTS", "SOUL", "IDENTITY", "TOOLS"] {
        write(dir, &format!("profile/{name}.md"), &"a".repeat(64 * 1024));
    }
    write(dir, "profile/MEMORY.md", "one more file");
    refused(dir, &format!("{OPENCLAW}private_memory=true"));
}

#[tokio::test]
async fn remote_acp_cannot_admit_a_private_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(tmp.path(), "http://localhost:8000/v1");
    let context = format!("{OPENCLAW}private_memory=true");
    setup.extra_toml = &context;
    let err = soulsteads_harness::acp::serve_websocket(
        setup.loaded(),
        setup.home(),
        "127.0.0.1:0".parse().unwrap(),
        tmp.path().join("missing-token"),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("private_memory"), "{err}");
}

#[tokio::test]
async fn profile_change_is_pinned_on_resume_and_source_text_is_absent_from_the_journal() {
    let tmp = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("Recorded."))]).await;
    let mut setup = Setup::new(tmp.path(), &server.url);
    setup.extra_toml = OPENCLAW;
    let source = "Original persona.\n";
    write(tmp.path(), "profile/SOUL.md", source);
    let request = |session_id| RunRequest {
        task: "What is your purpose?".into(),
        session_id,
        ack_interrupted: vec![],
        allow_instruction_change: false,
        allow_grants_change: false,
    };
    let (initial, _) = setup.engine();
    let run = initial
        .run(request(None), CancellationToken::new())
        .await
        .unwrap();
    let journal = fs::read_to_string(setup.session_path(&run.session_id)).unwrap();
    assert!(!journal.contains(source.trim()));
    assert!(journal.contains("openclaw:SOUL.md"));
    assert!(journal.contains(&sha256_hex(source.as_bytes())));
    write(tmp.path(), "profile/SOUL.md", "Edited persona");
    let (next, _) = setup.engine();
    let err = next
        .run(request(Some(run.session_id)), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(err.code(), "instructions_changed");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains(source.trim()));
}

#[test]
fn direct_workspace_edit_refuses_review_and_apply_with_newly_selected_context() {
    for (context, path) in [
        (OPENCLAW.replace("profile", "ws"), "SOUL.md"),
        (
            HERMES.replace("project='project'", "project='ws'"),
            "app/sub/HERMES.md",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut setup = Setup::new(dir, "http://localhost:8000/v1");
        setup.tools = &["edit_files"];
        let source = setup.workspace().join(path);
        write(dir, "profile/SOUL.md", "reviewer");
        write(&setup.workspace(), path, "Use the checklist.");
        let request = serde_json::json!({"edits":[{"path":path,"old_string":"checklist","new_string":"plan"}]});
        write(dir, "request.json", &request.to_string());
        let edit = |s: &Setup, action: &str, args: &[&str]| {
            std::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
                .current_dir(dir)
                .arg("--config")
                .arg(s.config_path())
                .arg("--home")
                .arg(s.home())
                .args(["workspace-edit", action, "--edits", "request.json"])
                .args(args)
                .output()
                .unwrap()
        };
        // A receipt from before the operator made this a protected source
        // must never override current workspace authority.
        let previous = edit(&setup, "preview", &[]);
        assert!(previous.status.success(), "{previous:?}");
        let data: serde_json::Value = serde_json::from_slice(&previous.stdout).unwrap();
        let confirmation = data["confirmation"].as_str().unwrap();
        setup.extra_toml = &context;
        for attempt in [
            edit(&setup, "preview", &[]),
            edit(&setup, "apply", &["--confirm", confirmation]),
        ] {
            assert!(!attempt.status.success(), "{attempt:?}");
            assert!(
                String::from_utf8_lossy(&attempt.stderr).contains("control files"),
                "{attempt:?}"
            );
        }
        assert_eq!(fs::read_to_string(source).unwrap(), "Use the checklist.");
    }
}

#[test]
fn direct_command_admission_checks_the_profile_before_starting_a_connector() {
    let tmp = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(tmp.path(), "http://localhost:8000/v1");
    setup.tools = &["run_command"];
    let extra = format!(
        "{}[commands]\nsandbox='none'\nallow=[['pwd']]\n",
        OPENCLAW.replace("profile", "ws")
    );
    setup.extra_toml = &extra;
    write(&setup.workspace(), "SOUL.md", "reviewer");
    let result = soulsteads_harness::check_command_authority(&setup.loaded(), &setup.home(), None);
    assert!(result.unwrap_err().to_string().contains("[agent.context]"));
}
