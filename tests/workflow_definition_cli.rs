mod common;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::Duration,
};

const ENTRY: &str = "---\ntype: Workflow\ntitle: Review one change\nx-soulsteads-workflow:\n  version: '1'\n  start: ./steps/check.md\n---\nDo not execute this.\n";
const CHECK: &str = "---\ntype: Workflow Step\nx-soulsteads-step:\n  requires: [checks_recorded]\n  next: ./decide.md\n---\nPRIVATE_STEP_BODY\n";
const END: &str = "---\ntype: Workflow Step\nx-soulsteads-step:\n  requires:\n    - decision_recorded\n  end: true\n---\nReport the result.\n";

fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    fs::create_dir(root.path().join("steps")).unwrap();
    fs::write(root.path().join("WORKFLOW.md"), ENTRY).unwrap();
    fs::write(root.path().join("steps/check.md"), CHECK).unwrap();
    fs::write(root.path().join("steps/decide.md"), END).unwrap();
    root
}

fn inspect(root: &Path, gates: &[&str]) -> Output {
    inspect_with_limit(root, gates, None)
}

fn inspect_with_limit(root: &Path, gates: &[&str], nofile: Option<libc::rlim_t>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
    command
        .env("TOKIO_WORKER_THREADS", "2")
        .args(["--config", "absent.toml", "--home"])
        .arg(root.join("unused-home"))
        .args(["workflows", "inspect", "--root"])
        .arg(root);
    for gate in gates {
        command.args(["--known-gate", gate]);
    }
    if let Some(nofile) = nofile {
        // SAFETY: the pre-exec child only changes its own resource limit.
        unsafe {
            command.pre_exec(move || {
                let mut limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                limit.rlim_cur = limit.rlim_cur.min(nofile);
                if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let result = command.output().unwrap();
    assert!(!root.join("unused-home").exists());
    result
}

const GATES: &[&str] = &["checks_recorded", "decision_recorded"];
const FIRST_LITERAL: &str = "FIXTURE_FIRST_REPLY=with exact spacing ";
const LAST_LITERAL: &str = "FIXTURE_LAST_REPLY";

fn route_hash(root: &Path) -> Option<String> {
    let output = inspect(root, GATES);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    report["route_sha256"].as_str().map(str::to_owned)
}

fn config(root: &Path, url: &str, extra: &str) {
    let role = "---\ntype: Agent\ndescription: PRIVATE_AGENT_METADATA\nx-soulsteads-agent:\n  version: '1'\n  name: reviewer\n---\nPRIVATE_AGENT_BODY\n";
    fs::create_dir_all(root.join("teammates/reviewer")).unwrap();
    fs::write(root.join("teammates/reviewer/AGENT.md"), role).unwrap();
    fs::write(
        root.join("worker.toml"),
        format!(
            "[agent]\nid = 'reviewer'\ninstructions = 'PRIVATE_TOML_INSTRUCTION'\n[agent.definition]\nsha256 = '{:x}'\n[provider]\nbase_url = '{url}'\nmodel = 'fake-model'\n{extra}",
            Sha256::digest(role.as_bytes())
        ),
    )
    .unwrap();
}

fn home_command(root: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
    command
        .kill_on_drop(true)
        // This suite starts many CLI processes concurrently. Give each a
        // small scheduler so contention cannot exhaust its workflow budget.
        .env("TOKIO_WORKER_THREADS", "2")
        .current_dir(root)
        .env_remove("SOULSTEADS_HARNESS_CONFIG")
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .args(["--home", "run-home"]);
    command
}

fn workflow_action(
    root: &Path,
    action: &str,
    hash: &str,
    expects: &[&str],
) -> tokio::process::Command {
    let mut command = home_command(root);
    command
        .args(["--config", "worker.toml", "workflows", action, "--root"])
        .arg(root)
        .args(["--route-sha256", hash]);
    for expect in expects {
        command.args(["--expect", expect]);
    }
    command
}

fn run(root: &Path, hash: &str, expects: &[&str]) -> tokio::process::Command {
    workflow_action(root, "run", hash, expects)
}

fn default_run(root: &Path, hash: &str) -> tokio::process::Command {
    let first = format!("checks_recorded={FIRST_LITERAL}");
    let last = format!("decision_recorded={LAST_LITERAL}");
    run(root, hash, &[&first, &last])
}

async fn run_route(root: &Path, hash: &str) -> Output {
    tokio::time::timeout(Duration::from_secs(10), default_run(root, hash).output())
        .await
        .unwrap()
        .unwrap()
}

fn launch(root: &Path, hash: &str) -> tokio::process::Child {
    use std::process::Stdio;
    default_run(root, hash)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn report(output: &Output) -> Value {
    assert!(output.stderr.is_empty(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    for secret in [FIRST_LITERAL.trim_end(), LAST_LITERAL, "PRIVATE_STEP_BODY"] {
        assert!(!text.contains(secret), "report echoed {secret}");
    }
    serde_json::from_str(&text).unwrap()
}

fn journal(root: &Path, step: &Value) -> Vec<Value> {
    let sid = step["session_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .unwrap();
    let rid = step["run_id"].as_str().filter(|id| !id.is_empty()).unwrap();
    let records: Vec<Value> =
        fs::read_to_string(root.join(format!("run-home/agents/reviewer/sessions/{sid}.jsonl")))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    assert_eq!(records[0]["session_id"], sid);
    let runs: Vec<_> = records
        .iter()
        .filter(|row| row["kind"] == "run_started")
        .collect();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["run_id"], rid);
    assert_eq!(records.last().unwrap()["kind"], "run_finished");
    assert_eq!(records.last().unwrap()["run_id"], rid);
    records
}

#[cfg(target_os = "linux")]
mod durable_workflows {
    use super::*;

    const OWNER_ID: &str = "1eb6099b-f040-46ee-8d55-2744d292bc5a";
    const CLI_BOUND: Duration = Duration::from_secs(5);

    fn owner_path(root: &Path) -> PathBuf {
        root.join(format!(
            "run-home/agents/reviewer/sessions/{OWNER_ID}.jsonl"
        ))
    }

    async fn cli_output(command: &mut tokio::process::Command) -> Output {
        tokio::time::timeout(CLI_BOUND, command.output())
            .await
            .unwrap_or_else(|_| panic!("command did not exit within {CLI_BOUND:?}: {command:?}"))
            .unwrap()
    }

    async fn workflow_status(root: &Path) -> Value {
        let output = cli_output(home_command(root).args([
            "workflows",
            "status",
            "--agent",
            "reviewer",
            "--run-id",
            OWNER_ID,
        ]))
        .await;
        assert!(output.status.success(), "{output:?}");
        let status = report(&output);
        assert_eq!(status["run_id"], OWNER_ID);
        status
    }

    fn durable_action(
        root: &Path,
        verb: &str,
        hash: &str,
        expected_first: &str,
    ) -> tokio::process::Command {
        let first = format!("checks_recorded={expected_first}");
        let last = format!("decision_recorded={LAST_LITERAL}");
        let mut command = workflow_action(root, verb, hash, &[&first, &last]);
        command.args(["--run-id", OWNER_ID]);
        command
    }

    async fn stop_at_checkpoint(root: &Path, hash: &str) {
        let output = cli_output(
            durable_action(root, "run", hash, FIRST_LITERAL).args(["--stop-after", "1"]),
        )
        .await;
        assert!(output.status.success(), "{output:?}");
        let result = report(&output);
        assert_eq!(result["status"], "ready");
        assert_eq!(result["steps"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn portable_workflow_resumes_after_restart_and_refuses_changed_steps() {
        use common::{ok, start, text_body};
        let tmp = inline_fixture();
        let root = tmp.path();
        let server = start(vec![
            ok(text_body(FIRST_LITERAL)),
            ok(text_body(LAST_LITERAL)),
        ])
        .await;
        config(root, &server.url, "");
        let hash = route_hash(root).unwrap();
        stop_at_checkpoint(root, &hash).await;
        assert_eq!(
            workflow_status(root).await["steps"][0]["relative_path"],
            "WORKFLOW.yaml#check"
        );
        fs::write(
            root.join("WORKFLOW.yaml"),
            INLINE_YAML.replace("Report", "Modify"),
        )
        .unwrap();
        let refused = cli_output(&mut durable_action(root, "resume", &hash, FIRST_LITERAL)).await;
        assert_eq!(report(&refused)["reason"], "route_sha256_mismatch");
        assert_eq!(server.requests.lock().unwrap().len(), 1);
        fs::write(root.join("WORKFLOW.yaml"), INLINE_YAML).unwrap();
        for _ in 0..2 {
            let resumed =
                cli_output(&mut durable_action(root, "resume", &hash, FIRST_LITERAL)).await;
            assert!(resumed.status.success(), "{resumed:?}");
            let done = report(&resumed);
            assert_eq!(done["status"], "completed");
            assert_eq!(done["steps"][1]["relative_path"], "WORKFLOW.yaml#decide");
        }
        assert_eq!(server.requests.lock().unwrap().len(), 2);
    }

    async fn wait_for_provider(
        command: &mut tokio::process::Command,
        received: tokio::sync::oneshot::Receiver<()>,
    ) -> tokio::process::Child {
        let mut child = command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        tokio::time::timeout(CLI_BOUND, async {
            tokio::select! {
                seen = received => seen.expect("provider gate closed before receiving request"),
                early = child.wait() => {
                    let output = child.wait_with_output().await.unwrap();
                    panic!("workflow exited before its provider request: {early:?}; {output:?}");
                }
            }
            child
        })
        .await
        .expect("workflow did not reach the local provider")
    }

    #[tokio::test]
    async fn durable_checkpoint_resumes_only_the_remaining_step() {
        use common::{ok, start, text_body};
        let temp = fixture();
        let root = temp.path();
        let (evidence, artifact) = artifact_fixture(root);
        fs::write(
            root.join("steps/decide.md"),
            END.replace(
                "    - decision_recorded",
                "    - decision_recorded\n    - evidence_recorded",
            ),
        )
        .unwrap();
        let artifact = artifact.replacen("checks_recorded=", "evidence_recorded=", 1);
        let server = start(vec![
            ok(text_body(FIRST_LITERAL)),
            ok(text_body(LAST_LITERAL)),
        ])
        .await;
        config(root, &server.url, "");
        let inspected = report(&inspect(root, &[GATES[0], GATES[1], "evidence_recorded"]));
        let hash = inspected["route_sha256"].as_str().unwrap();
        let first = format!("checks_recorded={FIRST_LITERAL}");
        let last = format!("decision_recorded={LAST_LITERAL}");
        let action = |verb| {
            let mut command = workflow_action(root, verb, hash, &[&first, &last]);
            command
                .args(["--run-id", OWNER_ID, "--artifact-root"])
                .arg(&evidence)
                .args(["--expect-artifact", &artifact]);
            command
        };

        let start = cli_output(action("run").args(["--stop-after", "1"])).await;
        assert!(start.status.success(), "{start:?}");
        let ready = report(&start);
        assert_eq!(ready["run_id"], OWNER_ID);
        assert_eq!(ready["route_sha256"], hash);
        assert_eq!(ready["status"], "ready");
        assert_eq!(ready["next_step"], 1);
        assert_eq!(ready["next_actor"], "reviewer");
        assert_eq!(ready["steps"].as_array().unwrap().len(), 1);
        assert_eq!(server.requests.lock().unwrap().len(), 1);

        let owner = owner_path(root);
        let ready_bytes = fs::read(&owner).unwrap();
        // The read must not depend on policy/config or start a model turn.
        fs::rename(root.join("worker.toml"), root.join("offline.toml")).unwrap();
        let observed = workflow_status(root).await;
        for field in ["route_sha256", "status", "next_step", "next_actor", "steps"] {
            assert_eq!(observed[field], ready[field], "{field}");
        }
        assert_eq!(fs::read(&owner).unwrap(), ready_bytes);
        assert_eq!(server.requests.lock().unwrap().len(), 1);
        fs::rename(root.join("offline.toml"), root.join("worker.toml")).unwrap();

        let resumed = cli_output(&mut action("resume")).await;
        assert!(resumed.status.success(), "{resumed:?}");
        let completed = report(&resumed);
        assert_eq!(completed["run_id"], OWNER_ID);
        assert_eq!(completed["status"], "completed");
        assert_eq!(completed.get("next_step"), Some(&Value::Null));
        assert_eq!(
            completed["verification"],
            "reply_and_local_artifact_contracts"
        );
        let steps = completed["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0], ready["steps"][0]);
        assert_eq!(steps[0]["relative_path"], "steps/check.md");
        assert_eq!(steps[1]["relative_path"], "steps/decide.md");
        assert_ne!(steps[0]["session_id"], steps[1]["session_id"]);
        assert_ne!(steps[0]["run_id"], steps[1]["run_id"]);
        for step in steps {
            assert_ne!(step["session_id"], OWNER_ID);
            assert_ne!(step["run_id"], OWNER_ID);
            assert_eq!(journal(root, step).last().unwrap()["status"], "completed");
        }
        assert_eq!(
            steps[0]["gates"],
            json!([{"name":GATES[0],"status":"passed"}])
        );
        assert_eq!(
            steps[1]["gates"],
            json!([{"name":GATES[1],"status":"passed"},{"name":"evidence_recorded","status":"passed"}])
        );
        {
            let requests = server.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            let first: Value = serde_json::from_str(&requests[0]).unwrap();
            let last: Value = serde_json::from_str(&requests[1]).unwrap();
            assert!(last["tools"].as_array().is_none_or(Vec::is_empty));
            assert_eq!(last["model"], "fake-model");
            assert_eq!(
                last["messages"],
                json!([first["messages"][0], {"role":"user","content":"Report the result.\n"}])
            );
            for private in [
                FIRST_LITERAL.trim_end(),
                LAST_LITERAL,
                ARTIFACT_PATH,
                "PRIVATE_STEP_BODY",
            ] {
                assert!(!requests[1].contains(private));
            }
        }

        let completed_bytes = fs::read(&owner).unwrap();
        assert!(completed_bytes.starts_with(&ready_bytes));
        assert!(completed_bytes.len() > ready_bytes.len());
        let repeated = cli_output(&mut action("resume")).await;
        assert!(repeated.status.success(), "{repeated:?}");
        assert_eq!(report(&repeated), completed);
        assert_eq!(fs::read(owner).unwrap(), completed_bytes);
        assert_eq!(server.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn durable_owner_rejects_ordinary_session_mutations() {
        use common::{ok, start, text_body};
        let temp = fixture();
        let root = temp.path();
        let server = start(vec![
            ok(text_body(FIRST_LITERAL)),
            ok(text_body(LAST_LITERAL)),
        ])
        .await;
        config(root, &server.url, "");
        let hash = route_hash(root).unwrap();
        stop_at_checkpoint(root, &hash).await;
        let owner = owner_path(root);
        let original = fs::read(&owner).unwrap();
        for args in [
            &[
                "run",
                "--session",
                OWNER_ID,
                "fixture-only ordinary turn",
                "--allow-instruction-change",
                "--allow-grants-change",
            ][..],
            &[
                "context",
                "compact",
                "--session",
                OWNER_ID,
                "--allow-instruction-change",
                "--allow-grants-change",
            ],
            &["fork", OWNER_ID],
            &["observe", OWNER_ID],
            &["a2a", "receipts", OWNER_ID],
        ] {
            let output = cli_output(
                home_command(root)
                    .args(["--config", "worker.toml"])
                    .args(args),
            )
            .await;
            assert!(!output.status.success(), "{args:?}: {output:?}");
            assert_eq!(fs::read(&owner).unwrap(), original, "{args:?}");
            assert_eq!(server.requests.lock().unwrap().len(), 1, "{args:?}");
        }
        assert_eq!(workflow_status(root).await["status"], "ready");
        assert_eq!(fs::read(&owner).unwrap(), original);
        // A damaged fixture with only its first frame must not become an ordinary session.
        let boundary = original.iter().position(|b| *b == b'\n').unwrap() + 1;
        for bytes in [&original[..boundary], &original[..boundary + 20]] {
            fs::write(&owner, bytes).unwrap();
            let output = cli_output(home_command(root).args([
                "--config",
                "worker.toml",
                "run",
                "--session",
                OWNER_ID,
                "fixture-only ordinary turn",
            ]))
            .await;
            assert!(!output.status.success(), "{output:?}");
            assert_eq!(fs::read(&owner).unwrap(), bytes);
        }
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn durable_concurrent_resume_does_not_dispatch_a_second_writer() {
        use common::{ok, start_with_response_gate, text_body};
        let temp = fixture();
        let root = temp.path();
        let (server, received, release) = start_with_response_gate(
            vec![ok(text_body(FIRST_LITERAL)), ok(text_body(LAST_LITERAL))],
            1,
        )
        .await;
        config(root, &server.url, "");
        let hash = route_hash(root).unwrap();
        stop_at_checkpoint(root, &hash).await;
        let active = wait_for_provider(
            &mut durable_action(root, "resume", &hash, FIRST_LITERAL),
            received,
        )
        .await;
        assert_eq!(server.requests.lock().unwrap().len(), 2);
        let owner = owner_path(root);
        let reserved = fs::read(&owner).unwrap();

        let concurrent =
            cli_output(&mut durable_action(root, "resume", &hash, FIRST_LITERAL)).await;
        assert_eq!(concurrent.status.code(), Some(1), "{concurrent:?}");
        assert_eq!(fs::read(&owner).unwrap(), reserved);
        assert_eq!(server.requests.lock().unwrap().len(), 2);

        release.send(()).unwrap();
        let finished = tokio::time::timeout(CLI_BOUND, active.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(finished.status.success(), "{finished:?}");
        assert_eq!(report(&finished)["status"], "completed");
        assert_eq!(server.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn durable_status_does_not_resolve_a_killed_provider_reservation() {
        use common::{ok, start_with_response_gate, text_body};
        use std::os::unix::process::ExitStatusExt;
        let temp = fixture();
        let root = temp.path();
        let (server, received, release) = start_with_response_gate(
            vec![ok(text_body(FIRST_LITERAL)), ok(text_body(LAST_LITERAL))],
            0,
        )
        .await;
        config(root, &server.url, "");
        let hash = route_hash(root).unwrap();
        let mut active = wait_for_provider(
            &mut durable_action(root, "run", &hash, FIRST_LITERAL),
            received,
        )
        .await;
        let owner = owner_path(root);
        let reserved = fs::read(&owner).unwrap();

        // Tokio's Unix child kill is SIGKILL. Keep the response withheld through the
        // exit and subsequent status read; neither may wait for the provider.
        active.start_kill().unwrap();
        let killed = tokio::time::timeout(CLI_BOUND, active.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(killed.signal(), Some(libc::SIGKILL));
        let observed = workflow_status(root).await;
        assert_eq!(observed["route_sha256"], hash);
        assert_eq!(observed["status"], "reconciling");
        assert_eq!(observed["steps"], json!([]));
        assert_eq!(fs::read(owner).unwrap(), reserved);
        assert_eq!(server.requests.lock().unwrap().len(), 1);
        let resumed = cli_output(&mut durable_action(root, "resume", &hash, FIRST_LITERAL)).await;
        assert_eq!(resumed.status.code(), Some(1), "{resumed:?}");
        assert_eq!(report(&resumed), observed);
        assert_eq!(fs::read(owner_path(root)).unwrap(), reserved);
        assert_eq!(server.requests.lock().unwrap().len(), 1);
        drop(release);
    }

    #[tokio::test]
    async fn durable_resume_rejects_changed_run_authority_before_dispatch() {
        use common::{ok, start, text_body};
        let temp = fixture();
        let root = temp.path();
        let server = start(vec![
            ok(text_body(FIRST_LITERAL)),
            ok(text_body(LAST_LITERAL)),
        ])
        .await;
        config(root, &server.url, "");
        let hash = route_hash(root).unwrap();
        stop_at_checkpoint(root, &hash).await;
        let owner = owner_path(root);
        let original = fs::read(&owner).unwrap();
        let config_path = root.join("worker.toml");
        let original_config = fs::read_to_string(&config_path).unwrap();
        let last_step = root.join("steps/decide.md");

        for change in [
            "exact literal",
            "instructions",
            "model",
            "endpoint query",
            "re-pinned route metadata",
        ] {
            let mut pin = hash.clone();
            let mut first = FIRST_LITERAL;
            match change {
                // The prior gate has already passed. Even this trailing byte is pinned.
                "exact literal" => first = FIRST_LITERAL.trim_end(),
                "instructions" => fs::write(
                    &config_path,
                    original_config.replace("PRIVATE_TOML_INSTRUCTION", "CHANGED_TOML_INSTRUCTION"),
                )
                .unwrap(),
                "model" => fs::write(
                    &config_path,
                    original_config.replace("fake-model", "other-model"),
                )
                .unwrap(),
                "endpoint query" => fs::write(
                    &config_path,
                    original_config.replace(&server.url, &format!("{}?route=changed", server.url)),
                )
                .unwrap(),
                "re-pinned route metadata" => {
                    fs::write(
                        &last_step,
                        END.replace("type: Workflow Step", "type: Workflow Step\ntitle: edited"),
                    )
                    .unwrap();
                    pin = route_hash(root).unwrap();
                    assert_ne!(pin, hash);
                }
                _ => unreachable!(),
            }
            let denied = cli_output(&mut durable_action(root, "resume", &pin, first)).await;
            assert_eq!(denied.status.code(), Some(1), "{change}: {denied:?}");
            if change == "endpoint query" {
                assert_eq!(report(&denied)["reason"], "engine_setup_failed");
            }
            assert_eq!(fs::read(&owner).unwrap(), original, "{change}");
            assert_eq!(server.requests.lock().unwrap().len(), 1, "{change}");
            fs::write(&config_path, &original_config).unwrap();
            fs::write(&last_step, END).unwrap();
        }

        // The same ready journal remains runnable with the original authority.
        let restored = cli_output(&mut durable_action(root, "resume", &hash, FIRST_LITERAL)).await;
        assert!(restored.status.success(), "{restored:?}");
        assert_eq!(report(&restored)["status"], "completed");
        assert_eq!(server.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn durable_resume_keeps_the_original_deadline() {
        use common::{ok, start, text_body};
        let temp = fixture();
        let root = temp.path();
        let server = start(vec![
            ok(text_body(FIRST_LITERAL)),
            ok(text_body(LAST_LITERAL)),
        ])
        .await;
        config(root, &server.url, "[limits]\ndeadline_secs = 4\n");
        let hash = route_hash(root).unwrap();
        stop_at_checkpoint(root, &hash).await;
        assert_eq!(server.requests.lock().unwrap().len(), 1);

        // A complete budget after observing the checkpoint is necessarily past the
        // original ingress deadline, without guessing how long the first step took.
        tokio::time::sleep(Duration::from_secs(4)).await;
        let expired = cli_output(&mut durable_action(root, "resume", &hash, FIRST_LITERAL)).await;
        assert_eq!(expired.status.code(), Some(1), "{expired:?}");
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn durable_uses_the_pinned_direct_endpoint_despite_ambient_proxy_changes() {
        use common::{ok, start, text_body};
        let temp = fixture();
        let root = temp.path();
        let direct = start(vec![
            ok(text_body(FIRST_LITERAL)),
            ok(text_body(LAST_LITERAL)),
        ])
        .await;
        let proxy = start(vec![
            ok(text_body(FIRST_LITERAL)),
            ok(text_body(LAST_LITERAL)),
        ])
        .await;
        config(root, &direct.url, "");
        let hash = route_hash(root).unwrap();
        let set_proxy = |command: &mut tokio::process::Command| {
            command
                .env_remove("NO_PROXY")
                .env_remove("no_proxy")
                .env("HTTP_PROXY", &proxy.url)
                .env("http_proxy", &proxy.url);
        };
        // Verify the proxy fixture actually diverts an ordinary workflow.
        let mut old = default_run(root, &hash);
        set_proxy(&mut old);
        let output = cli_output(&mut old).await;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(proxy.requests.lock().unwrap().len(), 2);
        assert_eq!(direct.requests.lock().unwrap().len(), 0);
        stop_at_checkpoint(root, &hash).await;
        let mut resumed = durable_action(root, "resume", &hash, FIRST_LITERAL);
        set_proxy(&mut resumed);
        let output = cli_output(&mut resumed).await;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(report(&output)["status"], "completed");
        assert_eq!(proxy.requests.lock().unwrap().len(), 2);
        assert_eq!(direct.requests.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn run_validates_two_fresh_regular_turns_without_cross_step_context() {
    use common::{ok, start, text_body};
    let temp = fixture();
    let root = temp.path();
    let server = start(vec![
        ok(text_body(FIRST_LITERAL)),
        ok(text_body(LAST_LITERAL)),
    ])
    .await;
    config(root, &server.url, "");
    let hash = route_hash(root);
    let output = run_route(root, hash.as_deref().unwrap_or(&"0".repeat(64))).await;
    assert!(output.status.success(), "{output:?}");
    let result = report(&output);
    assert_eq!(result["status"], "completed");
    for feature_field in ["run_id", "next_step", "next_actor"] {
        assert!(result.get(feature_field).is_none(), "{result}");
    }
    assert_eq!(result["route_sha256"], hash.unwrap());
    let steps = result["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 2);
    assert_ne!(steps[0]["session_id"], steps[1]["session_id"]);
    assert_ne!(steps[0]["run_id"], steps[1]["run_id"]);
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    for (i, step) in steps.iter().enumerate() {
        assert_eq!(step["gates"], json!([{"name":GATES[i],"status":"passed"}]));
        assert_eq!(journal(root, step).last().unwrap()["status"], "completed");
        let request: Value = serde_json::from_str(&requests[i]).unwrap();
        assert!(request["tools"].as_array().is_none_or(Vec::is_empty));
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert!(messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("PRIVATE_TOML_INSTRUCTION"));
        assert!(messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("PRIVATE_AGENT_BODY"));
        let bodies = ["PRIVATE_STEP_BODY\n", "Report the result.\n"];
        assert_eq!(messages[1], json!({"role":"user","content":bodies[i]}));
        for secret in [
            FIRST_LITERAL.trim_end(),
            LAST_LITERAL,
            "PRIVATE_AGENT_METADATA",
        ] {
            assert!(!requests[i].contains(secret));
        }
    }
}

#[tokio::test]
async fn json_string_replies_match_the_unmodified_answer_including_provider_newlines() {
    use common::{ok, start, text_body};
    let temp = fixture();
    let root = temp.path();
    let reply = "\n\nFIXTURE_FIRST_REPLY=with exact spacing ";
    let server = start(vec![
        ok(text_body(reply)),
        ok(text_body(reply)),
        ok(text_body(LAST_LITERAL)),
    ])
    .await;
    config(root, &server.url, "");
    let hash = route_hash(root).unwrap();
    let plain = run_route(root, &hash).await;
    assert_eq!(plain.status.code(), Some(1));
    assert_eq!(report(&plain)["reason"], "reply_mismatch");

    let encoded = format!("checks_recorded={}", json!(reply));
    let last = format!("decision_recorded={LAST_LITERAL}");
    let output = run(root, &hash, &[&last])
        .args(["--expect-json", &encoded])
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let result = report(&output);
    assert_eq!(result["status"], "completed");
    assert_eq!(result["verification"], "reply_contract_only");
    let records = journal(root, &result["steps"][0]);
    assert!(records
        .iter()
        .any(|row| row["kind"] == "assistant_message" && row["content"] == reply));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests
        .iter()
        .all(|request| !request.contains("FIXTURE_FIRST_REPLY")));
}

#[tokio::test]
async fn invalid_json_string_expectations_are_refused_before_state() {
    let temp = fixture();
    let root = temp.path();
    let hash = route_hash(root).unwrap();
    for encoded in [
        "false",
        "{}",
        "2",
        "[]",
        "null",
        "bare",
        r#""\n ""#,
        r#""\u001b[2J""#,
        r#""\u0000""#,
        r#""\u2028""#,
        r#""a" "b""#,
        &json!("é".repeat(129)).to_string(),
    ] {
        let output = run(root, &hash, &["decision_recorded=last"])
            .args(["--expect-json", &format!("checks_recorded={encoded}")])
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{encoded:?}");
        assert_eq!(report(&output)["reason"], "invalid_gate_binding");
    }
    let duplicate = default_run(root, &hash)
        .args(["--expect-json", r#"checks_recorded="duplicate""#])
        .output()
        .await
        .unwrap();
    assert_eq!(report(&duplicate)["reason"], "duplicate_gate_binding");
    assert!(!root.join("run-home").exists());
}

fn artifact_run(
    root: &Path,
    hash: &str,
    artifact_root: Option<&Path>,
    replies: &[&str],
    artifacts: &[&str],
) -> tokio::process::Command {
    let mut cmd = run(root, hash, replies);
    if let Some(path) = artifact_root {
        cmd.arg("--artifact-root").arg(path);
    }
    for binding in artifacts {
        cmd.args(["--expect-artifact", binding]);
    }
    cmd
}

const ARTIFACT_BYTES: &[u8] = b"PRIVATE_ARTIFACT_BYTES\0\xff";
const ARTIFACT_PATH: &str = "receipts/private-fixture.bin";

fn artifact_fixture(root: &Path) -> (std::path::PathBuf, String) {
    let evidence = root.join("private-evidence");
    let path = evidence.join(ARTIFACT_PATH);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, ARTIFACT_BYTES).unwrap();
    (
        evidence,
        format!(
            "checks_recorded={ARTIFACT_PATH}={:x}",
            Sha256::digest(ARTIFACT_BYTES)
        ),
    )
}

#[tokio::test]
async fn artifact_gate_verifies_local_bytes_without_showing_them_to_the_model() {
    use common::{ok, start, text_body};
    let temp = fixture();
    let root = temp.path();
    let (evidence, first) = artifact_fixture(root);
    fs::write(
        root.join("steps/check.md"),
        CHECK.replace("[checks_recorded]", "[checks_recorded, first_reply]"),
    )
    .unwrap();
    let server = start(vec![
        ok(text_body(FIRST_LITERAL)),
        ok(text_body(LAST_LITERAL)),
        ok(text_body("unrelated model assertion")),
    ])
    .await;
    config(root, &server.url, "");
    let inspected = report(&inspect(
        root,
        &["checks_recorded", "first_reply", "decision_recorded"],
    ));
    let hash = inspected["route_sha256"].as_str().unwrap();
    let last = format!("decision_recorded={LAST_LITERAL}");
    let first_reply = format!("first_reply={FIRST_LITERAL}");
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        artifact_run(
            root,
            hash,
            Some(&evidence),
            &[&first_reply, &last],
            &[&first],
        )
        .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(out.status.success(), "{out:?}");
    let result = report(&out);
    assert_eq!(result["verification"], "reply_and_local_artifact_contracts");
    assert_eq!(
        result["steps"][0]["gates"],
        json!([{"name":"checks_recorded","status":"passed"},{"name":"first_reply","status":"passed"}])
    );
    assert_eq!(
        result["steps"][1]["gates"],
        json!([{"name":"decision_recorded","status":"passed"}])
    );
    let failed = tokio::time::timeout(
        Duration::from_secs(10),
        artifact_run(
            root,
            hash,
            Some(&evidence),
            &[&first_reply, &last],
            &[&first],
        )
        .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(failed.status.code(), Some(1));
    let refused = report(&failed);
    assert_eq!(refused["reason"], "reply_mismatch");
    assert_eq!(refused["steps"].as_array().unwrap().len(), 1);
    assert_eq!(
        refused["steps"][0]["gates"],
        json!([{"name":"checks_recorded","status":"passed"},{"name":"first_reply","status":"failed"}])
    );
    let capture = server.requests.lock().unwrap();
    assert_eq!(capture.len(), 3);
    for secret in [
        "PRIVATE_ARTIFACT_BYTES",
        ARTIFACT_PATH,
        evidence.to_str().unwrap(),
        first.rsplit_once('=').unwrap().1,
    ] {
        assert!(
            capture.iter().all(|request| !request.contains(secret)),
            "artifact input leaked to provider"
        );
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains(secret),
            "artifact input leaked to report"
        );
    }
    assert_eq!(
        fs::read(evidence.join(ARTIFACT_PATH)).unwrap(),
        ARTIFACT_BYTES
    );
}

#[tokio::test]
async fn artifact_gate_checks_current_bytes_and_blocks_the_next_turn() {
    use common::{ok, start_with_response_gate, text_body};
    let temp = fixture();
    let root = temp.path();
    let (evidence, first) = artifact_fixture(root);
    let (server, received, release) = start_with_response_gate(
        vec![
            ok(text_body("The artifact is correct.")),
            ok(text_body(LAST_LITERAL)),
        ],
        0,
    )
    .await;
    config(root, &server.url, "");
    let hash = route_hash(root).unwrap();
    let last = format!("decision_recorded={LAST_LITERAL}");
    let child = artifact_run(root, &hash, Some(&evidence), &[&last], &[&first])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), received)
        .await
        .unwrap()
        .unwrap();
    fs::write(
        evidence.join(ARTIFACT_PATH),
        b"changed after the turn began",
    )
    .unwrap();
    release.send(()).unwrap();
    let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let result = report(&out);
    assert_eq!(result["status"], "failed");
    assert_eq!(result["reason"], "artifact_sha256_mismatch");
    assert_eq!(result["steps"].as_array().unwrap().len(), 1);
    assert_eq!(
        result["steps"][0]["gates"],
        json!([{"name":"checks_recorded","status":"failed"}])
    );
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    assert_eq!(
        journal(root, &result["steps"][0]).last().unwrap()["status"],
        "completed"
    );
}

#[tokio::test]
async fn artifact_only_route_requires_the_bound_file_even_when_the_model_claims_success() {
    use common::{ok, start, text_body};
    use std::os::unix::fs::symlink;

    for variant in [
        "regular",
        "missing",
        "root_link",
        "directory_link",
        "leaf_link",
        "hardlink",
        "oversize",
        "fifo",
    ] {
        let temp = fixture();
        let root = temp.path();
        let (mut evidence, _) = artifact_fixture(root);
        let leaf = evidence.join(ARTIFACT_PATH);
        let mut pin = Sha256::digest(ARTIFACT_BYTES);
        match variant {
            "regular" => {}
            "missing" => fs::remove_file(&leaf).unwrap(),
            "root_link" => {
                let new_root = root.join("not-the-operator-root");
                symlink(&evidence, &new_root).unwrap();
                evidence = new_root;
            }
            "directory_link" => {
                let real = root.join("elsewhere");
                let receipts = leaf.parent().unwrap();
                fs::rename(receipts, &real).unwrap();
                symlink(&real, receipts).unwrap();
            }
            "leaf_link" => {
                let real = root.join("elsewhere.bin");
                fs::rename(&leaf, &real).unwrap();
                symlink(&real, &leaf).unwrap();
            }
            "hardlink" => fs::hard_link(&leaf, root.join("extra.bin")).unwrap(),
            "oversize" => {
                let bytes = vec![3; 16 * 1024 + 1];
                fs::write(&leaf, &bytes).unwrap();
                pin = Sha256::digest(&bytes);
            }
            "fifo" => {
                use std::os::unix::ffi::OsStrExt;
                fs::remove_file(&leaf).unwrap();
                let path = std::ffi::CString::new(leaf.as_os_str().as_bytes()).unwrap();
                // SAFETY: path names a fixture-owned leaf and remains valid for the call.
                assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            }
            _ => unreachable!(),
        }
        fs::write(
            root.join("WORKFLOW.md"),
            ENTRY.replace("check.md", "decide.md"),
        )
        .unwrap();
        let server = start(vec![ok(text_body("I verified the artifact."))]).await;
        config(root, &server.url, "");
        let hash = route_hash(root).unwrap();
        let last = format!("decision_recorded={ARTIFACT_PATH}={pin:x}");
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            artifact_run(root, &hash, Some(&evidence), &[], &[&last]).output(),
        )
        .await
        .unwrap()
        .unwrap();
        let result = report(&out);
        assert_eq!(
            result["verification"], "local_artifact_contract_only",
            "{variant}"
        );
        assert_eq!(server.requests.lock().unwrap().len(), 1, "{variant}");
        let gate_status = if variant == "regular" {
            assert!(out.status.success(), "{result}");
            assert_eq!(result["status"], "completed");
            "passed"
        } else {
            assert_eq!(out.status.code(), Some(1), "{variant}: {result}");
            assert_eq!(result["status"], "failed");
            assert_eq!(result["reason"], "artifact_unavailable", "{variant}");
            "failed"
        };
        assert_eq!(
            result["steps"][0]["gates"],
            json!([{"name":"decision_recorded","status":gate_status}])
        );
    }
}

#[tokio::test]
async fn artifact_bindings_are_refused_before_state_or_inference() {
    use common::start;
    let temp = fixture();
    let root = temp.path();
    let (evidence, first) = artifact_fixture(root);
    let server = start(vec![]).await;
    config(root, &server.url, "");
    let hash = route_hash(root).unwrap();
    let last = format!("decision_recorded={LAST_LITERAL}");
    let invalid = format!(
        "checks_recorded=receipts/../private-fixture.bin={}",
        "1".repeat(64)
    );
    let invalid_pin = format!("checks_recorded={ARTIFACT_PATH}={}", "A".repeat(64));
    let duplicate = format!("checks_recorded={FIRST_LITERAL}");
    let cases = [
        (
            None,
            vec![last.as_str()],
            vec![first.as_str()],
            "artifact_root_required",
        ),
        (
            Some(evidence.as_path()),
            vec![last.as_str()],
            vec![],
            "unused_artifact_root",
        ),
        (
            Some(evidence.as_path()),
            vec![last.as_str()],
            vec![invalid.as_str()],
            "invalid_artifact_binding",
        ),
        (
            Some(evidence.as_path()),
            vec![last.as_str()],
            vec![invalid_pin.as_str()],
            "invalid_artifact_binding",
        ),
        (
            Some(evidence.as_path()),
            vec![last.as_str(), duplicate.as_str()],
            vec![first.as_str()],
            "duplicate_gate_binding",
        ),
    ];
    for (source, replies, artifacts, reason) in cases {
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            artifact_run(root, &hash, source, &replies, &artifacts).output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert_eq!(report(&out)["reason"], reason);
        assert!(!root.join("run-home").exists());
    }
    assert!(server.requests.lock().unwrap().is_empty());
}

fn numbered_route(root: &Path, count: usize, gates_per_step: usize) -> Vec<String> {
    fs::write(
        root.join("WORKFLOW.md"),
        ENTRY.replace("check.md", "step-0.md"),
    )
    .unwrap();
    let mut names = vec![];
    for i in 0..count {
        let gates: Vec<_> = (0..gates_per_step)
            .map(|j| format!("gate-{i}-{j}"))
            .collect();
        let edge = if i + 1 == count {
            "end: true".to_owned()
        } else {
            format!("next: ./step-{}.md", i + 1)
        };
        fs::write(
            root.join(format!("steps/step-{i}.md")),
            format!("---\ntype: Workflow Step\nx-soulsteads-step:\n  requires: [{}]\n  {edge}\n---\nTask number {i}.\n", gates.join(", ")),
        )
        .unwrap();
        names.extend(gates);
    }
    names
}

#[tokio::test]
async fn run_accepts_the_full_v1_route_and_binding_budget() {
    use common::{ok, start, text_body};
    for count in [1, 32] {
        let temp = fixture();
        let root = temp.path();
        let server = start(vec![ok(text_body("fixture accepted")); count]).await;
        config(root, &server.url, "[limits]\ndeadline_secs = 30\n");
        let names = numbered_route(root, count, 8);
        let refs: Vec<_> = names.iter().map(String::as_str).collect();
        let inspection = report(&inspect(root, &refs));
        let hash = inspection["route_sha256"].as_str().unwrap();
        let bindings: Vec<_> = names
            .iter()
            .map(|name| format!("{name}=fixture accepted"))
            .collect();
        let mut refs: Vec<_> = bindings.iter().map(String::as_str).collect();
        if count == 32 {
            refs.push("extra=fixture accepted");
            let refused =
                tokio::time::timeout(Duration::from_secs(5), run(root, hash, &refs).output())
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(refused.status.code(), Some(1));
            assert_eq!(report(&refused)["reason"], "too_many_gate_bindings");
            refs.pop();
            numbered_route(root, count + 1, 8);
            let refused =
                tokio::time::timeout(Duration::from_secs(5), run(root, hash, &refs).output())
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(refused.status.code(), Some(1));
            assert_eq!(report(&refused)["reason"], "invalid_workflow_route");
            assert!(!root.join("run-home").exists());
            assert!(server.requests.lock().unwrap().is_empty());
            numbered_route(root, count, 8);
        }
        let output = tokio::time::timeout(Duration::from_secs(30), run(root, hash, &refs).output())
            .await
            .unwrap()
            .unwrap();
        let result = report(&output);
        assert!(output.status.success(), "{result}");
        assert_eq!(result["status"], "completed");
        let steps = result["steps"].as_array().unwrap();
        assert_eq!(steps.len(), count);
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), count);
        let mut session_ids = std::collections::HashSet::new();
        for (i, (step, request)) in steps.iter().zip(requests.iter()).enumerate() {
            assert_eq!(step["relative_path"], format!("steps/step-{i}.md"));
            assert!(session_ids.insert(step["session_id"].as_str().unwrap()));
            assert_eq!(journal(root, step).last().unwrap()["status"], "completed");
            let expected: Vec<_> = (0..8)
                .map(|j| json!({"name":format!("gate-{i}-{j}"),"status":"passed"}))
                .collect();
            assert_eq!(step["gates"], json!(expected));
            let request: Value = serde_json::from_str(request).unwrap();
            let messages = request["messages"].as_array().unwrap();
            assert_eq!(messages.len(), 2);
            assert_eq!(
                messages[1],
                json!({"role":"user","content":format!("Task number {i}.\n")})
            );
        }
    }
}

#[tokio::test]
async fn one_failed_gate_on_a_middle_step_blocks_all_remaining_steps() {
    use common::{ok, start, text_body};
    let temp = fixture();
    let root = temp.path();
    let server = start(vec![
        ok(text_body("fixture accepted")),
        ok(text_body("fixture different")),
        ok(text_body("fixture accepted")),
    ])
    .await;
    config(root, &server.url, "");
    let mut names = numbered_route(root, 3, 2);
    // Reuse a gate that passed on step zero. That prior result must not
    // satisfy the same gate on step one, even when another gate passes.
    let middle = root.join("steps/step-1.md");
    fs::write(
        &middle,
        fs::read_to_string(&middle)
            .unwrap()
            .replace("gate-1-1", "gate-0-1"),
    )
    .unwrap();
    names.retain(|name| name != "gate-1-1");
    let refs: Vec<_> = names.iter().map(String::as_str).collect();
    let inspection = report(&inspect(root, &refs));
    let hash = inspection["route_sha256"].as_str().unwrap();
    let bindings: Vec<_> = names
        .iter()
        .map(|name| {
            let expected = if name == "gate-1-0" {
                "fixture different"
            } else {
                "fixture accepted"
            };
            format!("{name}={expected}")
        })
        .collect();
    let refs: Vec<_> = bindings.iter().map(String::as_str).collect();
    let output = tokio::time::timeout(Duration::from_secs(10), run(root, hash, &refs).output())
        .await
        .unwrap()
        .unwrap();
    let result = report(&output);
    assert_eq!(output.status.code(), Some(1), "{result}");
    assert_eq!(result["reason"], "reply_mismatch", "{result}");
    let steps = result["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 2);
    assert_eq!(
        steps[1]["gates"],
        json!([
            {"name":"gate-1-0","status":"passed"},
            {"name":"gate-0-1","status":"failed"},
        ])
    );
    assert_eq!(server.requests.lock().unwrap().len(), 2);
    assert_eq!(
        fs::read_dir(root.join("run-home/agents/reviewer/sessions"))
            .unwrap()
            .filter(|entry| entry
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "jsonl"))
            .count(),
        2
    );
}

#[tokio::test]
async fn capable_configs_are_refused_before_any_provider_or_session() {
    use common::{ok, start, text_body};
    let temp = fixture();
    let root = temp.path();
    let server = start(vec![ok(text_body(FIRST_LITERAL))]).await;
    let hash = route_hash(root).unwrap();
    for (capability, extra) in [
        ("workspace", "[grants]\nworkspace = '.'\n"),
        ("tools", "[grants]\nworkspace = '.'\ntools = ['read_file']\n"),
        ("skills", "[skills]\nroots = ['skills']\n"),
        ("before_stop", "[hooks.before_stop]\nenabled = true\nprompt = 'Check report'\n"),
        ("MCP", "[[mcp_servers]]\nname = 'fixture'\ntransport = 'stdio'\ncommand = '/nonexistent-fixture'\n"),
        ("provider extensions", "[provider.extra_body]\nfunctions = []\n"),
        ("stream retry", "[limits]\nretry_interrupted_stream = true\n"),
    ] {
        config(root, &server.url, extra);
        let output = run_route(root, &hash).await;
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 0, "{capability} called the model");
        assert!(!root.join("run-home").exists(), "{capability}");
        assert_eq!(output.status.code(), Some(1), "{capability}: {output:?}");
        let result = report(&output);
        assert_eq!(result["status"], "refused", "{capability}: {result}");
        assert_eq!(result["reason"], "effectful_config", "{capability}: {result}");
    }
}

#[tokio::test]
async fn incomplete_replies_never_satisfy_a_gate() {
    use common::{calls_body, ok, start, text_body};
    let first = text_body(FIRST_LITERAL);
    let base: Value = serde_json::from_str(&first).unwrap();
    let mut missing_role = base.clone();
    assert!(missing_role["choices"][0]["message"]
        .as_object_mut()
        .unwrap()
        .remove("role")
        .is_some());
    let mut legacy_call = base;
    legacy_call["choices"][0]["message"]["function_call"] =
        json!({"name": "fixture", "arguments": "{}"});
    for response in [
        first.replace("\"stop\"", "\"length\""),
        first.replace("\"stop\"", "null"),
        first.replace("\"stop\"", "\"unknown_finish\""),
        first.replace("\"assistant\"", "\"user\""),
        missing_role.to_string(),
        legacy_call.to_string(),
        calls_body(&[("fixture-id", "write_file", "{}")]),
    ] {
        let temp = fixture();
        let root = temp.path();
        let server = start(vec![ok(response), ok(text_body(LAST_LITERAL))]).await;
        config(root, &server.url, "");
        let output = run_route(root, &route_hash(root).unwrap()).await;
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let result = report(&output);
        assert_eq!(result["status"], "failed");
        assert_eq!(result["reason"], "incomplete_turn");
        assert_eq!(result["steps"].as_array().unwrap().len(), 1);
        assert_eq!(result["steps"][0]["gates"], json!([]));
        assert_eq!(server.requests.lock().unwrap().len(), 1);
        assert!(journal(root, &result["steps"][0])
            .iter()
            .all(|r| r["kind"] != "tool_call_started"));
    }
}

#[tokio::test]
async fn workflow_pilot_refuses_unqualified_provider_modes_before_network() {
    use common::start;
    let server = start(vec![]).await;
    for mode in [
        "stream = true\n",
        "kind = 'openai-responses'\napi_key_env = 'WORKFLOW_TEST_UNREAD_CREDENTIAL'\n",
    ] {
        let temp = fixture();
        let root = temp.path();
        config(root, &server.url, "");
        let path = root.join("worker.toml");
        let toml = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            toml.replacen("[provider]\n", &format!("[provider]\n{mode}"), 1),
        )
        .unwrap();
        let output = run_route(root, &route_hash(root).unwrap()).await;
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let result = report(&output);
        assert_eq!(result["status"], "refused");
        assert_eq!(result["reason"], "unsupported_provider_mode");
        assert!(!root.join("run-home").exists());
    }
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn workflows_do_not_retry_router_admission() {
    use common::{ok, start_with_reply_headers, text_body, Step};
    let temp = fixture();
    let root = temp.path();
    let server = start_with_reply_headers(vec![
        (
            Step {
                delay_ms: 0,
                status: 429,
                body: json!({"error":{"code":"rate_limit_exceeded"}}).to_string(),
            },
            "X-Soulsteads-Admission: rate-limit\r\nRetry-After: 1\r\n",
        ),
        (ok(text_body(FIRST_LITERAL)), ""),
        (ok(text_body(LAST_LITERAL)), ""),
    ])
    .await;
    config(root, &server.url, "");
    let output = run_route(root, &route_hash(root).unwrap()).await;
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(report(&output)["reason"], "incomplete_turn");
}

#[tokio::test]
async fn workflows_do_not_admit_follow_up_input() {
    use common::{ok, start_with_response_gate, text_body};
    let temp = fixture();
    let root = temp.path();
    let (server, received, release) = start_with_response_gate(
        vec![ok(text_body(FIRST_LITERAL)), ok(text_body(LAST_LITERAL))],
        0,
    )
    .await;
    config(root, &server.url, "");
    let child = launch(root, &route_hash(root).unwrap());
    tokio::time::timeout(Duration::from_secs(5), received)
        .await
        .unwrap()
        .unwrap();
    let sid = fs::read_dir(root.join("run-home/agents/reviewer/sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .unwrap();
    let steer = tokio::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .kill_on_drop(true)
        .current_dir(root)
        .args(["--config", "worker.toml", "--home", "run-home", "steer"])
        .arg(sid.file_stem().unwrap())
        .arg("fixture-only follow-up")
        .output();
    let steering = tokio::time::timeout(Duration::from_secs(5), steer)
        .await
        .unwrap()
        .unwrap();
    release.send(()).unwrap();
    let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!steering.status.success(), "{steering:?}");
    assert!(
        String::from_utf8_lossy(&steering.stdout).contains("session is not accepting follow-ups")
    );
}

#[tokio::test]
async fn a_failed_gate_never_completes_the_workflow_or_admits_the_next_step() {
    use common::{ok, start, text_body};
    for (replies, checked) in [
        (vec![FIRST_LITERAL.trim_end()], 1),
        (vec![FIRST_LITERAL, "PRIVATE_WRONG_MODEL_REPLY"], 2),
    ] {
        let temp = fixture();
        let root = temp.path();
        let server = start(replies.into_iter().map(|s| ok(text_body(s))).collect()).await;
        config(root, &server.url, "");
        let output = run_route(root, &route_hash(root).unwrap()).await;
        assert_eq!(output.status.code(), Some(1));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("PRIVATE_WRONG_MODEL_REPLY"));
        let result = report(&output);
        assert_eq!(result["status"], "failed");
        assert_eq!(result["reason"], "reply_mismatch");
        let steps = result["steps"].as_array().unwrap();
        assert_eq!(steps.len(), checked);
        assert_eq!(server.requests.lock().unwrap().len(), checked);
        for (i, step) in steps.iter().enumerate() {
            let status = if i + 1 == checked { "failed" } else { "passed" };
            assert_eq!(step["gates"], json!([{"name":GATES[i],"status":status}]));
            assert_eq!(journal(root, step).last().unwrap()["status"], "completed");
        }
    }
}

#[tokio::test]
async fn pin_binds_raw_entry_and_step_metadata_before_config_or_state() {
    let temp = fixture();
    let root = temp.path();
    let server = common::start(vec![]).await;
    config(root, &server.url, "");
    let hash = route_hash(root).unwrap();
    for (path, before, from, to) in [
        (
            "WORKFLOW.md",
            ENTRY,
            "title: Review one change",
            "title: edited",
        ),
        (
            "steps/check.md",
            CHECK,
            "type: Workflow Step",
            "type: Workflow Step\ntitle: edited",
        ),
        (
            "steps/decide.md",
            END,
            "type: Workflow Step",
            "type: Workflow Step\ntitle: edited",
        ),
    ] {
        fs::write(root.join(path), before.replace(from, to)).unwrap();
        assert_ne!(route_hash(root).unwrap(), hash, "{path}");
        let output = run_route(root, &hash).await;
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(report(&output)["reason"], "route_sha256_mismatch", "{path}");
        fs::write(root.join(path), before).unwrap();
    }
    // The same refusal takes precedence over a missing worker config.
    fs::remove_file(root.join("worker.toml")).unwrap();
    let output = run_route(root, &"0".repeat(64)).await;
    assert_eq!(report(&output)["reason"], "route_sha256_mismatch");
    assert!(!root.join("run-home").exists());
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn execution_uses_the_admitted_snapshot_even_if_the_last_step_is_replaced() {
    use common::{ok, start_with_response_gate, text_body};
    let temp = fixture();
    let root = temp.path();
    let (server, received, release) = start_with_response_gate(
        vec![ok(text_body(FIRST_LITERAL)), ok(text_body(LAST_LITERAL))],
        0,
    )
    .await;
    config(root, &server.url, "");
    let child = launch(root, &route_hash(root).unwrap());
    tokio::time::timeout(Duration::from_secs(5), received)
        .await
        .unwrap()
        .unwrap();
    fs::write(root.join("steps/decide.md"), "not the admitted document").unwrap();
    release.send(()).unwrap();
    let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(!requests[0].contains("Report the result."));
    assert!(requests[1].contains("Report the result."));
    assert!(!requests[1].contains("not the admitted document"));
}

#[tokio::test]
async fn invalid_bindings_and_pins_are_refused_before_state() {
    let temp = fixture();
    let root = temp.path();
    let hash = route_hash(root).unwrap();
    let first = format!("checks_recorded={FIRST_LITERAL}");
    let last = format!("decision_recorded={LAST_LITERAL}");
    let too_long = format!("decision_recorded={}", "é".repeat(129));
    for (expects, reason) in [
        (vec![], "missing_gate_binding"),
        (vec![first.as_str()], "missing_gate_binding"),
        (vec![&first, &last, &last], "duplicate_gate_binding"),
        (
            vec![&first, &last, "unneeded=PRIVATE_UNUSED_LITERAL"],
            "unused_gate_binding",
        ),
        (vec![&first, "decision_recorded"], "invalid_gate_binding"),
        (
            vec![&first, "decision_recorded=   "],
            "invalid_gate_binding",
        ),
        (
            vec![&first, "decision_recorded=PRIVATE_MULTILINE\nnext"],
            "invalid_gate_binding",
        ),
        (
            vec![&first, "decision_recorded=PRIVATE_MULTILINE\u{2028}next"],
            "invalid_gate_binding",
        ),
        (vec![&first, &too_long], "invalid_gate_binding"),
    ] {
        let output =
            tokio::time::timeout(Duration::from_secs(5), run(root, &hash, &expects).output())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(report(&output)["reason"], reason);
        assert!(!String::from_utf8_lossy(&output.stdout).contains("PRIVATE_"));
    }
    let output = run_route(root, &hash.to_uppercase()).await;
    assert_eq!(report(&output)["reason"], "invalid_route_sha256");
    fs::write(
        root.join("WORKFLOW.md"),
        ENTRY.replace("check.md", "decide.md"),
    )
    .unwrap();
    let output = run_route(root, &route_hash(root).unwrap()).await;
    assert_eq!(report(&output)["reason"], "unused_gate_binding");
    assert!(!root.join("run-home").exists());
}

#[tokio::test]
async fn signals_cancel_the_active_turn_and_prevent_the_next_request() {
    use common::{ok, start_with_response_gate, text_body};
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let temp = fixture();
        let root = temp.path();
        let (server, received, release) = start_with_response_gate(
            vec![ok(text_body(FIRST_LITERAL)), ok(text_body(LAST_LITERAL))],
            0,
        )
        .await;
        config(root, &server.url, "");
        let child = launch(root, &route_hash(root).unwrap());
        tokio::time::timeout(Duration::from_secs(5), received)
            .await
            .unwrap()
            .unwrap();
        // SAFETY: pid is the live fixture subprocess created above.
        assert_eq!(
            unsafe { libc::kill(child.id().unwrap() as libc::pid_t, signal) },
            0
        );
        let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        drop(release);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let result = report(&output);
        assert_eq!(result["status"], "cancelled");
        assert_eq!(result["reason"], "cancelled");
        assert_eq!(result["steps"].as_array().unwrap().len(), 1);
        assert_eq!(
            journal(root, &result["steps"][0]).last().unwrap()["status"],
            "cancelled"
        );
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn both_steps_share_one_deadline() {
    use common::{start, text_body, Step};
    let temp = fixture();
    let root = temp.path();
    // Either response fits the full budget, but both cannot. Leave margin
    // for process and journal setup while other tests run on the same host.
    let server = start(
        [(FIRST_LITERAL, 2000), (LAST_LITERAL, 4600)]
            .map(|(text, delay_ms)| Step {
                delay_ms,
                status: 200,
                body: text_body(text),
            })
            .into(),
    )
    .await;
    config(root, &server.url, "[limits]\ndeadline_secs = 6\n");
    let output = run_route(root, &route_hash(root).unwrap()).await;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let result = report(&output);
    assert_eq!(result["status"], "timed_out");
    assert_eq!(result["reason"], "deadline_exceeded");
    assert_eq!(result["steps"].as_array().unwrap().len(), 2);
    assert_eq!(result["steps"][0]["gates"][0]["status"], "passed");
    assert_eq!(
        journal(root, &result["steps"][1]).last().unwrap()["status"],
        "timed_out"
    );
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[test]
fn inspect_walks_a_relative_route_without_running_it() {
    let root = fixture();
    fs::write(root.path().join("steps/unreachable.md"), "not a step").unwrap();
    let output = inspect(root.path(), GATES);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("PRIVATE_STEP_BODY"));
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["inspection_only"], true);
    assert_eq!(result["version"], "1");
    assert_eq!(
        result["sha256"],
        format!("{:x}", Sha256::digest(ENTRY.as_bytes()))
    );
    assert_eq!(result["steps"].as_array().unwrap().len(), 2);
    assert_eq!(result["steps"][0]["relative_path"], "steps/check.md");
    assert_eq!(result["steps"][0]["requires"][0], "checks_recorded");
    assert_eq!(result["steps"][1]["relative_path"], "steps/decide.md");
    assert_eq!(result["steps"][1]["requires"][0], "decision_recorded");
    assert_eq!(
        result["steps"][1]["sha256"],
        format!("{:x}", Sha256::digest(END.as_bytes()))
    );
}

fn refused(root: &Path, gates: &[&str], message: &str) {
    let result = inspect(root, gates);
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert!(result.stdout.is_empty());
    let error = String::from_utf8(result.stderr).unwrap();
    assert!(error.contains(message), "{error:?} lacks {message:?}");
    assert!(!error.contains("PRIVATE_STEP_BODY"));
}

#[test]
fn inspection_reports_unlisted_gates_without_claiming_bindings() {
    let root = fixture();
    refused(root.path(), &["checks_recorded"], "decision_recorded");
}

#[test]
fn inspection_refuses_invalid_control() {
    let root = fixture();
    for (document, content, reason) in [
        (
            "WORKFLOW.md",
            ENTRY.replace("'1'", "'2'"),
            "unsupported workflow version",
        ),
        (
            "WORKFLOW.md",
            ENTRY.replace("'1'", "1"),
            "invalid workflow entry",
        ),
        (
            "WORKFLOW.md",
            ENTRY.replace("./steps/check.md", "steps//check.md"),
            "invalid step path",
        ),
        (
            "steps/check.md",
            CHECK.replace("./decide.md", "../steps/decide.md"),
            "invalid step path",
        ),
        (
            "steps/check.md",
            CHECK.replace("./decide.md", "./check.md"),
            "cycle",
        ),
        (
            "steps/check.md",
            CHECK.replace("./decide.md", "./missing.md"),
            "cannot open",
        ),
        (
            "steps/check.md",
            CHECK.replace("./decide.md", "./decide.md\n  end: true"),
            "invalid workflow step",
        ),
        (
            "steps/check.md",
            CHECK.replace("[checks_recorded]", "[checks_recorded, checks_recorded]"),
            "distinct gate IDs",
        ),
        (
            "steps/check.md",
            CHECK.replace("[checks_recorded]", "[]"),
            "distinct gate IDs",
        ),
        (
            "steps/check.md",
            CHECK.replace("Workflow Step", "Agent"),
            "invalid workflow step",
        ),
        (
            "steps/decide.md",
            END.replace("end: true", "end: 'true'"),
            "invalid workflow step",
        ),
        (
            "steps/decide.md",
            END.replace("end: true", "end: false"),
            "invalid workflow step",
        ),
        (
            "steps/decide.md",
            END.replace("end: true", "end: true\n  repeat: {}"),
            "invalid workflow step",
        ),
    ] {
        fs::write(root.path().join(document), content).unwrap();
        refused(root.path(), GATES, reason);
        fs::write(
            root.path().join(document),
            match document {
                "WORKFLOW.md" => ENTRY,
                "steps/check.md" => CHECK,
                _ => END,
            },
        )
        .unwrap();
    }
}

#[test]
fn inspection_bounds_chain_length_and_refuses_linked_steps() {
    let root = fixture();
    fs::write(
        root.path().join("WORKFLOW.md"),
        ENTRY.replace("check.md", "s0.md"),
    )
    .unwrap();
    for i in 0..32 {
        fs::write(
            root.path().join(format!("steps/s{i}.md")),
            CHECK.replace("decide.md", &format!("s{}.md", i + 1)),
        )
        .unwrap();
    }
    let last = root.path().join("steps/s31.md");
    fs::write(root.path().join("steps/s32.md"), END).unwrap();
    refused(root.path(), GATES, "32 steps");
    fs::write(&last, END).unwrap();
    assert!(inspect(root.path(), GATES).status.success());
    fs::remove_file(&last).unwrap();
    std::os::unix::fs::symlink("s32.md", &last).unwrap();
    refused(root.path(), GATES, "cannot open");
}

#[test]
fn a_full_route_fits_a_small_descriptor_budget() {
    let temp = fixture();
    let root = temp
        .path()
        .join("one/two/three/four/five/six/seven/eight/nine");
    fs::create_dir_all(root.join("steps")).unwrap();
    fs::write(root.join("WORKFLOW.md"), ENTRY.replace("check.md", "s0.md")).unwrap();
    for i in 0..31 {
        fs::write(
            root.join(format!("steps/s{i}.md")),
            CHECK.replace("decide.md", &format!("s{}.md", i + 1)),
        )
        .unwrap();
    }
    fs::write(root.join("steps/s31.md"), END).unwrap();
    let output = inspect_with_limit(&root, GATES, Some(256));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["steps"].as_array().unwrap().len(), 32);
}

#[test]
fn a_descending_route_rechecks_under_the_same_descriptor_budget() {
    let temp = fixture();
    let root = temp.path();
    fs::write(
        root.join("WORKFLOW.md"),
        ENTRY.replace("check.md", "step.md"),
    )
    .unwrap();
    let mut dir = root.join("steps");
    for i in 0..32 {
        fs::create_dir_all(&dir).unwrap();
        let document = if i == 31 {
            END.to_owned()
        } else {
            CHECK.replace("./decide.md", "./a/b/c/d/step.md")
        };
        fs::write(dir.join("step.md"), document).unwrap();
        dir = dir.join("a/b/c/d");
    }
    let output = inspect_with_limit(root, GATES, Some(256));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["steps"].as_array().unwrap().len(), 32);
}

const INLINE_YAML: &str = r#"version: 1
title: Review one change
steps:
  - id: check
    requires: [checks_recorded]
    instructions: |
      PRIVATE_STEP_BODY
  - id: decide
    requires:
      - decision_recorded
    instructions: |
      Report the result.
"#;

fn inline_fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    fs::write(root.path().join("WORKFLOW.yaml"), INLINE_YAML).unwrap();
    root
}

#[test]
fn portable_workflow_reports_only_public_metadata_and_binds_exact_bytes() {
    let temp = inline_fixture();
    let root = temp.path();
    let original = route_hash(root).unwrap();
    let out = inspect(root, GATES);
    let inspection = report(&out);
    assert_eq!(inspection["title"], "Review one change");
    assert_eq!(inspection["relative_path"], "WORKFLOW.yaml");
    assert_eq!(
        inspection["sha256"],
        format!("{:x}", Sha256::digest(INLINE_YAML))
    );
    assert_eq!(
        inspection["steps"][0]["relative_path"],
        "WORKFLOW.yaml#check"
    );
    assert_eq!(
        inspection["steps"][1]["relative_path"],
        "WORKFLOW.yaml#decide"
    );
    assert_eq!(
        inspection["steps"][1]["requires"],
        json!(["decision_recorded"])
    );
    refused(root, &["checks_recorded"], "decision_recorded");
    fs::write(root.join("WORKFLOW.yaml"), format!("{INLINE_YAML}\n")).unwrap();
    assert_ne!(route_hash(root).unwrap(), original);
    fs::write(root.join("WORKFLOW.md"), ENTRY).unwrap();
    refused(root, GATES, "both WORKFLOW");
    fs::remove_file(root.join("WORKFLOW.yaml")).unwrap();
    std::os::unix::fs::symlink("absent", root.join("WORKFLOW.yaml")).unwrap();
    refused(root, GATES, "both WORKFLOW");
    fs::remove_file(root.join("WORKFLOW.md")).unwrap();
    refused(root, GATES, "cannot open");
}

#[test]
fn portable_workflow_validates_the_whole_definition_before_dispatch() {
    let tmp = inline_fixture();
    let root = tmp.path();
    for (doc, reason) in [
        (INLINE_YAML.replace("version: 1", "version: 2"), "unsupported workflow version"),
        (INLINE_YAML.replace("steps:", "steps: []\nsteps:"), "one YAML"),
        (INLINE_YAML.replace("id: decide", "id: check"), "step"),
        (INLINE_YAML.replace("id: check", "id: ../escape"), "step"),
        (INLINE_YAML.replace("id: check", "id: 123"), "step"),
        (INLINE_YAML.replace("PRIVATE_STEP_BODY", " "), "step"),
        (INLINE_YAML.replace("PRIVATE_STEP_BODY", " |\n    next: ./absent.md"), "step"),
        (INLINE_YAML.replace("[checks_recorded]", "[]"), "distinct gate"),
        (INLINE_YAML.replace("[checks_recorded]", "[checks_recorded, checks_recorded]"), "distinct gate"),
        (format!("{INLINE_YAML}start: ./check.md\n"), "invalid workflow entry"),
        (format!("{INLINE_YAML}grants: [shell]\n"), "invalid workflow entry"),
        (format!("{INLINE_YAML}---\nversion: 1\n"), "one YAML"),
        ("version: 1\nsteps: []\n".into(), "invalid workflow entry"),
        ("version: 1\nstart: ../check.md\n".into(), "invalid step path"),
        (format!("version: 1\nsteps:\n{}",(0..33).map(|i|format!("  - id: a{i}\n    requires: [checks_recorded]\n    instructions: Explain\n")).collect::<String>()),"32 steps"),
    ] {
        fs::write(root.join("WORKFLOW.yaml"), doc).unwrap();
        refused(root, GATES, reason);
    }
}

#[test]
fn portable_workflow_links_markdown_from_either_entry_format() {
    let tmp = fixture();
    let root = tmp.path();
    fs::remove_file(root.join("WORKFLOW.md")).unwrap();
    let entry = "version: 1\nstart: ./steps/check.md\n";
    fs::write(root.join("WORKFLOW.yaml"), entry).unwrap();
    let legacy_steps = route_hash(root).unwrap();
    fs::write(
        root.join("steps/check.md"),
        "---\nrequires: [checks_recorded]\nnext: ./decide.md\n---\nPRIVATE_STEP_BODY\n",
    )
    .unwrap();
    fs::write(
        root.join("steps/decide.md"),
        "---\nrequires: [decision_recorded]\nend: true\n---\nReport the result.\n",
    )
    .unwrap();
    let portable = route_hash(root).unwrap();
    assert_ne!(legacy_steps, portable);
    fs::remove_file(root.join("WORKFLOW.yaml")).unwrap();
    fs::write(
        root.join("WORKFLOW.md"),
        format!("---\n{entry}---\nReview.\n"),
    )
    .unwrap();
    assert_ne!(route_hash(root).unwrap(), portable);
    let out = inspect(root, GATES);
    let data = report(&out);
    assert_eq!(data["steps"][1]["relative_path"], "steps/decide.md");
    fs::write(
        root.join("steps/check.md"),
        "---\nrequires: [checks_recorded]\nnext: ./check.md\n---\nPRIVATE_STEP_BODY\n",
    )
    .unwrap();
    refused(root, GATES, "cycle");
}

#[tokio::test]
async fn portable_workflow_dispatches_only_one_steps_instructions_at_a_time() {
    use common::{ok, start, text_body};
    for markdown in [false, true] {
        let tmp = inline_fixture();
        let root = tmp.path();
        if markdown {
            fs::remove_file(root.join("WORKFLOW.yaml")).unwrap();
            fs::write(
                root.join("WORKFLOW.md"),
                format!("---\n{INLINE_YAML}---\nPRIVATE_OVERVIEW\n"),
            )
            .unwrap();
        }
        let server = start(vec![
            ok(text_body(FIRST_LITERAL)),
            ok(text_body(LAST_LITERAL)),
        ])
        .await;
        config(root, &server.url, "");
        let hash = route_hash(root).unwrap();
        let output = run_route(root, &hash).await;
        assert!(output.status.success(), "{output:?}");
        let result = report(&output);
        assert_eq!(result["status"], "completed");
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for (request, text) in requests
            .iter()
            .zip(["PRIVATE_STEP_BODY\n", "Report the result.\n"])
        {
            let req: Value = serde_json::from_str(request).unwrap();
            assert_eq!(req["messages"][1]["content"], text);
            assert!(!request.contains("PRIVATE_OVERVIEW"));
            assert!(!request.contains(LAST_LITERAL));
        }
    }
}
