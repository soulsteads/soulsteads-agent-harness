mod common;

use common::*;
use serde_json::json;
use soulsteads_harness::policy::ApprovalMode;

async fn search(endpoint: &str, approve: bool) -> String {
    let dir = tempfile::tempdir().unwrap();
    let model = start(vec![
        ok(calls_body(&[(
            "search",
            "web_search",
            r#"{"query":"Rust programming language","limit":1}"#,
        )])),
        ok(text_body("Done.")),
    ])
    .await;
    let mut s = Setup::new(dir.path(), &model.url);
    let extra = format!("[searxng]\nendpoint = {endpoint:?}");
    s.extra_toml = &extra;
    assert!(s.engine().0.registry.get("web_search").is_none());
    s.tools = &["web_search"];
    assert_eq!(
        s.engine().0.policy.approval_mode("web_search"),
        ApprovalMode::Ask
    );
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
    cmd.arg("--config")
        .arg(s.config_path())
        .arg("--home")
        .arg(s.home())
        .arg("run");
    if approve {
        cmd.arg("--approve-ask");
    }
    let run = cmd
        .arg("Search for Rust programming language.")
        .output()
        .await
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let requests = model.requests.lock().unwrap();
    assert!(requests[0].contains("web_search"));
    requests[1].clone()
}

#[tokio::test]
async fn cli_requires_approval_and_projects_untrusted_hits() {
    let server = start(vec![ok(json!({"results":[
        {"url":"javascript:void(0)"},
        {"title":"Rust","url":"https://rust-lang.org","content":"Rust language","private":"OMIT_ME"},
        {"title":"OMIT_ME","url":"https://other.test"}
    ]}).to_string())]).await;
    let endpoint = format!("{}/search", server.url);
    search(&endpoint, false).await;
    assert!(server.requests.lock().unwrap().is_empty());
    let result = search(&endpoint, true).await;
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    assert!(result.contains("Untrusted data") && result.contains("rust-lang.org"));
    assert!(!result.contains("OMIT_ME") && !result.contains("javascript:"));
}

#[tokio::test]
#[ignore = "requires SEARXNG_TEST_URL with JSON enabled and live engines"]
async fn cli_live_searxng() {
    let result = search(&std::env::var("SEARXNG_TEST_URL").unwrap(), true).await;
    assert!(
        result.contains("Untrusted data")
            && result.contains("https://")
            && result.contains("snippet")
    );
}
