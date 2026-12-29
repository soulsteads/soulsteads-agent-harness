//! Credential transport admission and offline preview. All endpoints are fixtures.
mod common;

use common::{ok, start, text_body, Setup};
use std::process::Command;

#[test]
fn offline_preview_rejects_remote_plaintext_credentials_without_reading_them() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("agent.toml");
    std::fs::write(&config, "[agent]\nid='check'\n[provider]\nbase_url_env='TEST_ENDPOINT'\nmodel='fixture'\napi_key_env='TEST_MISSING_KEY'\n").unwrap();
    let preview = |endpoint: &str| {
        Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .env_clear()
            .env("HOME", temp.path())
            .env("TEST_ENDPOINT", endpoint)
            .args([
                "--config",
                config.to_str().unwrap(),
                "--home",
                temp.path().join("home").to_str().unwrap(),
                "context",
                "preview",
                "--destination",
                "synthetic",
            ])
            .output()
            .unwrap()
    };
    let refused = preview("http://example.invalid:8000/private-path");
    assert!(!refused.status.success());
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(output.contains("requires HTTPS"));
    assert!(!output.contains("private-path") && !output.contains("TEST_MISSING_KEY"));
    for endpoint in [
        "http://localhost:8000/v1",
        "http://127.0.0.1:8000/v1",
        "https://example.invalid/v1",
    ] {
        assert!(preview(endpoint).status.success());
    }
    assert!(!temp.path().join("home").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn credentialed_loopback_bypasses_proxy_and_remote_http_never_connects() {
    let temp = tempfile::tempdir().unwrap();
    let local = start(vec![ok(text_body("fixture reply"))]).await;
    let proxy = start(vec![]).await;
    let cfg_path = temp.path().join("agent.toml");
    let mut setup = Setup::new(temp.path(), &local.url);
    setup.provider_extra = "api_key_env = 'TEST_PROVIDER_KEY'";
    std::fs::write(&cfg_path, setup.toml()).unwrap();
    let home = setup.home();
    let invoke = |config: std::path::PathBuf, home: std::path::PathBuf, proxy_url: String| async move {
        tokio::task::spawn_blocking(move || {
            Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
                .env_clear()
                .env("HOME", home.parent().unwrap())
                .env("TEST_PROVIDER_KEY", "synthetic-secret")
                .env("HTTP_PROXY", &proxy_url)
                .env("http_proxy", &proxy_url)
                .env("ALL_PROXY", &proxy_url)
                .env("all_proxy", &proxy_url)
                .env("NO_PROXY", "")
                .env("no_proxy", "")
                .arg("--config")
                .arg(config)
                .arg("--home")
                .arg(home)
                .args(["run", "reply briefly"])
                .output()
                .unwrap()
        })
        .await
        .unwrap()
    };
    let out = invoke(cfg_path.clone(), home.clone(), proxy.url.clone()).await;
    assert!(out.status.success(), "local fixture run failed");
    assert_eq!(local.requests.lock().unwrap().len(), 1);
    assert_eq!(proxy.requests.lock().unwrap().len(), 0);
    let remote = Setup::new(temp.path(), "http://example.invalid:8000/v1");
    let mut remote = remote;
    remote.provider_extra = "api_key_env = 'TEST_PROVIDER_KEY'";
    std::fs::write(&cfg_path, remote.toml()).unwrap();
    let out = invoke(cfg_path, temp.path().join("other-home"), proxy.url.clone()).await;
    assert!(!out.status.success());
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(printed.contains("requires HTTPS"));
    assert!(!printed.contains("synthetic-secret") && !printed.contains("example.invalid"));
    assert_eq!(proxy.requests.lock().unwrap().len(), 0);
}
