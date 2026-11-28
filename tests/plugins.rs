use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_soulsteads-harness");
const MANIFEST: &str = "schema = 1\nname = \"catalog\"\nurl = \"http://127.0.0.1:9/mcp\"\n";

struct Fixture {
    _dir: tempfile::TempDir,
    home: PathBuf,
    config: PathBuf,
    manifest: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let f = Self {
            home: dir.path().join("home"),
            config: dir.path().join("agent.toml"),
            manifest: dir.path().join("plugin.toml"),
            _dir: dir,
        };
        f.config("");
        fs::write(&f.manifest, MANIFEST).unwrap();
        f
    }

    fn config(&self, extra: &str) {
        fs::write(&self.config, format!("[agent]\nid = 'fixture'\n[provider]\nbase_url = 'http://127.0.0.1:9/v1'\nmodel = 'fixture'\n{extra}")).unwrap();
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.env_remove("SOULSTEADS_HARNESS_CONFIG")
            .arg("--home")
            .arg(&self.home);
        cmd
    }

    fn install(&self) -> Output {
        self.cmd()
            .args(["plugin", "install"])
            .arg(&self.manifest)
            .output()
            .unwrap()
    }

    fn caps(&self) -> Output {
        self.cmd()
            .arg("--config")
            .arg(&self.config)
            .arg("capabilities")
            .output()
            .unwrap()
    }
}

fn ok(output: Output) -> serde_json::Value {
    assert!(
        output.status.success(),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn pin(digest: &str) -> String {
    format!("\n[[plugins]]\nsha256 = '{digest}'\n[plugins.tools]\nlookup = 'ask'\n")
}

#[test]
fn install_is_inert_and_explicit_pin_uses_the_retained_bytes() {
    let f = Fixture::new();
    let digest = format!("{:x}", Sha256::digest(MANIFEST));
    assert_eq!(ok(f.install())["sha256"], digest);
    assert_eq!(ok(f.install())["sha256"], digest);
    let path = f.home.join("mcp-plugins").join(format!("{digest}.toml"));
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), MANIFEST);
    fs::remove_file(&f.manifest).unwrap();
    assert_eq!(
        ok(f.cmd().args(["plugin", "show", &digest]).output().unwrap())["name"],
        "catalog"
    );
    assert_eq!(
        ok(f.caps())["protocols"]["mcp"]["servers_configured"],
        serde_json::json!([])
    );
    f.config(&pin(&digest));
    let caps = ok(f.caps());
    assert!(caps["protocols"]["mcp"]["servers_configured"][0]
        .as_str()
        .unwrap()
        .starts_with("mcp_server:catalog:"));
    fs::write(&path, MANIFEST.replace(":9", ":8")).unwrap();
    let refused = f.caps();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stdout).contains("digest mismatch"));
    f.config("");
    assert!(f.caps().status.success());
}

#[test]
fn rejects_unrecognized_manifest_authority_and_invalid_sources_before_creating_state() {
    let f = Fixture::new();
    for invalid in [
        format!("{MANIFEST}command = '/bin/false'\n"),
        format!("{MANIFEST}default_approval = 'allow'\n"),
        MANIFEST.replace("schema = 1", "schema = 2"),
        MANIFEST.replace("127.0.0.1", "example.invalid"),
        MANIFEST.replace("/mcp", "/mcp?query=value"),
        " ".repeat(65537),
    ] {
        fs::write(&f.manifest, invalid).unwrap();
        assert!(!f.install().status.success());
        assert!(!f.home.exists());
    }
    fs::remove_file(&f.manifest).unwrap();
    symlink(&f.config, &f.manifest).unwrap();
    assert!(!f.install().status.success());
    assert!(!f.home.exists());
}

#[test]
fn rejects_duplicate_names_and_symlinked_storage() {
    let f = Fixture::new();
    let digest = ok(f.install())["sha256"].as_str().unwrap().to_owned();
    f.config(&format!("{}\n[[mcp_servers]]\nname = 'catalog'\ntransport = 'http'\nurl = 'http://127.0.0.1:9/mcp'\n", pin(&digest)));
    assert!(String::from_utf8_lossy(&f.caps().stdout).contains("duplicate mcp server name"));
    f.config(&pin(&digest));
    let path = f.home.join("mcp-plugins").join(format!("{digest}.toml"));
    fs::remove_file(&path).unwrap();
    symlink(&f.manifest, &path).unwrap();
    assert!(!f.caps().status.success());
    assert!(!f.install().status.success());
    assert!(path.is_symlink());
    assert_eq!(fs::read_to_string(&f.manifest).unwrap(), MANIFEST);
}
