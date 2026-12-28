mod common;
use common::*;
use serde_json::Value;
use soulsteads_harness::excerpt::review;
use std::{fs, os::unix::fs::symlink, process::Output};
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

#[tokio::test]
async fn confirms_the_exact_lines_and_destination_before_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("noted"))]).await;
    let s = Setup::new(dir.path(), &server.url);
    let path = s.workspace().join("notes λ");
    let original = "hidden-before\nλ\tone\r\n\"two\"\nsecret-after";
    fs::write(&path, original).unwrap();
    let spec = "notes λ:2-3";
    let preview = cli(&s, &["excerpt", spec]).await;
    assert!(preview.status.success(), "{preview:?}");
    let parsed: Value = serde_json::from_slice(&preview.stdout).unwrap();
    let attachment = parsed["attachment"].as_str().unwrap();
    let payload: Value = serde_json::from_str(attachment.lines().nth(1).unwrap()).unwrap();
    assert_eq!(payload["text"], "λ\tone\r\n\"two\"\n");
    assert_eq!(payload["file"], "notes λ");
    assert!(parsed["destination"]
        .as_str()
        .unwrap()
        .contains("fake-model"));
    assert!(!parsed.to_string().contains("/v1"));
    assert!(!parsed.to_string().contains("hidden-before"));
    assert!(!parsed.to_string().contains("secret-after"));
    let confirm = parsed["confirmation"].as_str().unwrap();
    let args = [
        "run",
        "--attach",
        spec,
        "--confirm-excerpt",
        confirm,
        "Read these lines",
    ];
    let mut other = args.to_vec();
    other.extend(["--model", "different"]);
    assert!(!cli(&s, &other).await.status.success());
    let changed_path = format!("{}/other", server.url);
    let same_origin = Setup::new(dir.path(), &changed_path);
    assert!(!cli(&same_origin, &args).await.status.success());
    assert!(!cli(&s, &["run", "--attach", spec, "Task"])
        .await
        .status
        .success());
    assert!(!cli(&s, &["run", "--confirm-excerpt", confirm, "Task"])
        .await
        .status
        .success());
    fs::write(&path, original.replace("one", "edit")).unwrap();
    let stale = cli(&s, &args).await;
    assert!(!stale.status.success());
    assert!(!s.home().join("agents").exists());
    assert!(server.requests.lock().unwrap().is_empty());
    fs::write(&path, original).unwrap();
    let out = cli(&s, &args).await;
    assert!(out.status.success(), "{out:?}");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let body: Value = serde_json::from_str(&requests[0]).unwrap();
    assert_eq!(
        body["messages"].as_array().unwrap().last().unwrap()["content"],
        format!("Read these lines\n\n{attachment}")
    );
}

#[test]
fn refuses_ungranted_reads_and_policy_floors() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Setup::new(dir.path(), "http://localhost:9000/v1");
    fs::write(s.workspace().join("a"), "ok").unwrap();
    let allowed = |setup: &Setup<'_>| review(&setup.loaded(), &setup.home(), None, "a:1-1").is_ok();
    s.tools = &[];
    assert!(!allowed(&s));
    s.tools = &["read_file"];
    assert!(allowed(&s));
    for mode in [
        "approval = {read_file = \"ask\"}",
        "approval = {read_file = \"deny\"}",
    ] {
        s.grants_extra = mode;
        assert!(!allowed(&s));
    }
    s.grants_extra = "";
    for floor in [
        "[hooks.before_tool]\nread_only=\"ask\"",
        "[hooks.before_tool]\nread_only=\"deny\"",
    ] {
        s.extra_toml = floor;
        assert!(!allowed(&s));
    }
}

#[test]
fn confines_files_and_refuses_missing_lines_or_unsafe_bytes_without_truncating() {
    let dir = tempfile::tempdir().unwrap();
    let s = Setup::new(dir.path(), "http://localhost:9000/v1");
    let root = s.workspace();
    let narrowed = root.join("nested");
    fs::create_dir(&narrowed).unwrap();
    fs::write(root.join("other"), "private").unwrap();
    fs::write(narrowed.join("a"), "one\ntwo").unwrap();
    symlink(root.join("other"), narrowed.join("link")).unwrap();
    fs::hard_link(root.join("other"), narrowed.join("alias")).unwrap();
    let config = s.loaded();
    let inspect = |spec: &str| review(&config, &s.home(), Some(&narrowed), spec);
    assert!(inspect("a:2-2").is_ok());
    for spec in [
        "a",
        "a:0-1",
        "a:1-3",
        "a:2-1",
        "a:1-201",
        "a:2",
        "a:1-1:1-2",
        "a:1-18446744073709551615",
        "/a:1-1",
        "../other:1-1",
        "other:1-1",
        "link:1-1",
        "alias:1-1",
        "https://example.invalid/a:1-1",
    ] {
        assert!(inspect(spec).is_err(), "{spec}");
    }
    for data in [
        vec![0xff],
        vec![0],
        vec![0x1b],
        "\u{202e}".as_bytes().to_vec(),
        vec![b'a'; 32769],
        vec![b'\t'; 32768],
        vec![b'a'; 8 * 1024 * 1024 + 1],
    ] {
        fs::write(narrowed.join("a"), data).unwrap();
        assert!(inspect("a:1-1").is_err());
    }
    fs::write(narrowed.join("a"), "ok").unwrap();
    assert!(review(&config, &narrowed.join("home"), Some(&narrowed), "a:1-1").is_err());
}

#[test]
fn excerpt_rejects_active_skill_roots_inside_the_workspace_grant() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Setup::new(dir.path(), "http://localhost:9000/v1");
    s.tools = &["read_file"];
    let ws = s.workspace();
    let skill = ws.join("skills/queue");
    let work = ws.join("work");
    fs::create_dir_all(&skill).unwrap();
    fs::create_dir(&work).unwrap();
    fs::write(skill.join("SKILL.md"), "private instructions").unwrap();
    fs::write(work.join("notes"), "selected").unwrap();
    s.extra_toml = "[skills]\nroots=['ws/skills']";
    for (selected, spec) in [
        (None, "skills/queue/SKILL.md:1-1"),
        (Some(work.as_path()), "notes:1-1"),
    ] {
        assert!(
            review(&s.loaded(), &s.home(), selected, spec).is_err(),
            "{spec}"
        );
    }
    assert!(!s.home().join("agents").exists());
}
