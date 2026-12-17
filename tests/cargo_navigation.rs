//! Real Cargo/rustc on a disposable offline project, through the Harness CLI.
mod common;

use common::*;
use serde_json::{json, Value};
use std::fs;

const NAV: &str = r#"{"argv":["cargo","check","--locked","--offline","--message-format=json"],"cargo_navigation":true}"#;
const WRONG_ARGV: &str = r#"{"argv":["cargo","check"],"cargo_navigation":true}"#;
const ALLOW: &str = r#"
[commands]
sandbox = "none"
allow = [["cargo", "check", "--locked", "--offline", "--message-format=json"]]
env_pass = ["PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME"]
"#;

async fn cli(setup: &Setup<'_>) {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
        .arg("--config")
        .arg(setup.config_path())
        .arg("--home")
        .arg(setup.home())
        .args(["run", "Navigate the Rust compile error."])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{:?}", out);
}

async fn request(args: &str) -> FakeServer {
    start(vec![
        ok(calls_body(&[("nav", "run_command", args)])),
        ok(text_body("Done.")),
    ])
    .await
}

fn reply(server: &FakeServer) -> String {
    let requests = server.requests.lock().unwrap();
    let last: Value = serde_json::from_str(&requests[1]).unwrap();
    last["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn compiler_disambiguates_aliased_call_and_returns_exact_ranges() {
    let temp = tempfile::tempdir().unwrap();
    let server = request(NAV).await;
    let mut setup = Setup::new(temp.path(), &server.url);
    setup.tools = &["run_command"];
    setup.grants_extra = r#"approval = { run_command = "allow" }"#;
    setup.extra_toml = ALLOW;
    let ws = setup.workspace();
    fs::create_dir(ws.join("src")).unwrap();
    fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname='route-demo'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        ws.join("Cargo.lock"),
        "version = 3\n\n[[package]]\nname = \"route-demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(ws.join("src/first.rs"), "pub fn submit(_value: u32) {}\n").unwrap();
    fs::write(ws.join("src/second.rs"), "pub fn submit(_value: &str) {}\n").unwrap();
    fs::write(
        ws.join("src/main.rs"),
        "mod first;\nmod second;\nfn main() { use second::submit as chosen; chosen(42); }\n",
    )
    .unwrap();
    cli(&setup).await;
    let text = reply(&server);
    let body: Value = serde_json::from_str(text.strip_prefix("ERROR: ").unwrap()).unwrap();
    assert_eq!(body["status"], "compiler_report");
    assert_eq!(body["incomplete"], false);
    assert_ne!(body["exit_code"], 0);
    let hits = body["locations"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "{body}");
    assert_eq!(hits[0]["path"], "src/main.rs");
    assert_eq!(hits[0]["code"], "E0308");
    assert_eq!(hits[0]["kind"], "diagnostic");
    assert_eq!(hits[0]["line"], 3);
    assert_eq!(hits[0]["column"], 50);
    assert_eq!(hits[0]["end_column"], 52);
    assert_eq!(
        hits[1],
        json!({"path":"src/second.rs","kind":"function_definition",
        "code":"E0308","diagnostic_index":1,"line":1,"column":8,"end_line":1,"end_column":14,
        "byte_start":7,"byte_end":13})
    );
    assert!(!text.contains("first.rs"));
    assert!(!text.contains("_value"));
}

#[tokio::test]
async fn mode_does_not_add_authority_and_missing_cargo_is_visible() {
    let temp = tempfile::tempdir().unwrap();
    let cases = [
        (
            WRONG_ARGV,
            ALLOW.replace(
                "[[\"cargo\", \"check\", \"--locked\", \"--offline\", \"--message-format=json\"]]",
                "[[\"cargo\", \"check\"]]",
            ),
            "requires exact argv",
        ),
        (
            WRONG_ARGV,
            ALLOW.to_string(),
            "does not start with any prefix",
        ),
        (
            NAV,
            ALLOW.replace("cargo\", \"check", "cargo\", \"test"),
            "does not start with any prefix",
        ),
        (
            NAV,
            ALLOW.replace(
                "env_pass = [\"PATH\", \"HOME\", \"CARGO_HOME\", \"RUSTUP_HOME\"]",
                "env = { PATH = \"/nonexistent\" }",
            ),
            "could not start",
        ),
    ];
    for (i, (args, config, expected)) in cases.iter().enumerate() {
        let server = request(args).await;
        let dir = temp.path().join(i.to_string());
        fs::create_dir(&dir).unwrap();
        let mut setup = Setup::new(&dir, &server.url);
        setup.tools = &["run_command"];
        setup.extra_toml = config;
        setup.grants_extra = r#"approval = { run_command = "allow" }"#;
        cli(&setup).await;
        let result = reply(&server);
        assert!(result.contains(expected), "{result}");
        assert!(!setup.workspace().join("target").exists());
    }
}
