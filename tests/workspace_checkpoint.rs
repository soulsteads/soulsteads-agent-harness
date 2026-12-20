use serde_json::Value;
use std::{
    fs,
    os::fd::AsRawFd,
    path::Path,
    process::{Command, Output},
};
use tempfile::TempDir;

struct Fixture {
    _tmp: TempDir,
    home: std::path::PathBuf,
    work: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("workspace");
        let home = tmp.path().join("home");
        fs::create_dir(&work).unwrap();
        fs::write(work.join("approved"), b"original").unwrap();
        fs::write(work.join("unrelated"), b"already dirty").unwrap();
        Self {
            _tmp: tmp,
            home,
            work,
        }
    }

    fn run(&self, command: &str, workspace: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .env_remove("SOULSTEADS_HARNESS_CONFIG")
            .arg("--home")
            .arg(&self.home)
            .args(["workspace-checkpoint", command, "--workspace"])
            .arg(workspace)
            .args(args)
            .output()
            .unwrap()
    }

    fn capture(&self) -> String {
        ok(self.run("create", &self.work, &["--path", "approved"]))["checkpoint"]
            .as_str()
            .unwrap()
            .into()
    }
}

fn ok(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn refused(output: Output, text: &str) {
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(text),
        "{output:?}"
    );
}

#[test]
fn previews_exact_contents_and_requires_a_fresh_plan_without_contacting_a_provider() {
    let f = Fixture::new();
    let id = f.capture();
    fs::write(f.work.join("approved"), b"next").unwrap();
    let preview = ok(f.run("restore", &f.work, &[&id]));
    assert_eq!(preview["local_only"], true);
    assert_eq!(preview["changes"]["approved"]["before_bytes"], 4);
    assert_eq!(preview["changes"]["approved"]["after_bytes"], 8);
    assert_eq!(preview["changes"].as_object().unwrap().len(), 1);
    assert_eq!(fs::read(f.work.join("approved")).unwrap(), b"next");
    let stale = preview["plan"].as_str().unwrap();
    fs::write(f.work.join("approved"), b"another edit").unwrap();
    refused(
        f.run("restore", &f.work, &[&id, "--apply-plan", stale]),
        "stale",
    );
    let preview = ok(f.run("restore", &f.work, &[&id]));
    let applied = ok(f.run(
        "restore",
        &f.work,
        &[&id, "--apply-plan", preview["plan"].as_str().unwrap()],
    ));
    assert_eq!(applied["applied"], serde_json::json!(["approved"]));
    assert_eq!(fs::read(f.work.join("approved")).unwrap(), b"original");
    assert_eq!(
        fs::read(f.work.join("unrelated")).unwrap(),
        b"already dirty"
    );
    let evidence = fs::read(applied["recovery"].as_str().unwrap()).unwrap();
    let evidence: Value = serde_json::from_slice(&evidence).unwrap();
    assert_eq!(
        evidence["before"]["approved"],
        serde_json::json!(b"another edit".as_slice())
    );
}

#[test]
fn refuses_unrelated_changes_changed_workspace_and_nonregular_paths() {
    let f = Fixture::new();
    let id = f.capture();
    fs::write(f.work.join("unrelated"), b"new edits").unwrap();
    refused(f.run("restore", &f.work, &[&id]), "unrelated");
    refused(
        f.run("create", &f.work, &["--path", "../outside"]),
        "relative",
    );
    fs::hard_link(f.work.join("approved"), f.work.join("hardlink")).unwrap();
    refused(
        f.run("create", &f.work, &["--path", "approved"]),
        "singly linked",
    );
    let other = f._tmp.path().join("another");
    fs::rename(&f.work, &other).unwrap();
    fs::create_dir(&f.work).unwrap();
    refused(f.run("restore", &f.work, &[&id]), "identity changed");
}

#[test]
fn leaves_durable_recovery_evidence_when_a_later_write_cannot_start() {
    let mut f = Fixture::new();
    let path = f.work.join("approved");
    let second = f.work.join("second");
    fs::write(&second, b"original second").unwrap();
    let checkpoint = ok(f.run(
        "create",
        &f.work,
        &["--path", "approved", "--path", "second"],
    ));
    let id = checkpoint["checkpoint"].as_str().unwrap();
    // Bring a checkpoint into a separately prepared home whose parent entries
    // were not synced by the capture path. Apply must persist its own chain.
    let source = f
        .home
        .join("workspace-checkpoints")
        .join(format!("{id}.json"));
    f.home = f
        ._tmp
        .path()
        .join("first-restore")
        .join("nested")
        .join("home");
    let target = f.home.join("workspace-checkpoints");
    fs::create_dir_all(&target).unwrap();
    fs::copy(source, target.join(format!("{id}.json"))).unwrap();
    fs::write(&path, b"operator edit").unwrap();
    fs::write(&second, b"other edit").unwrap();
    let preview = ok(f.run("restore", &f.work, &[id]));
    let file = fs::File::open(&second).unwrap();
    // SAFETY: file remains open for the entire interval the child attempts a write.
    assert_eq!(
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    refused(
        f.run(
            "restore",
            &f.work,
            &[id, "--apply-plan", preview["plan"].as_str().unwrap()],
        ),
        "restore interrupted; inspect",
    );
    assert_eq!(fs::read(path).unwrap(), b"original");
    assert_eq!(fs::read(second).unwrap(), b"other edit");
    let state = f.home.join("workspace-checkpoints");
    let entries: Vec<_> = fs::read_dir(state)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert!(entries
        .iter()
        .any(|p| p.to_string_lossy().ends_with(".failed_or_partial.json")));
    let evidence = entries
        .into_iter()
        .find(|p| {
            let n = p.file_name().unwrap().to_string_lossy();
            n.starts_with("restore-") && !n.ends_with(".failed_or_partial.json")
        })
        .unwrap();
    let record: Value = serde_json::from_slice(&fs::read(evidence).unwrap()).unwrap();
    assert_eq!(
        record["before"]["approved"],
        serde_json::json!(b"operator edit".as_slice())
    );
    assert_eq!(
        record["before"]["second"],
        serde_json::json!(b"other edit".as_slice())
    );
}

#[test]
fn refused_checkpoint_paths_do_not_create_home_or_workspace_entries() {
    let mut f = Fixture::new();
    let work = f.work.clone();
    let workspace_alias = f._tmp.path().join("workspace-alias");
    std::os::unix::fs::symlink(&work, &workspace_alias).unwrap();

    for prefix in [&work, &workspace_alias] {
        f.home = prefix.join("unexpected").join("home");
        refused(
            f.run("create", &work, &["--path", "approved"]),
            "separate directory trees",
        );
        assert!(!work.join("unexpected").exists());
    }

    f.home = f._tmp.path().join("absent-home");
    refused(
        f.run(
            "create",
            &f._tmp.path().join("invalid-workspace"),
            &["--path", "approved"],
        ),
        "workspace checkpoint refused",
    );
    assert!(!f.home.exists());
    refused(
        f.run("create", &work, &["--path", "missing"]),
        "workspace checkpoint refused",
    );
    assert!(!f.home.exists());
    assert!(!f.capture().is_empty());
    assert!(f.home.join("workspace-checkpoints").is_dir());
}

#[test]
fn refuses_git_administrative_workspaces_but_accepts_ordinary_worktrees() {
    let f = Fixture::new();
    let dot_git = f.work.join(".git");
    let linked_metadata = dot_git.join("worktrees").join("test");
    fs::create_dir_all(&linked_metadata).unwrap();
    fs::write(linked_metadata.join("HEAD"), b"fixture").unwrap();
    let bare = f._tmp.path().join("separate-store");
    fs::create_dir_all(bare.join("objects")).unwrap();
    fs::create_dir(bare.join("refs")).unwrap();
    fs::write(bare.join("HEAD"), b"fixture").unwrap();
    let alias = f._tmp.path().join("metadata-alias");
    std::os::unix::fs::symlink(&linked_metadata, &alias).unwrap();
    for root in [&dot_git, &linked_metadata, &alias, &bare] {
        refused(f.run("create", root, &["--path", "HEAD"]), "Git metadata");
    }
    assert!(!f.home.exists());
    assert!(!f.capture().is_empty());
}

#[test]
fn separate_git_admin_paths_are_refused_in_an_ordinary_worktree() {
    let f = Fixture::new();
    let admin = f.work.join("repository-data");
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(&f.work)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        output.stdout
    };
    git(&[
        "init",
        "--quiet",
        "--separate-git-dir",
        admin.to_str().unwrap(),
        ".",
    ]);
    git(&["config", "--local", "fixture.marker", "operator-value"]);
    let git_config = fs::read(admin.join("config")).unwrap();
    let head = fs::read(admin.join("HEAD")).unwrap();

    for selected in ["repository-data/config", "repository-data/HEAD"] {
        refused(
            f.run("create", &f.work, &["--path", selected]),
            "Git metadata",
        );
    }
    assert!(!f.home.exists());

    let id = f.capture();
    fs::write(f.work.join("approved"), b"changed content").unwrap();
    let preview = ok(f.run("restore", &f.work, &[&id]));
    assert_eq!(preview["changes"].as_object().unwrap().len(), 1);
    assert!(preview["changes"]["approved"].is_object());
    let plan = preview["plan"].as_str().unwrap();
    let receipt = ok(f.run("restore", &f.work, &[&id, "--apply-plan", plan]));
    assert_eq!(receipt["applied"], serde_json::json!(["approved"]));
    assert_eq!(fs::read(f.work.join("approved")).unwrap(), b"original");
    assert_eq!(
        fs::read(f.work.join("unrelated")).unwrap(),
        b"already dirty"
    );
    assert_eq!(fs::read(admin.join("config")).unwrap(), git_config);
    assert_eq!(fs::read(admin.join("HEAD")).unwrap(), head);
    assert_eq!(
        git(&["config", "--local", "fixture.marker"]),
        b"operator-value\n"
    );
}

#[test]
fn previously_recorded_path_is_refused_after_it_becomes_git_metadata() {
    let f = Fixture::new();
    let directory = f.work.join("repository-data");
    fs::create_dir(&directory).unwrap();
    let config = directory.join("config");
    fs::write(&config, b"ordinary workspace file").unwrap();
    let checkpoint = ok(f.run("create", &f.work, &["--path", "repository-data/config"]));
    let id = checkpoint["checkpoint"].as_str().unwrap();

    fs::write(&config, b"edited file").unwrap();
    let preview = ok(f.run("restore", &f.work, &[id]));
    let plan = preview["plan"].as_str().unwrap();
    fs::create_dir(directory.join("objects")).unwrap();
    fs::create_dir(directory.join("refs")).unwrap();
    fs::write(directory.join("HEAD"), b"ref: refs/heads/main\n").unwrap();

    for args in [vec![id], vec![id, "--apply-plan", plan]] {
        refused(f.run("restore", &f.work, &args), "Git metadata");
    }
    assert_eq!(fs::read(&config).unwrap(), b"edited file");
    assert_eq!(
        fs::read_dir(f.home.join("workspace-checkpoints"))
            .unwrap()
            .count(),
        1
    );
}
