//! CLI coverage for bounded, private journal aggregation.
mod common;

use common::{calls_body, ok, start, text_body, Setup};
use serde_json::{json, Value};
use std::{fs, path::Path, process::Output};
use tokio::process::Command;

async fn cli(setup: &Setup<'_>, profile: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .arg("--config")
        .arg(profile)
        .arg("--home")
        .arg(setup.home())
        .args(args)
        .output()
        .await
        .unwrap()
}

fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn run_session(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    let header: Value =
        serde_json::from_slice(output.stdout.split(|b| *b == b'\n').next().unwrap()).unwrap();
    header["session_id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn stats_filters_projects_and_dates_without_replaying_or_disclosing_content() {
    const PRIVATE_TEXT: &str = "STATS_PRIVATE_37_6";
    let directory = tempfile::tempdir().unwrap();
    let provider = start(vec![
        ok(calls_body(&[(
            "read",
            "read_file",
            r#"{"path":"private.txt"}"#,
        )])),
        ok(text_body(PRIVATE_TEXT)),
        ok(text_body("Other project")),
    ])
    .await;
    let setup = Setup::new(directory.path(), &provider.url);
    let profile = setup.config_path();
    fs::write(setup.workspace().join("private.txt"), PRIVATE_TEXT).unwrap();
    let subproject = setup.workspace().join("subproject");
    fs::create_dir(&subproject).unwrap();
    let parent = run_session(cli(&setup, &profile, &["run", PRIVATE_TEXT]).await);
    let other = run_session(
        cli(
            &setup,
            &profile,
            &[
                "run",
                "--workspace",
                subproject.to_str().unwrap(),
                "Other task",
            ],
        )
        .await,
    );
    let forked = success(cli(&setup, &profile, &["fork", &parent]).await);
    assert!(forked["session_id"].is_string(), "{forked}");
    success(cli(&setup, &profile, &["sessions", "archive", &parent]).await);
    let other_path = setup.session_path(&other);
    let historical = fs::read_to_string(&other_path)
        .unwrap()
        .lines()
        .map(|line| {
            let mut record: Value = serde_json::from_str(line).unwrap();
            record["ts_ms"] = json!(1);
            format!("{record}\n")
        })
        .collect::<String>();
    fs::write(other_path, historical).unwrap();
    let before = fs::read(setup.session_path(&parent)).unwrap();

    let scoped = success(
        cli(
            &setup,
            &profile,
            &["stats", "--json", "--models", "--tools"],
        )
        .await,
    );
    assert_eq!(scoped["sessions"], 2, "{scoped}");
    assert_eq!(scoped["runs_started"], 1);
    assert_eq!(scoped["runs_finished"], 1);
    assert_eq!(scoped["usage"]["requests"], 2);
    assert_eq!(scoped["usage"]["unknown_requests"], 1);
    assert_eq!(scoped["usage"]["prompt_tokens"], 1);
    assert_eq!(scoped["usage"]["completion_tokens"], 1);
    assert_eq!(scoped["tool_counts"]["attempts"], 1);
    assert_eq!(scoped["tool_counts"]["ok"], 1);
    assert_eq!(scoped["tools"][0]["tool"], "read_file");
    assert_eq!(scoped["models"][0]["served_model"], Value::Null);
    assert_eq!(scoped["models"][1]["served_model"], "fake-served");

    let all = success(cli(&setup, &profile, &["stats", "--json", "--all-projects"]).await);
    assert_eq!(all["sessions"], 3);
    assert_eq!(all["usage"]["requests"], 3);
    assert!(all.get("tools").is_none());
    assert!(all.get("models").is_none());
    let recent = success(
        cli(
            &setup,
            &profile,
            &[
                "stats",
                "--json",
                "--all-projects",
                "--models",
                "--limit",
                "1",
                "--days",
                "1",
            ],
        )
        .await,
    );
    assert_eq!(recent["sessions"], 2);
    assert_eq!(recent["usage"]["requests"], 2);
    assert_eq!(recent["models"].as_array().unwrap().len(), 1);
    assert_eq!(recent["omitted_model_groups"], 1);

    assert_eq!(
        provider.requests.lock().unwrap().len(),
        3,
        "no extra inference requests"
    );
    assert_eq!(fs::read(setup.session_path(&parent)).unwrap(), before);
    for report in [&scoped, &all, &recent] {
        let raw = report.to_string();
        for private in [
            PRIVATE_TEXT,
            "private.txt",
            subproject.to_str().unwrap(),
            &parent,
            &other,
        ] {
            assert!(!raw.contains(private), "{raw}");
        }
    }
}

#[tokio::test]
async fn stats_surfaces_skipped_journals_without_repairing_them() {
    let dir = tempfile::tempdir().unwrap();
    let setup = Setup::new(dir.path(), "http://127.0.0.1:1/v1");
    let profile = setup.config_path();
    let empty = success(cli(&setup, &profile, &["stats", "--json"]).await);
    assert_eq!(empty["sessions"], 0);
    assert!(!setup.home().exists());

    let active = setup.seed("active-01", &[]);
    let lock = fs::File::create(active.with_extension("lock")).unwrap();
    lock.try_lock().unwrap();
    let corrupt = setup.seed("broken-01", &[]);
    let mut bytes = fs::read(&corrupt).unwrap();
    bytes.extend_from_slice(br#"{"kind":"unfinished"#);
    fs::write(&corrupt, &bytes).unwrap();
    let report = success(cli(&setup, &profile, &["stats", "--json"]).await);
    assert_eq!(report["sessions"], 0);
    assert_eq!(report["coverage"]["journals_seen"], 2);
    assert_eq!(report["coverage"]["skipped_live"], 1);
    assert_eq!(report["coverage"]["skipped_unreadable"], 1);
    assert_eq!(fs::read(&corrupt).unwrap(), bytes);
}
