#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

const HARNESS: &str = env!("CARGO_BIN_EXE_soulsteads-harness");

#[test]
fn neovim_launches_in_granted_workspace_with_explicit_harness_selection() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let workspace = root.join("demo workspace");
    let bin = root.join("editor bin");
    let config = root.join("agent config.toml");
    let home = root.join("state home");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir(&bin).unwrap();
    fs::write(
        &config,
        format!(
            "[agent]\nid = 'demo'\ninstructions = 'Local editor fixture'\n[provider]\nbase_url_env = 'EDITOR_TEST_ENDPOINT'\nmodel = 'fixture'\n[grants]\nworkspace = {:?}\ntools = ['read_file']\n",
            workspace.to_str().unwrap(),
        ),
    )
    .unwrap();
    let editor = bin.join("nvim");
    fs::write(
        &editor,
        r#"#!/bin/sh
printf '%s\n' "$PWD" "$SOULSTEADS_HARNESS_BIN" "$SOULSTEADS_HARNESS_CONFIG" "$SOULSTEADS_HARNESS_HOME" "$@"
exit 19
"#,
    )
    .unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o700)).unwrap();

    let launch = |path: &std::ffi::OsStr| {
        Command::new(HARNESS)
            .current_dir(&root)
            .env_clear()
            .env("PATH", path)
            .env("EDITOR_TEST_ENDPOINT", "http://127.0.0.1:1/v1")
            .env("SOULSTEADS_HARNESS_CONFIG", "ignore-env-config.toml")
            .env("SOULSTEADS_HARNESS_HOME", "ignore-env-state")
            .env("SOULSTEADS_HARNESS_BIN", "ignore-env-binary")
            .args([
                "--config",
                "agent config.toml",
                "--home",
                "state home",
                "neovim",
            ])
            .output()
            .unwrap()
    };
    for path in [bin.as_os_str(), std::ffi::OsStr::new("editor bin")] {
        let output = launch(path);
        assert_eq!(
            output.status.code(),
            Some(19),
            "PATH={path:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .collect::<Vec<_>>(),
            [
                workspace.to_str().unwrap(),
                fs::canonicalize(HARNESS).unwrap().to_str().unwrap(),
                config.to_str().unwrap(),
                home.to_str().unwrap(),
                "-c",
                "CodeCompanionChat adapter=nativeHarness",
            ]
        );
        assert!(!home.exists(), "launch must not create session state");
    }

    let missing = launch(root.join("no editor on path").as_os_str());
    assert_eq!(missing.status.code(), Some(3));
    assert!(missing.stdout.is_empty());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("could not start Neovim"));
    assert!(!home.exists());
}
