use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

const ROLE: &str = "---\r\ntype: Agent\r\ndescription: Review a revised change.\r\nx-soulsteads-agent:\r\n  version: \"1\"\r\n  name: reviewer\r\n---\r\nPRIVATE_WORKER_BODY\r\n";

fn fixture_dir() -> tempfile::TempDir {
    // macOS can spell its temporary directory via /var -> /private/var.
    tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap()
}

fn inspect(root: &Path, role: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .env_remove("SOULSTEADS_HARNESS_CONFIG")
        .arg("--home")
        .arg(root.join("unused-home"))
        .args(["teammates", "inspect", "--root"])
        .arg(root)
        .arg(role)
        .output()
        .unwrap()
}

fn report(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn role_file(root: &Path, role: &str, bytes: impl AsRef<[u8]>) {
    fs::create_dir_all(root.join(role)).unwrap();
    fs::write(root.join(role).join("AGENT.md"), bytes).unwrap();
}

fn refused(output: Output, case: &str) {
    assert_eq!(output.status.code(), Some(1), "{case}: {output:?}");
    assert!(output.stdout.is_empty(), "{case}: {output:?}");
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.starts_with("teammate inspection refused: "),
        "{case}: {error}"
    );
    assert!(
        !error.contains("PRIVATE_YAML") && !error.contains("PRIVATE_WORKER_BODY"),
        "{case}: {error}"
    );
}

#[test]
fn inspect_a_selected_role_without_loading_config_or_revealing_its_body() {
    let dir = fixture_dir();
    role_file(dir.path(), "reviewer", ROLE);
    role_file(
        dir.path(),
        "unselected",
        "malformed sibling must not be read",
    );
    let output = inspect(dir.path(), "reviewer");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("PRIVATE_WORKER_BODY"));
    assert_eq!(
        report(output),
        json!({
            "inspection_only": true, "name": "reviewer", "description": "Review a revised change.",
            "version": "1", "relative_path": "reviewer/AGENT.md",
            "sha256": format!("{:x}", Sha256::digest(ROLE.as_bytes())),
        })
    );
    assert!(!dir.path().join("unused-home").exists());
}

#[test]
fn inspect_relative_root_ignores_even_an_explicit_invalid_config() {
    let dir = fixture_dir();
    role_file(&dir.path().join("team"), "reviewer", ROLE);
    let output = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .current_dir(dir.path())
        .args([
            "--config",
            "does-not-exist.toml",
            "--home",
            "unused-home",
            "teammates",
            "inspect",
            "--root",
            "team",
            "reviewer",
        ])
        .output()
        .unwrap();
    assert_eq!(report(output)["relative_path"], "reviewer/AGENT.md");
    assert!(!dir.path().join("unused-home").exists());
}

#[test]
fn inspect_accepts_only_the_exact_legacy_shape() {
    let dir = fixture_dir();
    let base = "name: reviewer\ndescription: Legacy review role\n";
    role_file(
        dir.path(),
        "reviewer",
        format!("---\n{base}---\nPRIVATE_WORKER_BODY"),
    );
    let info = report(inspect(dir.path(), "reviewer"));
    assert_eq!(info["version"], "legacy");
    assert_eq!(info["name"], "reviewer");
    assert_eq!(info["description"], "Legacy review role");
    for extra in [
        "version: '1'\n",
        "x-soulsteads-agent: null\n",
        "x-soulsteads-workflow: {}\n",
        "type: Agent\n",
        "PRIVATE_YAML: informational\n",
    ] {
        role_file(
            dir.path(),
            "reviewer",
            format!("---\n{base}{extra}---\nPRIVATE_WORKER_BODY"),
        );
        refused(inspect(dir.path(), "reviewer"), "not exact legacy");
    }
}

#[test]
fn inspect_refuses_unsafe_yaml_even_in_informational_fields() {
    let dir = fixture_dir();
    let deep = format!("info: {}PRIVATE_YAML{}\n", "[".repeat(80), "]".repeat(80));
    for (case, extra) in [
        ("duplicate", "description: PRIVATE_YAML\n"),
        (
            "decoded nested duplicate",
            "info: [{PRIVATE_YAML: a, \"PRIVATE_\\x59AML\": b}]\n",
        ),
        ("anchor", "info: &PRIVATE_YAML []\n"),
        ("alias", "info: *PRIVATE_YAML\n"),
        ("scalar tag", "info: !!str PRIVATE_YAML\n"),
        ("collection tag", "info: !PRIVATE_YAML {}\n"),
        ("merge", "info: {\"<<\": PRIVATE_YAML}\n"),
        ("numeric key", "info: {1: PRIVATE_YAML}\n"),
        (
            "large integer key",
            "info: {0xabcdefabcdefabcdefabcde: PRIVATE_YAML}\n",
        ),
        ("null key", "info: {Null: PRIVATE_YAML}\n"),
        ("complex key", "info: {? [a, b]: PRIVATE_YAML}\n"),
        ("embedded NUL", "info: PRIVATE_YAML\0\n"),
        ("deep nesting", &deep),
        ("multiple documents", "--- {info: PRIVATE_YAML}\n"),
        ("invalid YAML", "info: [PRIVATE_YAML\n"),
    ] {
        let raw = ROLE.replace(
            "---\r\nPRIVATE_WORKER_BODY",
            &format!("{extra}---\r\nPRIVATE_WORKER_BODY"),
        );
        role_file(dir.path(), "reviewer", raw);
        refused(inspect(dir.path(), "reviewer"), case);
    }
}

#[test]
fn inspect_refuses_malformed_v1_without_legacy_fallback() {
    let dir = fixture_dir();
    let long = "é".repeat(129);
    for (case, from, to) in [
        ("typed version", "\"1\"", "1"),
        ("unknown version", "\"1\"", "'2'"),
        ("role mismatch", "name: reviewer", "name: PRIVATE_YAML"),
        ("type", "type: Agent", "type: PRIVATE_YAML"),
        (
            "foreign extension",
            "type: Agent",
            "type: Agent\r\nx-soulsteads-workflow: {}",
        ),
        (
            "extra extension key",
            "name: reviewer",
            "name: reviewer\r\n  PRIVATE_YAML: true",
        ),
        ("blank description", "Review a revised change.", "'  '"),
        (
            "control in description",
            "Review a revised change.",
            "\"PRIVATE_YAML\\t\"",
        ),
        (
            "line separator in description",
            "Review a revised change.",
            "\"PRIVATE_YAML\\u2028\"",
        ),
        ("long UTF-8 description", "Review a revised change.", &long),
        (
            "non-string title",
            "type: Agent",
            "type: Agent\r\ntitle: true",
        ),
        (
            "multiline title",
            "type: Agent",
            "type: Agent\r\ntitle: \"PRIVATE_YAML\\nline\"",
        ),
    ] {
        role_file(dir.path(), "reviewer", ROLE.replace(from, to));
        refused(inspect(dir.path(), "reviewer"), case);
    }
}

#[test]
fn inspect_admits_inert_yaml_12_information_and_exact_size_limit() {
    let dir = fixture_dir();
    let mut raw = ROLE.replace("\"1\"", "'1'").replace("type: Agent", "type: Agent\r\ntitle: Example\r\nname: Not the role ID\r\ninfo: [{on: true, NaN: 1, '1': null}]\r\n");
    raw.push_str(&"x".repeat(16 * 1024 - raw.len()));
    role_file(dir.path(), "reviewer", &raw);
    let info = report(inspect(dir.path(), "reviewer"));
    assert_eq!(
        info["sha256"],
        format!("{:x}", Sha256::digest(raw.as_bytes()))
    );
    assert!(info.get("info").is_none());
    raw.push('x');
    role_file(dir.path(), "reviewer", raw);
    refused(inspect(dir.path(), "reviewer"), "one byte over limit");
}

#[test]
fn inspect_refuses_invalid_markdown_framing() {
    let dir = fixture_dir();
    for (case, bytes) in [
        ("BOM", format!("\u{feff}{ROLE}").into_bytes()),
        ("invalid UTF-8", [ROLE.as_bytes(), &[0xff]].concat()),
        ("indented opening", format!(" {ROLE}").into_bytes()),
        (
            "closing delimiter with padding",
            ROLE.replace("---\r\nPRIVATE", "--- \r\nPRIVATE")
                .into_bytes(),
        ),
        (
            "blank body",
            ROLE.replace("PRIVATE_WORKER_BODY", "\t  ").into_bytes(),
        ),
    ] {
        role_file(dir.path(), "reviewer", bytes);
        refused(inspect(dir.path(), "reviewer"), case);
    }
}

#[test]
fn inspect_selects_a_single_valid_role_component() {
    let dir = fixture_dir();
    let long = "x".repeat(65);
    for role in ["../reviewer", "a/b", "Reviewer", "réviewer", "", &long] {
        refused(inspect(dir.path(), role), "invalid role ID");
    }
    let role = format!("-_{}", "9".repeat(62));
    role_file(
        dir.path(),
        &role,
        ROLE.replace("name: reviewer", &format!("name: '{role}'")),
    );
    assert_eq!(report(inspect(dir.path(), &role))["name"], role);
}

#[test]
fn inspect_refuses_symlinked_components_and_nonregular_or_linked_leaves() {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, fs::symlink},
    };

    let dir = fixture_dir();
    let root = dir.path().join("actual/teammates");
    role_file(&root, "reviewer", ROLE);
    symlink(&root, dir.path().join("root-link")).unwrap();
    symlink(dir.path().join("actual"), dir.path().join("ancestor-link")).unwrap();
    refused(
        inspect(&dir.path().join("root-link"), "reviewer"),
        "root symlink",
    );
    refused(
        inspect(&dir.path().join("ancestor-link/teammates"), "reviewer"),
        "ancestor symlink",
    );

    let outside = dir.path().join("outside");
    fs::rename(root.join("reviewer"), &outside).unwrap();
    symlink(&outside, root.join("reviewer")).unwrap();
    refused(inspect(&root, "reviewer"), "role symlink");
    fs::remove_file(root.join("reviewer")).unwrap();
    fs::create_dir(root.join("reviewer")).unwrap();
    let leaf = root.join("reviewer/AGENT.md");
    symlink(outside.join("AGENT.md"), &leaf).unwrap();
    refused(inspect(&root, "reviewer"), "leaf symlink");
    fs::remove_file(&leaf).unwrap();
    fs::hard_link(outside.join("AGENT.md"), &leaf).unwrap();
    refused(inspect(&root, "reviewer"), "hard link");
    fs::remove_file(&leaf).unwrap();
    fs::create_dir(&leaf).unwrap();
    refused(inspect(&root, "reviewer"), "directory leaf");
    fs::remove_dir(&leaf).unwrap();
    let fifo = CString::new(leaf.as_os_str().as_bytes()).unwrap();
    // SAFETY: a valid NUL-terminated path in the test directory.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    refused(inspect(&root, "reviewer"), "FIFO leaf");
}
