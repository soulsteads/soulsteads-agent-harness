//! Drive the installed CLI against a scripted provider, without Workboard or Home.
mod common;

use common::*;
use serde_json::{json, Value};
use soulsteads_harness::instructions::sha256_hex;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

const ARTIFACT: &str = "greeting.json";
const WRONG: &str = "{\"template\":\"Welcome!\"}\n";
const CORRECT: &str = "{\"template\":\"Welcome, {name}!\"}\n";

// Small app behavior controlled by the test, not by the agent. Both outputs
// are plausible JSON; only the pinned correction handles a second visitor.
fn app_greeting(bytes: &str, name: &str) -> String {
    serde_json::from_str::<Value>(bytes).unwrap()["template"]
        .as_str()
        .unwrap()
        .replace("{name}", name)
}

fn fixture<'a>(dir: &'a Path, server: &'a FakeServer) -> (Setup<'a>, PathBuf) {
    let mut setup = Setup::new(dir, &server.url);
    setup.limits = "max_turns = 8\nmax_tool_calls = 4";
    let config = dir.join("agent.toml");
    std::fs::write(
        &config,
        format!(
            "{}\n[goal]\nartifact={ARTIFACT:?}\nsha256={:?}\n",
            setup.toml(),
            sha256_hex(CORRECT.as_bytes())
        ),
    )
    .unwrap();
    std::fs::write(setup.workspace().join(ARTIFACT), WRONG).unwrap();
    (setup, config)
}

fn invoke(setup: &Setup<'_>, config: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
    cmd.kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .arg("--config")
        .arg(config)
        .arg("--home")
        .arg(setup.home())
        .arg("run");
    cmd
}

#[tokio::test(flavor = "multi_thread")]
async fn rejects_plausible_wrong_bytes_and_recovers_without_replaying_or_a_new_prompt() {
    let args = json!({"path": ARTIFACT, "content": CORRECT}).to_string();
    let (server, entered, _release) = start_with_response_gate(
        vec![
            ok(text_body("Already fixed.")),
            ok(calls_body(&[("write-once", "write_file", &args)])),
            ok(text_body("Old process would have tried to finish here.")),
        ],
        2,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let (setup, config) = fixture(dir.path(), &server);
    assert_ne!(app_greeting(WRONG, "Lee"), "Welcome, Lee!");
    let mut running = invoke(&setup, &config)
        .arg("Fix the app so its greeting includes the visitor's name.")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), entered)
        .await
        .unwrap()
        .unwrap();
    let session_dir = setup.home().join("agents/tester/sessions");
    let sid = std::fs::read_dir(session_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .unwrap()
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let before = std::fs::read_to_string(setup.session_path(&sid)).unwrap();
    assert!(before.contains(&sha256_hex(WRONG.as_bytes())), "{before}");
    assert!(before.contains("does not match the operator"), "{before}");
    assert!(!before.contains("\"disposition\":\"verified\""));
    running.kill().await.unwrap();
    let artifact = setup.workspace().join(ARTIFACT);
    let corrected = std::fs::read_to_string(&artifact).unwrap();
    for visitor in ["Lee", "Sam"] {
        assert_eq!(
            app_greeting(&corrected, visitor),
            format!("Welcome, {visitor}!")
        );
    }

    let done = invoke(&setup, &config)
        .args(["--session", &sid, "--resume-goal"])
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&done.stdout);
    assert!(
        done.status.success() && stdout.contains("goal_verified"),
        "{done:?}"
    );
    let after = std::fs::read_to_string(setup.session_path(&sid)).unwrap();
    assert!(after.contains(&sha256_hex(CORRECT.as_bytes())));
    assert!(after.contains("\"disposition\":\"verified\""));
    let rows: Vec<Value> = after
        .lines()
        .map(|row| serde_json::from_str(row).unwrap())
        .collect();
    assert_eq!(
        rows.iter()
            .filter(|r| r["kind"] == "tool_attempt" && r["name"] == "write_file")
            .count(),
        1
    );
    assert_eq!(
        rows.iter().filter(|r| r["kind"] == "user_message").count(),
        1
    );
    assert_eq!(server.requests.lock().unwrap().len(), 3);

    // The journal still records prior verification, but readback must not
    // certify a changed subject or start another model run.
    std::fs::write(&artifact, WRONG).unwrap();
    let stale = invoke(&setup, &config)
        .args(["--session", &sid, "--resume-goal"])
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&stale.stdout);
    assert!(
        !stale.status.success() && stdout.contains("completed goal no longer verifies"),
        "{stale:?}"
    );
    assert_eq!(server.requests.lock().unwrap().len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn completed_artifact_readback_after_work_deadline_never_admits_another_run() {
    let server = start(vec![ok(text_body("The artifact is ready."))]).await;
    let root = tempfile::tempdir().unwrap();
    let (setup, config) = fixture(root.path(), &server);
    let artifact = setup.workspace().join(ARTIFACT);
    std::fs::write(&artifact, CORRECT).unwrap();
    let initial = invoke(&setup, &config)
        .arg("Verify the exact greeting artifact.")
        .output()
        .await
        .unwrap();
    assert!(initial.status.success(), "{initial:?}");
    let sid = std::str::from_utf8(&initial.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find_map(|row| row["session_id"].as_str().map(str::to_owned))
        .unwrap();
    let path = setup.session_path(&sid);
    let original = std::fs::read_to_string(&path).unwrap();
    assert!(original.contains(r#""disposition":"verified""#));

    // Inspection is historical, unlike explicit goal readback. Even after a
    // local file changes, the snapshot identifies its actual verifier type
    // without certifying current bytes, exposing its digest or requiring a
    // Workboard installation.
    std::fs::write(&artifact, WRONG).unwrap();
    for format in ["text", "html"] {
        let inspection = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .arg("--config")
            .arg(&config)
            .arg("--home")
            .arg(setup.home())
            .args(["goal-status", &sid, "--format", format])
            .output()
            .await
            .unwrap();
        assert!(inspection.status.success(), "{inspection:?}");
        let report = String::from_utf8(inspection.stdout).unwrap();
        assert!(
            report.contains("Local artifact digest evidence"),
            "{report}"
        );
        assert!(
            report.contains("Current file bytes have not been rechecked"),
            "{report}"
        );
        assert!(report.contains("explicit goal readback"), "{report}");
        assert!(
            !report.contains("Original verifier binding unavailable"),
            "{report}"
        );
        assert!(
            !report.contains("Workboard verification recorded"),
            "{report}"
        );
        assert!(
            !report.contains(ARTIFACT),
            "private artifact path exposed: {report}"
        );
        assert!(
            !report.contains(&sha256_hex(CORRECT.as_bytes())),
            "private digest exposed: {report}"
        );
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    assert_eq!(std::fs::read_to_string(&artifact).unwrap(), WRONG);
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    std::fs::write(&artifact, CORRECT).unwrap();
    // Model an already elapsed work deadline without timing-dependent sleeps;
    // leave the completed disposition, scope and cumulative usage intact.
    let elapsed = original
        .lines()
        .map(|line| {
            let mut row: Value = serde_json::from_str(line).unwrap();
            if row["kind"] == "goal_bound" {
                row["binding"]["deadline_ms"] = 1.into();
                row.to_string()
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    assert_ne!(elapsed, original);
    std::fs::write(&path, &elapsed).unwrap();

    let matched = invoke(&setup, &config)
        .args(["--session", &sid, "--resume-goal"])
        .output()
        .await
        .unwrap();
    assert!(matched.status.success(), "{matched:?}");
    assert!(String::from_utf8_lossy(&matched.stdout).contains("goal_verified"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), elapsed);

    std::fs::write(&artifact, WRONG).unwrap();
    let changed = invoke(&setup, &config)
        .args(["--session", &sid, "--resume-goal"])
        .output()
        .await
        .unwrap();
    assert_eq!(changed.status.code(), Some(8), "{changed:?}");
    assert!(String::from_utf8_lossy(&changed.stdout).contains("completed goal no longer verifies"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), elapsed);
    assert_eq!(std::fs::read_to_string(&artifact).unwrap(), WRONG);
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn local_goals_reject_automatically_injected_skill_tools_without_arming_a_session() {
    let server = start(vec![ok(text_body("The artifact is ready."))]).await;
    let root = tempfile::tempdir().unwrap();
    let (setup, config) = fixture(root.path(), &server);
    let artifact = setup.workspace().join(ARTIFACT);
    std::fs::write(&artifact, CORRECT).unwrap();
    let original = std::fs::read_to_string(&config).unwrap();
    let skill = root.path().join("skills/greeter");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: greeter\ndescription: Say hello\n---\nUse the greeting template.\n",
    )
    .unwrap();
    std::fs::write(
        &config,
        format!("{original}\n[skills]\nroots = [\"skills\"]\napproval = \"allow\"\n"),
    )
    .unwrap();
    let refused = invoke(&setup, &config)
        .arg("Verify the exact greeting artifact.")
        .output()
        .await
        .unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    let reply = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(
        reply.contains("only scoped file tools in the effective tool policy"),
        "{reply}"
    );
    assert!(server.requests.lock().unwrap().is_empty());
    let sessions = setup.home().join("agents/tester/sessions");
    assert!(!sessions.exists() || std::fs::read_dir(&sessions).unwrap().next().is_none());

    std::fs::write(&config, original).unwrap();
    let ordinary = invoke(&setup, &config)
        .arg("Verify the exact greeting artifact.")
        .output()
        .await
        .unwrap();
    assert!(ordinary.status.success(), "{ordinary:?}");
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn refuses_aliases_and_unbounded_files_even_when_the_model_claims_success() {
    let server = start(vec![ok(text_body("Fixed.")); 3]).await;
    let dir = tempfile::tempdir().unwrap();
    let (setup, config) = fixture(dir.path(), &server);
    let artifact = setup.workspace().join(ARTIFACT);
    let outside = dir.path().join("external.json");
    std::fs::write(&outside, CORRECT).unwrap();
    for case in 0..3 {
        std::fs::remove_file(&artifact).unwrap();
        match case {
            0 => std::os::unix::fs::symlink(&outside, &artifact).unwrap(),
            1 => std::fs::hard_link(&outside, &artifact).unwrap(),
            _ => std::fs::File::create(&artifact)
                .unwrap()
                .set_len(1024 * 1024 + 1)
                .unwrap(),
        }
        let result = invoke(&setup, &config)
            .arg("Check greeting.")
            .output()
            .await
            .unwrap();
        assert!(
            !result.status.success()
                && String::from_utf8_lossy(&result.stdout).contains("goal_evidence_unavailable"),
            "{result:?}"
        );
    }
    assert_eq!(server.requests.lock().unwrap().len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_correct_after_a_pre_write_crash_but_cannot_replace_the_reference_digest() {
    let args = json!({"path": ARTIFACT, "content": CORRECT}).to_string();
    let (server, first_call, _release) = start_with_response_gate(
        vec![
            ok(text_body("Killed before this response.")),
            ok(calls_body(&[("repair", "write_file", &args)])),
            ok(text_body("Corrected.")),
        ],
        0,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let (setup, config) = fixture(dir.path(), &server);
    let mut first = invoke(&setup, &config)
        .arg("Keep the exact visitor name in the greeting. Marker: H3_ORIGINAL_TASK")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), first_call)
        .await
        .unwrap()
        .unwrap();
    first.kill().await.unwrap();
    let sessions = setup.home().join("agents/tester/sessions");
    let sid = std::fs::read_dir(sessions)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .unwrap()
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let original = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        original.replace(
            &sha256_hex(CORRECT.as_bytes()),
            &sha256_hex(WRONG.as_bytes()),
        ),
    )
    .unwrap();
    let changed = invoke(&setup, &config)
        .args(["--session", &sid, "--resume-goal"])
        .output()
        .await
        .unwrap();
    assert!(!changed.status.success(), "{changed:?}");
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    assert_eq!(
        std::fs::read_to_string(setup.workspace().join(ARTIFACT)).unwrap(),
        WRONG
    );

    std::fs::write(&config, original).unwrap();
    let recovered = invoke(&setup, &config)
        .args(["--session", &sid, "--resume-goal"])
        .output()
        .await
        .unwrap();
    assert!(
        recovered.status.success()
            && String::from_utf8_lossy(&recovered.stdout).contains("goal_verified_done"),
        "{recovered:?}"
    );
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[1].contains("H3_ORIGINAL_TASK"));
    assert!(requests[1].contains("does not match the operator"));
    assert_eq!(
        std::fs::read_to_string(setup.workspace().join(ARTIFACT)).unwrap(),
        CORRECT
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn local_artifact_goal_cannot_enroll_a_background_workboard_worker() {
    let server = start(vec![ok(text_body("Checked the exact local artifact."))]).await;
    let root = tempfile::tempdir().unwrap();
    let (setup, config) = fixture(root.path(), &server);
    std::fs::write(setup.workspace().join(ARTIFACT), CORRECT).unwrap();
    let complete = invoke(&setup, &config)
        .arg("Verify the exact local artifact.")
        .output()
        .await
        .unwrap();
    assert!(complete.status.success(), "{complete:?}");
    let sid = String::from_utf8_lossy(&complete.stdout)
        .lines()
        .find_map(|line| {
            serde_json::from_str::<Value>(line)
                .ok()?
                .get("session_id")?
                .as_str()
                .map(str::to_owned)
        })
        .unwrap();
    let path = setup.session_path(&sid);
    let before = std::fs::read(&path).unwrap();
    let refused = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .args([
            "--config",
            config.to_str().unwrap(),
            "--home",
            setup.home().to_str().unwrap(),
        ])
        .args(["goal-worker", "enroll", &sid])
        .output()
        .await
        .unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stdout).contains("requires a Workboard goal"),
        "{refused:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}
