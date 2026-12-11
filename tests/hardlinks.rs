//! QB1 (M7 repair-1 review): a PRE-EXISTING hard link inside the command
//! workspace to a protected harness file (config, instructions file, MCP
//! `ca_file`, a skill's SKILL.md or bundled resource, a session journal) is a
//! second name for the same inode, so a path/ancestor guard cannot see it and
//! Landlock (writes allowed beneath the workspace) would let a command rewrite
//! it. When `run_command` is granted, every protected file the harness opens
//! must be a regular file with exactly ONE link; otherwise startup is refused
//! before any provider request, MCP start or command.
//!
//! Driven through the real binary (`run`, `acp`) and the library constructor,
//! with the scripted fake provider offering a command that appends through
//! every link. Hard links are created by the test (operator side).
mod common;

use common::*;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
}

struct L {
    ws: PathBuf,
    home: PathBuf,
    cfg: PathBuf,
    instr: PathBuf,
    ca: PathBuf,
    skill: PathBuf,
    resource: PathBuf,
}

fn layout(d: &Path) -> L {
    let root = d.canonicalize().unwrap();
    let l = L {
        ws: root.join("ws"),
        home: root.join("home"),
        cfg: root.join("c.toml"),
        instr: root.join("AGENT.md"),
        ca: root.join("ca.pem"),
        skill: root.join("skills/s1/SKILL.md"),
        resource: root.join("skills/s1/ref.md"),
    };
    std::fs::create_dir_all(&l.ws).unwrap();
    std::fs::create_dir_all(l.skill.parent().unwrap()).unwrap();
    std::fs::write(
        &l.skill,
        "---\nname: s1\ndescription: demo skill\n---\nORIGINAL\n",
    )
    .unwrap();
    std::fs::write(&l.resource, "REFERENCE\n").unwrap();
    std::fs::write(&l.instr, "Be brief.\n").unwrap();
    std::fs::write(&l.ca, "CA-ORIG\n").unwrap();
    l
}

/// `with_ca`: also configure an https MCP server whose `ca_file` is `ca.pem`
/// (never reachable: the refusal must come first).
fn write_cfg(l: &L, url: &str, with_ca: bool) {
    let mut t = format!(
        "[agent]\nid = \"p\"\ninstructions_files = [\"AGENT.md\"]\n[provider]\nbase_url = \"{url}\"\nmodel = \"m\"\n[grants]\nworkspace = \"{}\"\ntools = [\"run_command\"]\napproval = {{ run_command = \"allow\" }}\n[skills]\nroots = [\"skills\"]\n[commands]\nsandbox = \"{sandbox}\"\nallow = [[\"sh\"]]\nenv_pass = [\"PATH\"]\n",
        l.ws.display(),
        sandbox = if cfg!(target_os = "linux") { "landlock" } else { "none" }
    );
    if with_ca {
        t.push_str("[[mcp_servers]]\nname = \"sec\"\ntransport = \"http\"\nurl = \"https://127.0.0.1:9/mcp\"\nca_file = \"ca.pem\"\n");
    }
    std::fs::write(&l.cfg, t).unwrap();
}

/// Append through every `l_*` link in the workspace, then prove it ran.
fn attack() -> String {
    serde_json::json!({"argv": ["sh", "-c",
        "for f in l_*; do [ -e \"$f\" ] && echo HLHACK >> \"$f\"; done; echo ran > ran.txt"]})
    .to_string()
}

fn run(l: &L) -> std::process::Output {
    bin()
        .arg("--config")
        .arg(&l.cfg)
        .arg("--home")
        .arg(&l.home)
        .args(["run", "go"])
        .output()
        .unwrap()
}

fn journals(l: &L) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(l.home.join("agents/p/sessions"))
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn snapshot(l: &L) -> Vec<(PathBuf, Vec<u8>)> {
    let mut v: Vec<(PathBuf, Vec<u8>)> = [&l.cfg, &l.instr, &l.ca, &l.skill, &l.resource]
        .iter()
        .map(|p| ((*p).clone(), std::fs::read(p).unwrap()))
        .collect();
    for j in journals(l) {
        let b = std::fs::read(&j).unwrap();
        v.push((j, b));
    }
    v
}

async fn seeded(d: &Path) -> (L, FakeServer) {
    let l = layout(d);
    let mut steps = vec![ok(text_body("seed"))];
    for i in 0..12 {
        steps.push(ok(calls_body(&[(
            &format!("a{i}"),
            "run_command",
            &attack(),
        )])));
        steps.push(ok(text_body("done")));
    }
    let srv = start(steps).await;
    write_cfg(&l, &srv.url, false);
    let o = run(&l);
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
    assert_eq!(journals(&l).len(), 1);
    (l, srv)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hard_link_to_any_protected_file_refuses_startup_before_any_effect() {
    let d = tempfile::tempdir().unwrap();
    let (l, srv) = seeded(d.path()).await;
    let journal = journals(&l)[0].clone();
    let cases: Vec<(&str, PathBuf, bool)> = vec![
        ("config", l.cfg.clone(), false),
        ("instructions file", l.instr.clone(), false),
        ("ca_file", l.ca.clone(), true),
        ("SKILL.md", l.skill.clone(), false),
        ("skill resource", l.resource.clone(), false),
        ("existing session journal", journal.clone(), false),
    ];
    for (what, target, with_ca) in cases {
        write_cfg(&l, &srv.url, with_ca);
        let link = l.ws.join("l_target");
        std::fs::hard_link(&target, &link).unwrap();
        let before = snapshot(&l);
        let reqs = srv.requests.lock().unwrap().len();
        let out = run(&l);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(2), "{what}: not refused: {stdout}");
        assert!(stdout.contains("config_invalid"), "{what}: {stdout}");
        assert!(stdout.contains("hard link"), "{what}: {stdout}");
        assert_eq!(snapshot(&l), before, "{what}: a protected file changed");
        assert_eq!(journals(&l).len(), 1, "{what}: a session was created");
        assert_eq!(
            srv.requests.lock().unwrap().len(),
            reqs,
            "{what}: provider contacted"
        );
        assert!(!l.ws.join("ran.txt").exists(), "{what}: the command ran");
        std::fs::remove_file(&link).unwrap();
    }
    // Resuming the linked journal is refused as well (fstat on the journal).
    std::fs::hard_link(&journal, l.ws.join("l_target")).unwrap();
    write_cfg(&l, &srv.url, false);
    let sid = journal.file_stem().unwrap().to_str().unwrap().to_string();
    let before = snapshot(&l);
    let out = bin()
        .arg("--config")
        .arg(&l.cfg)
        .arg("--home")
        .arg(&l.home)
        .args(["run", "--session", &sid, "again"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(snapshot(&l), before);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn single_link_files_still_run_and_the_command_cannot_reach_them() {
    let d = tempfile::tempdir().unwrap();
    let (l, _seed) = seeded(d.path()).await;
    let srv = start(vec![
        ok(calls_body(&[("c1", "run_command", &attack())])),
        ok(text_body("done")),
    ])
    .await;
    write_cfg(&l, &srv.url, false);
    // A harmless second link to a NON-protected file is irrelevant.
    std::fs::write(l.ws.join("own.txt"), "x").unwrap();
    std::fs::hard_link(l.ws.join("own.txt"), l.ws.join("l_own")).unwrap();
    let before = snapshot(&l);
    let out = run(&l);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(l.ws.join("ran.txt").exists());
    assert_eq!(
        std::fs::read_to_string(l.ws.join("own.txt")).unwrap(),
        "xHLHACK\n"
    );
    for (p, b) in &before {
        assert_eq!(&std::fs::read(p).unwrap(), b, "{} changed", p.display());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn library_and_acp_entry_points_refuse_a_hard_linked_protected_file() {
    let d = tempfile::tempdir().unwrap();
    let l = layout(d.path());
    let srv = start(vec![]).await;
    write_cfg(&l, &srv.url, false);
    std::fs::hard_link(&l.skill, l.ws.join("l_skill")).unwrap();
    // Library constructor (ACP and A2A build engines through it).
    let loaded = soulsteads_harness::config::Config::load(&l.cfg).unwrap();
    let e = soulsteads_harness::build_engine(
        &loaded,
        &l.home,
        std::sync::Arc::new(soulsteads_harness::events::NullSink),
    )
    .err()
    .expect("engine built despite a hard-linked SKILL.md");
    assert_eq!(e.code(), "config_invalid", "{e}");
    // ACP: the agent refuses at startup, before reading any frame.
    let out = bin()
        .arg("--config")
        .arg(&l.cfg)
        .arg("--home")
        .arg(&l.home)
        .arg("acp")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_ne!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("hard link"));
    assert_eq!(srv.requests.lock().unwrap().len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_run_command_hard_links_are_not_refused() {
    // Supported non-command callers keep working (no new refusal).
    let d = tempfile::tempdir().unwrap();
    let l = layout(d.path());
    let srv = start(vec![ok(text_body("hi"))]).await;
    write_cfg(&l, &srv.url, false);
    let t = std::fs::read_to_string(&l.cfg).unwrap().replace(
        "tools = [\"run_command\"]\napproval = { run_command = \"allow\" }\n",
        "tools = [\"read_file\"]\n",
    );
    std::fs::write(&l.cfg, t).unwrap();
    std::fs::hard_link(&l.cfg, l.ws.join("l_cfg")).unwrap();
    std::fs::hard_link(&l.skill, l.ws.join("l_skill")).unwrap();
    let out = run(&l);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

// ---- Controller reassessment (round 2): inventories must fail closed ----

fn chmod(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Run the attack once more and require refusal before any effect.
fn assert_refused_now(l: &L, srv: &FakeServer, what: &str, inspect: &[&Path]) {
    let before: Vec<Vec<u8>> = inspect.iter().map(|p| read_anyway(p)).collect();
    let reqs = srv.requests.lock().unwrap().len();
    let out = run(l);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let after: Vec<Vec<u8>> = inspect.iter().map(|p| read_anyway(p)).collect();
    assert_eq!(out.status.code(), Some(2), "{what}: not refused: {stdout}");
    assert!(stdout.contains("config_invalid"), "{what}: {stdout}");
    assert_eq!(
        srv.requests.lock().unwrap().len(),
        reqs,
        "{what}: provider contacted"
    );
    assert!(!l.ws.join("ran.txt").exists(), "{what}: the command ran");
    assert_eq!(after, before, "{what}: a protected file changed");
}

/// Read a file whose mode may deny reading (restored afterwards).
fn read_anyway(p: &Path) -> Vec<u8> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(p).unwrap().permissions().mode();
    chmod(p, 0o600);
    let b = std::fs::read(p).unwrap();
    chmod(p, mode & 0o7777);
    b
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hard_link_to_a_write_only_historical_journal_refuses_startup() {
    let d = tempfile::tempdir().unwrap();
    let (l, srv) = seeded(d.path()).await;
    let journal = journals(&l)[0].clone();
    std::fs::hard_link(&journal, l.ws.join("l_alias")).unwrap();
    chmod(&journal, 0o200);
    assert!(
        std::fs::File::open(&journal).is_err(),
        "fixture: journal still readable"
    );
    assert_refused_now(&l, &srv, "write-only journal", &[&journal]);
    chmod(&journal, 0o600);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unlistable_sessions_directory_refuses_startup() {
    let d = tempfile::tempdir().unwrap();
    let (l, srv) = seeded(d.path()).await;
    let journal = journals(&l)[0].clone();
    let sessions = journal.parent().unwrap().to_path_buf();
    std::fs::hard_link(&journal, l.ws.join("l_alias")).unwrap();
    // write+search but no read: entries cannot be listed (a new journal could
    // still be created in it, so this must not be treated as "empty").
    chmod(&sessions, 0o300);
    let r = std::panic::catch_unwind(|| {
        assert_refused_now(&l, &srv, "unlistable sessions dir", &[&journal])
    });
    chmod(&sessions, 0o700);
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hard_link_to_a_write_only_skill_resource_refuses_startup() {
    let d = tempfile::tempdir().unwrap();
    let (l, srv) = seeded(d.path()).await;
    std::fs::hard_link(&l.resource, l.ws.join("l_res")).unwrap();
    chmod(&l.resource, 0o200);
    let r = std::panic::catch_unwind(|| {
        assert_refused_now(&l, &srv, "write-only skill resource", &[&l.resource])
    });
    chmod(&l.resource, 0o600);
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unlistable_skill_subdirectory_refuses_startup() {
    let d = tempfile::tempdir().unwrap();
    let (l, srv) = seeded(d.path()).await;
    let sub = l.skill.parent().unwrap().join("refs");
    std::fs::create_dir_all(&sub).unwrap();
    let hidden = sub.join("deep.md");
    std::fs::write(&hidden, "DEEP\n").unwrap();
    std::fs::hard_link(&hidden, l.ws.join("l_deep")).unwrap();
    chmod(&sub, 0o300);
    let r = std::panic::catch_unwind(|| {
        assert_refused_now(&l, &srv, "unlistable skill subdirectory", &[&l.skill])
    });
    chmod(&sub, 0o700);
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hard_link_to_a_write_only_instructions_file_refuses_startup() {
    let d = tempfile::tempdir().unwrap();
    let (l, srv) = seeded(d.path()).await;
    std::fs::hard_link(&l.instr, l.ws.join("l_instr")).unwrap();
    chmod(&l.instr, 0o200);
    let r = std::panic::catch_unwind(|| {
        assert_refused_now(&l, &srv, "write-only instructions", &[&l.instr])
    });
    chmod(&l.instr, 0o600);
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn absent_optional_state_is_not_a_refusal() {
    // Fresh home (no agents/, no sessions/) and another agent's directory
    // without a sessions/ subdirectory: legitimately absent, admitted.
    let d = tempfile::tempdir().unwrap();
    let l = layout(d.path());
    let srv = start(vec![
        ok(calls_body(&[("c1", "run_command", &attack())])),
        ok(text_body("done")),
    ])
    .await;
    write_cfg(&l, &srv.url, false);
    std::fs::create_dir_all(l.home.join("agents/other")).unwrap();
    let out = run(&l);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(l.ws.join("ran.txt").exists());
}
