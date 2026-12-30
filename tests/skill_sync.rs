//! Operator launches may run sync. Turns, resumes and inspections must not.
mod common;
use common::{ok, start, text_body, Setup};
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::Output,
    time::Duration,
};

struct Fixture {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    config: String,
}

impl Fixture {
    fn new(url: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let profile = dir.join("agent");
        fs::create_dir_all(&profile).unwrap();
        fs::set_permissions(&profile, fs::Permissions::from_mode(0o700)).unwrap();
        let key = dir.join("key");
        fs::write(&key, "never-print-this-token").unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        let setup = Setup::new(&dir, url);
        let config = format!(
            "{}\n[skills]\nroots = ['library', 'agent/skills']\n[skills.sync]\nroot_index = 1\nexecutable = '{}'\ntoken_file = '{}'\nregistry = 'https://registry.test'\nbackup = true\ncatalog_updates = true\ngroups = ['handbook']\n",
            setup.toml(), dir.join("helper").display(), key.display()
        );
        let fixture = Self {
            _tmp: tmp,
            dir,
            config,
        };
        fixture.helper(r#"
[ "$1" = auto-sync ] && [ "$#" -eq 1 ] && [ -z "$PRIVATE_PROVIDER_KEY" ] || exit 92
cat > "$base/input"
mkdir -p "$base/agent/skills/handbook"
printf '%s\n' '---' 'name: handbook' 'description: Freshly reviewed.' '---' 'Use the checklist.' > "$base/agent/skills/handbook/SKILL.md"
echo never-print-this-token >&2
echo '{"summary":{"runtime":"harness-profile","backup":true,"catalog_updates":true,"groups":["handbook"],"blocked":0,"updated":1,"saved":2,"unchanged":0,"pending":3},"reported":true,"skipped":0,"skills":{"private":"never-print-this-token"}}'
"#);
        fixture
    }

    fn helper(&self, body: &str) {
        let file = self.dir.join("helper");
        fs::write(
            &file,
            format!(
                "#!/bin/sh\nset -e\nbase=$(dirname \"$0\")\necho call >> \"$base/calls\"\n{body}"
            ),
        )
        .unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn calls(&self) -> usize {
        fs::read_to_string(self.dir.join("calls"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    async fn run(&self, args: &[&str]) -> Output {
        fs::write(self.dir.join("agent.toml"), &self.config).unwrap();
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .current_dir(&self.dir)
            .env("PRIVATE_PROVIDER_KEY", "must-not-be-passed")
            .args(["--config", "agent.toml", "--home", "state"])
            .args(args)
            .output()
            .await
            .unwrap();
        for stream in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(stream).contains("never-print-this-token"));
        }
        output
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[tokio::test]
async fn check_and_inspection_are_local_and_manual_output_is_bounded() {
    let f = Fixture::new("http://127.0.0.1:8765/v1");
    for args in [&["skill-sync", "--check"][..], &["capabilities"]] {
        let result = f.run(args).await;
        assert!(result.status.success(), "{result:?}");
    }
    assert_eq!(f.calls(), 0);
    assert!(!f.dir.join("agent/skillstore-sync").exists());
    let result = f.run(&["skill-sync"]).await;
    assert!(result.status.success(), "{result:?}");
    let output: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(
        output,
        json!({"owner":"tester","status":"completed","reported":true,
        "saved":2,"updated":1,"unchanged":0,"blocked":0,"pending":3,"skipped":0})
    );
    assert_eq!(f.calls(), 1);
    let input = read_json(&f.dir.join("input"));
    assert_eq!(
        input,
        json!({
            "schema":1, "scope":"harness-profile", "owner":"tester",
            "root":f.dir.join("agent"),"profile":f.dir.join("agent"),
            "state_dir":f.dir.join("agent/skillstore-sync"),"registry":"https://registry.test",
            "token_file":f.dir.join("key"),"executable":f.dir.join("helper"),
            "profile_sync":{"backup":true,"catalog_updates":true,"groups":["handbook"],"request_timeout_secs":10},
        })
    );
    for invalid in [
        "echo never-print-this-token; exit 1",
        "echo '{\"status\":\"busy\"}'",
        "echo '{\"summary\":{\"saved\":\"never-print-this-token\"}}'",
        "head -c 540000 /dev/zero",
    ] {
        f.helper(invalid);
        assert!(!f.run(&["skill-sync"]).await.status.success());
    }
}

#[tokio::test]
async fn fresh_run_discovers_the_result_and_resume_preserves_pins() {
    let server = start(vec![ok(text_body("first")), ok(text_body("second"))]).await;
    let f = Fixture::new(&server.url);
    let first = f.run(&["run", "--skill", "handbook", "read it"]).await;
    assert!(first.status.success(), "{first:?}");
    assert_eq!(f.calls(), 1);
    let sessions = f.dir.join("state/agents/tester/sessions");
    let file = fs::read_dir(sessions)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "jsonl"))
        .unwrap();
    let id = file.file_stem().unwrap().to_str().unwrap();
    let second = f.run(&["run", "--session", id, "continue"]).await;
    assert!(second.status.success(), "{second:?}");
    assert_eq!(f.calls(), 1);
    let requests = server.requests.lock().unwrap();
    assert!(requests[0].contains("Use the checklist."));
    for content in requests.iter().chain([&fs::read_to_string(file).unwrap()]) {
        assert!(!content.contains("never-print-this-token"));
        assert!(!content.contains("https://registry.test"));
    }
}

#[tokio::test]
async fn disabled_manual_and_required_modes() {
    let server = start(vec![
        ok(text_body("1")),
        ok(text_body("2")),
        ok(text_body("3")),
    ])
    .await;
    let mut f = Fixture::new(&server.url);
    let base = f.config.clone();
    f.config = base.replace("[skills]", "[skills]\napproval='deny'");
    assert!(f.run(&["run", "denied"]).await.status.success());
    assert!(!f.run(&["skill-sync"]).await.status.success());
    f.config = format!("{base}on_start = false\n");
    assert!(f.run(&["run", "manual"]).await.status.success());
    assert_eq!(f.calls(), 0);
    f.helper("echo never-print-this-token >&2; exit 1");
    f.config = format!("{base}required = true\n");
    assert!(!f.run(&["run", "required"]).await.status.success());
    f.config = base;
    let soft = f.run(&["run", "optional"]).await;
    assert!(soft.status.success(), "{soft:?}");
    assert!(String::from_utf8_lossy(&soft.stderr).contains("sync incomplete"));
    assert_eq!(f.calls(), 2);
    assert_eq!(server.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn paths_and_policy_are_checked_before_launch() {
    let mut f = Fixture::new("http://127.0.0.1:8765/v1");
    let base = f.config.clone();
    for bad in [
        base.replace("https:", "http:"),
        base.replace("registry.test", "secret@registry.test"),
        base.replace("'handbook'", "'x','x'"),
        base.replace("index = 1", "index = 0"),
        base.replace("agent/skills", "ws/skills"),
        base.replace("/helper'", "/ws/helper'"),
        base.replace("/key'", "/ws/private'"),
        base.replace("/key'", "/library/key'"),
        format!("{base}token = 'bad'\n"),
        format!("{base}timeout_secs = 0\n"),
        format!("{base}request_timeout_secs = 0\n"),
        format!("{base}request_timeout_secs = 61\n"),
        format!("{base}include = []\n"),
        format!("{base}include = ['guide']\nexclude = ['local']\n"),
        format!("{base}exclude = ['local', 'local']\n"),
        format!("{base}include = ['bad name']\n"),
    ] {
        f.config = bad;
        let result = f.run(&["skill-sync"]).await;
        assert!(!result.status.success(), "{result:?}");
    }
    f.config = base;
    let key = f.dir.join("key");
    fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!f.run(&["skill-sync"]).await.status.success());
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    fs::hard_link(&key, f.dir.join("ws/also")).unwrap();
    assert!(!f.run(&["skill-sync"]).await.status.success());
    fs::remove_file(f.dir.join("ws/also")).unwrap();
    symlink(f.dir.join("ws"), f.dir.join("agent/skills")).unwrap();
    assert!(!f.run(&["skill-sync"]).await.status.success());
    assert_eq!(f.calls(), 0);
}

#[tokio::test]
async fn selected_names_reach_only_the_local_helper() {
    let mut f = Fixture::new("http://127.0.0.1:8765/v1");
    let base = f.config.clone();
    for mode in ["include", "exclude"] {
        f.config = format!("{base}{mode} = ['private-name']\n");
        let check = f.run(&["skill-sync", "--check"]).await;
        assert!(check.status.success());
        assert!(!String::from_utf8_lossy(&check.stdout).contains("private-name"));
        assert_eq!(
            serde_json::from_slice::<Value>(&check.stdout).unwrap()["profile_sync"]["selection"],
            mode
        );
        // The fixture helper does not confirm the selection, so its result
        // must be rejected even though it would otherwise be valid.
        assert!(!f.run(&["skill-sync"]).await.status.success());
        assert_eq!(
            read_json(&f.dir.join("input"))["profile_sync"][mode],
            json!(["private-name"])
        );
    }
}

#[tokio::test]
async fn registry_timeout_is_separate_from_the_whole_pass() {
    let mut f = Fixture::new("http://127.0.0.1:8765/v1");
    f.config
        .push_str("timeout_secs = 90\nrequest_timeout_secs = 45\n");
    let check = f.run(&["skill-sync", "--check"]).await;
    assert!(check.status.success());
    let report: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(report["timeout_secs"], 90);
    assert_eq!(report["profile_sync"]["request_timeout_secs"], 45);
    assert_eq!(f.calls(), 0);
    assert!(f.run(&["skill-sync"]).await.status.success());
    let input = read_json(&f.dir.join("input"));
    assert_eq!(input["profile_sync"]["request_timeout_secs"], 45);
    assert!(input.get("timeout_secs").is_none());
}

#[tokio::test]
async fn protected_plan_refuses_sync_before_any_helper_effect() {
    let mut f = Fixture::new("http://127.0.0.1:8765/v1");
    f.config.push_str("[acp]\nplanning_mode = true\n");
    for args in [&["acp"][..], &["skill-sync", "--check"], &["skill-sync"]] {
        let result = f.run(args).await;
        assert_eq!(f.calls(), 0, "protected ACP Plan must not launch sync");
        assert!(
            !result.status.success(),
            "{args:?} accepted protected Plan with skill sync"
        );
        let diagnostic = format!(
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            diagnostic.contains("planning_mode"),
            "missing protected Plan diagnostic"
        );
    }
    assert!(!f.dir.join("agent/skills").exists());
    assert!(!f.dir.join("agent/skillstore-sync").exists());
}

fn assert_direct_child_settled(f: &Fixture) {
    let pid = fs::read_to_string(f.dir.join("pid"))
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();
    let pid = rustix::process::Pid::from_raw(pid).unwrap();
    // Signal 0 only queries the disposable fixture's own process identity.
    assert_eq!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    );
}

#[tokio::test]
async fn timeout_drops_child() {
    let mut f = Fixture::new("http://127.0.0.1:8765/v1");
    f.config.push_str("timeout_secs = 1\n");
    f.helper("echo $$ > \"$base/pid\"; exec sleep 30");
    let result = f.run(&["skill-sync"]).await;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stdout).contains("timed out"));
    assert_eq!(f.calls(), 1);
    assert_direct_child_settled(&f);
}

#[tokio::test]
async fn runtime_cancel_settles_the_direct_helper_and_precancel_never_launches() {
    use soulsteads_harness::{config::Config, skill_sync};
    use tokio_util::sync::CancellationToken;
    let f = Fixture::new("http://127.0.0.1:8765/v1");
    f.helper("echo $$ > \"$base/pid\"; exec sleep 30");
    let path = f.dir.join("agent.toml");
    fs::write(&path, &f.config).unwrap();
    let loaded = Config::load(&path).unwrap();

    let already_cancelled = CancellationToken::new();
    already_cancelled.cancel();
    assert!(skill_sync::on_start(&loaded, &already_cancelled)
        .await
        .is_err());
    assert_eq!(f.calls(), 0);

    let cancel = CancellationToken::new();
    let (result, ()) = tokio::join!(skill_sync::on_start(&loaded, &cancel), async {
        tokio::time::timeout(Duration::from_secs(5), async {
            let pid = f.dir.join("pid");
            while !fs::read_to_string(&pid).is_ok_and(|s| s.trim().parse::<i32>().is_ok()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("disposable helper did not start");
        cancel.cancel();
    });
    assert!(result.is_err());
    assert_eq!(f.calls(), 1);
    assert_direct_child_settled(&f);
}

#[tokio::test]
async fn stdio_launch_runs_once_and_accepts_a_sibling_skills_directory() {
    let mut f = Fixture::new("http://127.0.0.1:8765/v1");
    f.config = f.config.replace("'agent/skills'", "'skills'");
    fs::set_permissions(&f.dir, fs::Permissions::from_mode(0o700)).unwrap();
    let response = f.run(&["acp"]).await;
    assert!(response.status.success(), "{response:?}");
    assert_eq!(f.calls(), 1);
    assert_eq!(
        read_json(&f.dir.join("input"))["profile"],
        f.dir.to_str().unwrap()
    );
}
