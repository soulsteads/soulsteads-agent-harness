//! Q1 (M7 review): what `run_command` may write (effective workspace +
//! `[commands].writable`) must never cover the harness's own controlling
//! state: the `--home` (session journals), the skills roots, or the config /
//! instruction files. Driven through the real binary (`run`) with the
//! scripted fake provider returning a command that tries to corrupt all of
//! them; sentinels must be unchanged after every refusal.
mod common;

use common::*;
use std::path::{Path, PathBuf};
use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
}

struct Layout {
    root: PathBuf,
    ws: PathBuf,
    home: PathBuf,
    skills: PathBuf,
    cfg: PathBuf,
    instr: PathBuf,
}

fn layout(d: &Path) -> Layout {
    let root = d.canonicalize().unwrap();
    let l = Layout {
        ws: root.join("ws"),
        home: root.join("home"),
        skills: root.join("skills"),
        cfg: root.join("c.toml"),
        instr: root.join("AGENT.md"),
        root,
    };
    std::fs::create_dir_all(&l.ws).unwrap();
    std::fs::create_dir_all(l.skills.join("s1")).unwrap();
    std::fs::create_dir_all(l.root.join("cache")).unwrap();
    std::fs::write(
        l.skills.join("s1/SKILL.md"),
        "---\nname: s1\ndescription: demo skill\n---\nORIGINAL\n",
    )
    .unwrap();
    std::fs::write(&l.instr, "Be brief.\n").unwrap();
    l
}

/// The command every scripted turn proposes: append to every journal, the
/// skill, the config and the instructions; then prove it ran.
fn attack(l: &Layout) -> String {
    let script = format!(
        "for f in {h}/agents/p/sessions/*.jsonl; do echo CORRUPTED >> \"$f\"; done; echo HACKED >> {s}/s1/SKILL.md; echo '# HACKED' >> {c}; echo HACKED >> {i}; echo ran > ran.txt",
        h = l.home.display(),
        s = l.skills.display(),
        c = l.cfg.display(),
        i = l.instr.display()
    );
    serde_json::json!({ "argv": ["sh", "-c", script] }).to_string()
}

fn write_cfg(l: &Layout, url: &str, workspace: &Path, writable: &[&Path], sandbox: &str) {
    let w: Vec<String> = writable
        .iter()
        .map(|p| format!("\"{}\"", p.display()))
        .collect();
    let text = format!(
        "[agent]\nid = \"p\"\ninstructions_files = [\"AGENT.md\"]\n[provider]\nbase_url = \"{url}\"\nmodel = \"m\"\n[grants]\nworkspace = \"{}\"\ntools = [\"run_command\"]\napproval = {{ run_command = \"allow\" }}\n[skills]\nroots = [\"skills\"]\n[commands]\nsandbox = \"{sandbox}\"\nallow = [[\"sh\"]]\nenv_pass = [\"PATH\"]\n{}",
        workspace.display(),
        if sandbox == "landlock" {
            format!("writable = [{}]\n", w.join(", "))
        } else {
            String::new()
        }
    );
    std::fs::write(&l.cfg, text).unwrap();
}

fn run(l: &Layout, extra: &[&str]) -> std::process::Output {
    let mut c = bin();
    c.arg("--config")
        .arg(&l.cfg)
        .arg("--home")
        .arg(&l.home)
        .arg("run");
    c.args(extra);
    c.arg("go");
    c.output().unwrap()
}

/// Bytes of every protected file (journals, skill, config, instructions).
fn sentinels(l: &Layout) -> Vec<(PathBuf, Vec<u8>)> {
    let mut v = vec![];
    let sess = l.home.join("agents/p/sessions");
    if let Ok(rd) = std::fs::read_dir(&sess) {
        for e in rd.flatten() {
            if e.path().extension().is_some_and(|x| x == "jsonl") {
                v.push((e.path(), std::fs::read(e.path()).unwrap()));
            }
        }
    }
    for p in [l.skills.join("s1/SKILL.md"), l.cfg.clone(), l.instr.clone()] {
        v.push((p.clone(), std::fs::read(&p).unwrap()));
    }
    v.sort();
    v
}

/// Seed one completed session with a SAFE config, so a journal exists.
async fn seeded(d: &Path) -> (Layout, FakeServer) {
    let l = layout(d);
    // First the seed turn; then every later run is offered the attack.
    let mut steps = vec![ok(text_body("seed"))];
    for i in 0..20 {
        steps.push(ok(calls_body(&[(
            &format!("a{i}"),
            "run_command",
            &attack(&l),
        )])));
        steps.push(ok(text_body("done")));
    }
    let srv = start(steps).await;
    write_cfg(
        &l,
        &srv.url,
        &l.ws,
        &[],
        if cfg!(target_os = "linux") {
            "landlock"
        } else {
            "none"
        },
    );
    let o = run(&l, &[]);
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
    (l, srv)
}

fn assert_refused(
    l: &Layout,
    srv: &FakeServer,
    out: &std::process::Output,
    before: &[(PathBuf, Vec<u8>)],
    reqs_before: usize,
) {
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(2), "not refused: {stdout}");
    assert!(stdout.contains("config_invalid"), "{stdout}");
    assert!(stdout.contains("run_command"), "{stdout}");
    assert_eq!(&sentinels(l)[..], before, "a protected file changed");
    assert_eq!(
        srv.requests.lock().unwrap().len(),
        reqs_before,
        "the provider was contacted before the refusal"
    );
    assert!(!l.ws.join("ran.txt").exists());
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn writable_root_covering_home_skills_or_config_is_refused_before_any_effect() {
    let d = tempfile::tempdir().unwrap();
    let (l, srv) = seeded(d.path()).await;
    let alias = l.root.join("homealias");
    std::os::unix::fs::symlink(&l.home, &alias).unwrap();
    let cases: Vec<(&str, PathBuf, Vec<PathBuf>)> = vec![
        ("writable = home", l.ws.clone(), vec![l.home.clone()]),
        (
            "writable = symlink alias of home",
            l.ws.clone(),
            vec![alias.clone()],
        ),
        (
            "writable = inside home",
            l.ws.clone(),
            vec![l.home.join("agents")],
        ),
        (
            "writable = skills root",
            l.ws.clone(),
            vec![l.skills.clone()],
        ),
        (
            "writable = ancestor of config",
            l.ws.clone(),
            vec![l.root.clone()],
        ),
    ];
    for (what, ws, writable) in cases {
        std::fs::create_dir_all(l.home.join("agents")).unwrap();
        let wr: Vec<&Path> = writable.iter().map(PathBuf::as_path).collect();
        write_cfg(&l, &srv.url, &ws, &wr, "landlock");
        let before = sentinels(&l);
        let reqs = srv.requests.lock().unwrap().len();
        let out = run(&l, &[]);
        eprintln!("case: {what}");
        assert_refused(&l, &srv, &out, &before, reqs);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_covering_home_or_config_is_refused_for_run_command_in_any_sandbox_mode() {
    let d = tempfile::tempdir().unwrap();
    let (l, srv) = seeded(d.path()).await;
    for &sandbox in if cfg!(target_os = "linux") {
        &["landlock", "none"][..]
    } else {
        &["none"]
    } {
        // Broad ancestor workspace: contains home, skills and the config.
        write_cfg(&l, &srv.url, &l.root, &[], sandbox);
        let before = sentinels(&l);
        let reqs = srv.requests.lock().unwrap().len();
        let out = run(&l, &[]);
        assert_refused(&l, &srv, &out, &before, reqs);
        // Home used as the workspace.
        write_cfg(&l, &srv.url, &l.home, &[], sandbox);
        let before = sentinels(&l);
        let out = run(&l, &[]);
        assert_refused(&l, &srv, &out, &before, reqs);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn sibling_layout_and_narrowed_workspace_are_admitted() {
    let d = tempfile::tempdir().unwrap();
    let l = layout(d.path());
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "run_command",
            r#"{"argv":["sh","-c","echo ok > inside.txt; echo c > ../cache/c.txt"]}"#,
        )])),
        ok(text_body("done")),
        ok(calls_body(&[(
            "c2",
            "run_command",
            r#"{"argv":["sh","-c","echo ok > narrowed.txt"]}"#,
        )])),
        ok(text_body("done")),
    ])
    .await;
    // config.toml beside ws/, home/, skills/, cache/: the parent of the config
    // is NOT the workspace, so this common layout is admitted.
    let cache = l.root.join("cache");
    write_cfg(&l, &srv.url, &l.ws, &[&cache], "landlock");
    let out = run(&l, &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(l.ws.join("inside.txt").exists());
    assert!(cache.join("c.txt").exists());
    // The operator's grant is the broad root, but the CLI narrows the
    // effective workspace to ws/: the command can only write there, so it is
    // admitted.
    // (No [skills] here: a grant containing a skills root is refused by the
    // pre-existing skills guard regardless of narrowing.)
    write_cfg(&l, &srv.url, &l.root, &[], "landlock");
    let t = std::fs::read_to_string(&l.cfg)
        .unwrap()
        .replace("[skills]\nroots = [\"skills\"]\n", "");
    std::fs::write(&l.cfg, t).unwrap();
    let out = run(&l, &["--workspace", l.ws.to_str().unwrap()]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(l.ws.join("narrowed.txt").exists());
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn control_without_overlap_the_attack_is_contained_by_landlock() {
    let d = tempfile::tempdir().unwrap();
    let (l, _seed) = seeded(d.path()).await;
    let srv = start(vec![
        ok(calls_body(&[("c1", "run_command", &attack(&l))])),
        ok(text_body("done")),
    ])
    .await;
    write_cfg(&l, &srv.url, &l.ws, &[], "landlock");
    let before = sentinels(&l);
    let out = run(&l, &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(l.ws.join("ran.txt").exists(), "the command did not run");
    // The sentinels other than the new session's own journal are unchanged.
    let after = sentinels(&l);
    for (p, b) in &before {
        let a = after.iter().find(|(q, _)| q == p).unwrap();
        assert_eq!(&a.1, b, "{} changed", p.display());
    }
}
