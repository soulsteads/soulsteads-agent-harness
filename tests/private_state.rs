//! B1: the harness creates its own state privately (dirs 0700, files 0600,
//! set atomically at creation) under umask 022, never chmods what it did not
//! create, warns about loose pre-existing state, and does not follow planted
//! symlinks. Everything runs the REAL binary with umask 022 set in the child.
mod common;
use common::*;
use serde_json::{json, Value};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Output;

const BIN: &str = env!("CARGO_BIN_EXE_soulsteads-harness");

fn mode(p: &Path) -> u32 {
    std::fs::symlink_metadata(p).unwrap().mode() & 0o7777
}

/// Run the binary under `umask 022` (the common permissive default).
fn run_bin(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut c = std::process::Command::new("sh");
    c.args(["-c", "umask 022; exec \"$0\" \"$@\"", BIN])
        .args(args);
    for (k, v) in envs {
        c.env(k, v);
    }
    c.output().unwrap()
}

fn events(out: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn sessions_dir(s: &Setup) -> std::path::PathBuf {
    s.home().join("agents").join(s.agent).join("sessions")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_home_is_created_private_under_umask_022() {
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![ok(text_body("done"))]).await;
    let s = Setup::new(d.path(), &fake.url);
    let cfg = s.config_path();
    let (c, h) = (
        cfg.to_str().unwrap().to_string(),
        s.home().to_str().unwrap().to_string(),
    );
    let out = tokio::task::spawn_blocking(move || {
        run_bin(&["--config", &c, "--home", &h, "run", "hi"], &[])
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let sid = events(&out)[0]["session_id"].as_str().unwrap().to_string();
    let sd = sessions_dir(&s);
    assert_eq!(mode(&s.home()), 0o700, "home");
    assert_eq!(mode(&s.home().join("agents")), 0o700, "agents");
    assert_eq!(mode(&s.home().join("agents").join(s.agent)), 0o700, "agent");
    assert_eq!(mode(&sd), 0o700, "sessions");
    assert_eq!(mode(&sd.join(format!("{sid}.jsonl"))), 0o600, "journal");
    assert_eq!(mode(&sd.join(format!("{sid}.lock"))), 0o600, "lock file");
}

/// A torn tail is moved to a sidecar (0600) on resume; a corrupt journal gets
/// an `.attention` marker (0600). The pre-existing journal (written 0644 by
/// the fixture, as an older build would have) is NOT chmodded, but is reported.
#[tokio::test(flavor = "multi_thread")]
async fn sidecar_and_attention_marker_are_private_and_loose_journals_are_reported_not_chmodded() {
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![ok(text_body("resumed"))]).await;
    let s = Setup::new(d.path(), &fake.url);
    // torn tail
    let sid = "cccccccc-0000-0000-0000-000000000001";
    let p = s.seed(sid, &[]);
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"{\"ts_ms\":1,\"kind\":\"user_mess")
            .unwrap();
    }
    // corrupt (newline-terminated garbage)
    let bad = "dddddddd-0000-0000-0000-000000000002";
    let bp = s.seed(bad, &[]);
    {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&bp)
            .unwrap()
            .write_all(b"not json\n")
            .unwrap();
    }
    let cfg = s.config_path();
    let (c, h) = (
        cfg.to_str().unwrap().to_string(),
        s.home().to_str().unwrap().to_string(),
    );
    let out = {
        let (c, h) = (c.clone(), h.clone());
        tokio::task::spawn_blocking(move || {
            run_bin(
                &[
                    "--config",
                    &c,
                    "--home",
                    &h,
                    "run",
                    "--session",
                    sid,
                    "go on",
                ],
                &[],
            )
        })
        .await
        .unwrap()
    };
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let sd = sessions_dir(&s);
    let sidecar: Vec<_> = std::fs::read_dir(&sd)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".torn-"))
        .collect();
    assert_eq!(sidecar.len(), 1, "one sidecar");
    assert_eq!(mode(&sidecar[0].path()), 0o600, "torn-tail sidecar");
    assert_eq!(mode(&p), 0o644, "a pre-existing journal is never chmodded");
    let warn = events(&out)
        .into_iter()
        .find(|e| e["type"] == "state_permissions_loose" && e["path"] == p.to_str().unwrap())
        .unwrap_or_else(|| panic!("no warning for the loose journal: {out:?}"));
    assert_eq!(warn["mode"], "0644");
    // corrupt journal -> refused, marker private
    let out = tokio::task::spawn_blocking(move || {
        run_bin(
            &["--config", &c, "--home", &h, "run", "--session", bad, "x"],
            &[],
        )
    })
    .await
    .unwrap();
    assert_ne!(out.status.code(), Some(0));
    let marker = sd.join(format!("{bad}.attention"));
    assert!(marker.exists(), "attention marker written");
    assert_eq!(mode(&marker), 0o600, "attention marker");
}

/// The A2A server (real binary, umask 022): its context directory and marker
/// files are private as well, and a fresh home is private.
#[tokio::test(flavor = "multi_thread")]
async fn a2a_state_is_private_under_umask_022() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![ok(text_body("from a2a"))]).await;
    let mut s = Setup::new(d.path(), &fake.url);
    let var = "A2A_PRIVSTATE_TOKEN";
    let token = "privstate-token-0123456789-abcdefghijkl";
    s.extra_toml = Box::leak(
        format!("\n[a2a]\nenabled = true\nbind = \"127.0.0.1:0\"\ntoken_env = \"{var}\"\n")
            .into_boxed_str(),
    );
    let cfg = s.config_path();
    let mut child = tokio::process::Command::new("sh")
        .args(["-c", "umask 022; exec \"$0\" \"$@\"", BIN])
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "a2a",
            "serve",
        ])
        .env(var, token)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let line = tokio::time::timeout(std::time::Duration::from_secs(20), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ann: Value = serde_json::from_str(&line).unwrap();
    let addr = ann["addr"].as_str().unwrap().to_string();
    let r: Value = reqwest::Client::new()
        .post(format!("http://{addr}/a2a"))
        .header("authorization", format!("Bearer {token}"))
        .header("a2a-version", "1.0")
        .body(
            json!({"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"message":
            {"messageId":"m1","role":"ROLE_USER","parts":[{"text":"hi"}]}}})
            .to_string(),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ctx = r["result"]["task"]["contextId"]
        .as_str()
        .unwrap()
        .to_string();
    let agent = s.home().join("agents").join(s.agent);
    assert_eq!(mode(&s.home()), 0o700);
    assert_eq!(mode(&agent), 0o700);
    assert_eq!(mode(&agent.join("a2a-contexts")), 0o700, "a2a context dir");
    assert_eq!(
        mode(&agent.join("a2a-contexts").join(&ctx)),
        0o600,
        "marker"
    );
    assert_eq!(mode(&agent.join("sessions")), 0o700);
    assert_eq!(
        mode(&agent.join("sessions").join(format!("{ctx}.jsonl"))),
        0o600
    );
    unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGTERM) };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(20), child.wait()).await;
}

/// `a2a serve` reports loose pre-existing state on stderr at start (one JSON
/// line per path); stdout stays the single `a2a_listening` line.
#[tokio::test(flavor = "multi_thread")]
async fn a2a_serve_reports_loose_existing_state_on_stderr() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![]).await;
    let mut s = Setup::new(d.path(), &fake.url);
    let var = "A2A_PRIVSTATE_TOKEN2";
    s.extra_toml = Box::leak(
        format!("\n[a2a]\nenabled = true\nbind = \"127.0.0.1:0\"\ntoken_env = \"{var}\"\n")
            .into_boxed_str(),
    );
    let ctxdir = s.home().join("agents").join(s.agent).join("a2a-contexts");
    std::fs::create_dir_all(&ctxdir).unwrap();
    for p in [s.home(), ctxdir.clone()] {
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let cfg = s.config_path();
    let mut child = tokio::process::Command::new(BIN)
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--home",
            s.home().to_str().unwrap(),
            "a2a",
            "serve",
        ])
        .env(var, "privstate2-token-0123456789-abcdefghij")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(20), out.next_line())
        .await
        .unwrap();
    unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGTERM) };
    let o = tokio::time::timeout(std::time::Duration::from_secs(20), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr).into_owned();
    let warned: Vec<Value> = err
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .filter(|v: &Value| v["type"] == "state_permissions_loose")
        .collect();
    for p in [s.home(), ctxdir] {
        assert!(
            warned
                .iter()
                .any(|w| w["path"] == p.to_str().unwrap() && w["mode"] == "0755"),
            "{p:?} not reported on stderr: {err}"
        );
    }
    assert_eq!(mode(&s.home()), 0o755, "never chmodded");
}

/// A symlink planted in the state directory is never followed: not for the
/// lock file, not for the journal, and not for a new session's path.
#[tokio::test(flavor = "multi_thread")]
async fn planted_symlinks_in_the_state_directory_are_not_followed() {
    use soulsteads_harness::journal::{SessionIdentity, SessionStore};
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![ok(text_body("x")), ok(text_body("y"))]).await;
    let s = Setup::new(d.path(), &fake.url);
    let sid = "eeeeeeee-0000-0000-0000-000000000003";
    let real = s.seed(sid, &[]);
    let victim = d.path().join("victim.txt");
    std::fs::write(&victim, "VICTIM").unwrap();
    let sd = sessions_dir(&s);
    // 1. lock file is a symlink to the victim
    let lock = sd.join(format!("{sid}.lock"));
    std::os::unix::fs::symlink(&victim, &lock).unwrap();
    let cfg = s.config_path();
    let (c, h) = (
        cfg.to_str().unwrap().to_string(),
        s.home().to_str().unwrap().to_string(),
    );
    let out = {
        let (c, h) = (c.clone(), h.clone());
        tokio::task::spawn_blocking(move || {
            run_bin(
                &["--config", &c, "--home", &h, "run", "--session", sid, "x"],
                &[],
            )
        })
        .await
        .unwrap()
    };
    assert_ne!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "VICTIM");
    std::fs::remove_file(&lock).unwrap();
    // 2. the journal itself is a symlink (to the real journal moved aside)
    let moved = d.path().join("moved.jsonl");
    std::fs::rename(&real, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &real).unwrap();
    let before = std::fs::read(&moved).unwrap();
    let out = tokio::task::spawn_blocking(move || {
        run_bin(
            &["--config", &c, "--home", &h, "run", "--session", sid, "x"],
            &[],
        )
    })
    .await
    .unwrap();
    assert_ne!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        std::fs::read(&moved).unwrap(),
        before,
        "target must be untouched"
    );
    // 3. creating a session whose path is a planted (dangling) symlink fails
    let new_sid = "ffffffff-0000-0000-0000-000000000004";
    let np = sd.join(format!("{new_sid}.jsonl"));
    let target = d.path().join("created-by-attacker-target");
    std::os::unix::fs::symlink(&target, &np).unwrap();
    let store = SessionStore::new(&s.home(), s.agent);
    let id = SessionIdentity {
        provider: "p".into(),
        endpoint_sha256: String::new(),
        model: "m".into(),
        system_sha256: String::new(),
        instructions: vec![],
        workspace: None,
        tools: vec![],
    };
    assert!(store.create(new_sid, &id).is_err());
    assert!(!target.exists(), "the symlink target must not be created");
}

/// A pre-existing 0755 home / agent directory is left exactly as it was; only
/// what the harness creates is 0700; the loose directories are reported.
#[tokio::test(flavor = "multi_thread")]
async fn pre_existing_directories_keep_their_mode_and_are_reported() {
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![ok(text_body("done"))]).await;
    let s = Setup::new(d.path(), &fake.url);
    let agent_dir = s.home().join("agents").join(s.agent);
    std::fs::create_dir_all(&agent_dir).unwrap();
    for p in [s.home(), s.home().join("agents"), agent_dir.clone()] {
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let cfg = s.config_path();
    let (c, h) = (
        cfg.to_str().unwrap().to_string(),
        s.home().to_str().unwrap().to_string(),
    );
    let out = tokio::task::spawn_blocking(move || {
        run_bin(&["--config", &c, "--home", &h, "run", "hi"], &[])
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(mode(&s.home()), 0o755);
    assert_eq!(mode(&s.home().join("agents")), 0o755);
    assert_eq!(mode(&agent_dir), 0o755);
    assert_eq!(mode(&sessions_dir(&s)), 0o700, "created by the harness");
    let warned: Vec<(String, String)> = events(&out)
        .into_iter()
        .filter(|e| e["type"] == "state_permissions_loose")
        .map(|e| {
            (
                e["path"].as_str().unwrap().to_string(),
                e["mode"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    for p in [s.home(), s.home().join("agents"), agent_dir] {
        assert!(
            warned.contains(&(p.to_str().unwrap().to_string(), "0755".to_string())),
            "{p:?} not reported: {warned:?}"
        );
    }
    let _ = json!(null);
}

fn run_bin_umask(umask: &str, args: &[&str]) -> Output {
    let script = format!("umask {umask}; exec \"$0\" \"$@\"");
    std::process::Command::new("sh")
        .args(["-c", &script, BIN])
        .args(args)
        .output()
        .unwrap()
}

/// The creation modes are passed to mkdir/open, so they must be 0700/0600
/// under a permissive (000) and a restrictive (077) umask as well as 022.
#[tokio::test(flavor = "multi_thread")]
async fn state_modes_are_700_600_under_umask_000_and_077() {
    for um in ["000", "077"] {
        let d = tempfile::tempdir().unwrap();
        let fake = start(vec![ok(text_body("done"))]).await;
        let s = Setup::new(d.path(), &fake.url);
        let cfg = s.config_path();
        let (c, h) = (
            cfg.to_str().unwrap().to_string(),
            s.home().to_str().unwrap().to_string(),
        );
        let out = tokio::task::spawn_blocking(move || {
            run_bin_umask(um, &["--config", &c, "--home", &h, "run", "hi"])
        })
        .await
        .unwrap();
        assert_eq!(out.status.code(), Some(0), "umask {um}: {out:?}");
        let sid = events(&out)[0]["session_id"].as_str().unwrap().to_string();
        let sd = sessions_dir(&s);
        for (p, want) in [
            (s.home(), 0o700),
            (s.home().join("agents"), 0o700),
            (s.home().join("agents").join(s.agent), 0o700),
            (sd.clone(), 0o700),
            (sd.join(format!("{sid}.jsonl")), 0o600),
            (sd.join(format!("{sid}.lock")), 0o600),
        ] {
            assert_eq!(mode(&p), want, "umask {um}: {p:?}");
        }
    }
}

/// Symlink policy for harness state: nothing BELOW the home is ever followed
/// (the home path itself is operator-chosen and may be a symlink). A symlinked
/// `agents`, agent or `sessions` directory is refused, and nothing is created
/// through it.
#[tokio::test(flavor = "multi_thread")]
async fn symlinked_state_directories_are_refused_and_nothing_is_created_through_them() {
    for which in ["agents", "agent", "sessions"] {
        let d = tempfile::tempdir().unwrap();
        let fake = start(vec![ok(text_body("done"))]).await;
        let s = Setup::new(d.path(), &fake.url);
        let outside = d.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let home = s.home();
        let agents = home.join("agents");
        let agent = agents.join(s.agent);
        let sessions = agent.join("sessions");
        match which {
            "agents" => {
                std::fs::create_dir_all(&home).unwrap();
                std::os::unix::fs::symlink(&outside, &agents).unwrap();
            }
            "agent" => {
                std::fs::create_dir_all(&agents).unwrap();
                std::os::unix::fs::symlink(&outside, &agent).unwrap();
            }
            _ => {
                std::fs::create_dir_all(&agent).unwrap();
                std::os::unix::fs::symlink(&outside, &sessions).unwrap();
            }
        }
        let cfg = s.config_path();
        let (c, h) = (
            cfg.to_str().unwrap().to_string(),
            home.to_str().unwrap().to_string(),
        );
        let out = tokio::task::spawn_blocking(move || {
            run_bin(&["--config", &c, "--home", &h, "run", "hi"], &[])
        })
        .await
        .unwrap();
        assert_ne!(out.status.code(), Some(0), "{which}: {out:?}");
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            0,
            "{which}: something was created through the symlink"
        );
    }
}

/// The home path itself may be reached through a symlink (operator-chosen).
#[tokio::test(flavor = "multi_thread")]
async fn a_symlinked_home_path_is_accepted_but_state_beneath_it_is_checked() {
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![ok(text_body("done"))]).await;
    let s = Setup::new(d.path(), &fake.url);
    let real = d.path().join("realhome");
    std::fs::create_dir_all(&real).unwrap();
    std::os::unix::fs::symlink(&real, s.home()).unwrap();
    let cfg = s.config_path();
    let (c, h) = (
        cfg.to_str().unwrap().to_string(),
        s.home().to_str().unwrap().to_string(),
    );
    let out = tokio::task::spawn_blocking(move || {
        run_bin(&["--config", &c, "--home", &h, "run", "hi"], &[])
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(real.join("agents").is_dir());
}
