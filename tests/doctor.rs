//! The doctor displays decisions without running the engine's tool loop.
mod common;

use common::{calls_body, ok, sse, start, start_with_reply_headers, text_body, Setup, Step};
use serde_json::{json, Value};
use std::{path::Path, process::Output};
use tokio::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_soulsteads-harness");

async fn doctor(profile: &Path, home: &Path, opts: &[&str]) -> Output {
    Command::new(BIN)
        .arg("--config")
        .arg(profile)
        .arg("--home")
        .arg(home)
        .args(["doctor", "--json"])
        .args(opts)
        .env("HARNESS_DOCTOR_FIXTURE_KEY", "PRIVATE-FIXTURE-CREDENTIAL")
        .env(
            "HARNESS_DOCTOR_A2A_FIXTURE_KEY",
            "PRIVATE-A2A-FIXTURE-CREDENTIAL-ONLY",
        )
        .env("HARNESS_DOCTOR_INVALID_KEY", "PRIVATE-FIXTURE\nINVALID")
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("http_proxy", "http://127.0.0.1:1")
        .output()
        .await
        .unwrap()
}

fn report(output: &Output, expected: bool) -> Value {
    assert_eq!(output.status.success(), expected, "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
async fn default_reports_effective_grants_without_starting_a_provider_or_mcp() {
    let server = start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let endpoint = format!("{}/PRIVATE-ROUTE-DETAIL", server.url);
    let mut setup = Setup::new(dir.path(), &endpoint);
    setup.tools = &["read_file", "edit_files", "ask_operator"];
    setup.grants_extra = "approval = {read_file='deny',edit_files='allow'}";
    setup.instructions = "PRIVATE-PROFILE-INSTRUCTIONS";
    setup.provider_extra = "api_key_env = 'HARNESS_DOCTOR_FIXTURE_KEY'\nstream = true";
    setup.extra_toml = r#"
[[mcp_servers]]
name = "private-mcp-server"
transport = "stdio"
command = "/no/such/private-mcp-command"
"#;
    let nested = setup.workspace().join("PRIVATE-DIRECTORY");
    std::fs::create_dir(&nested).unwrap();
    let output = doctor(
        &setup.config_path(),
        &setup.home(),
        &["--workspace", nested.to_str().unwrap()],
    )
    .await;
    let report = report(&output, true);
    assert_eq!(report["version"], 1);
    assert_eq!(report["mode"], "offline");
    assert_eq!(report["ready"], true);
    assert_eq!(report["provider"]["adapter"], "openai-compat");
    assert_eq!(report["provider"]["model"], "fake-model");
    assert_eq!(
        report["provider"]["origin"],
        server.url.trim_end_matches("/v1")
    );
    assert_eq!(report["provider"]["configured_streaming"], true);
    assert_eq!(report["provider"]["declared_vision"], false);
    assert_eq!(report["provider"]["credential"], "available");
    assert_eq!(report["probes"], json!([]));
    assert_eq!(
        report["tools"],
        json!([
            {"tool":"ask_operator","availability":"requires_live_operator_surface","approval":"allow"},
            {"tool":"edit_files","availability":"available","approval":"ask"},
            {"tool":"read_file","availability":"denied","approval":"deny"}
        ]),
    );
    assert!(report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["code"] == "mcp_not_started"));
    for secret in [
        "PRIVATE-",
        "private-mcp-server",
        "HARNESS_DOCTOR_FIXTURE_KEY",
        dir.path().to_str().unwrap(),
    ] {
        assert!(!report.to_string().contains(secret), "{report}");
    }
    assert!(server.requests.lock().unwrap().is_empty());
    assert!(!setup.home().exists());
}

#[tokio::test]
async fn bad_profile_scope_and_credentials_are_redacted_even_when_live_is_requested() {
    let server = start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &server.url);
    let outside = dir.path().join("PRIVATE-OUTSIDE");
    std::fs::create_dir(&outside).unwrap();
    setup.provider_extra = "api_key_env='PRIVATE_MISSING_DOCTOR_KEY'";
    let cfg = setup.config_path();
    let output = doctor(
        &cfg,
        &setup.home(),
        &["--workspace", outside.to_str().unwrap(), "--live", "tools"],
    )
    .await;
    let result = report(&output, false);
    assert_eq!(result["provider"]["credential"], "missing");
    let findings = result["findings"].as_array().unwrap();
    assert!(findings
        .iter()
        .any(|item| item["code"] == "workspace_unavailable"));
    assert!(findings
        .iter()
        .any(|item| item["code"] == "credential_missing"));
    assert_eq!(result["probes"][0]["status"], "skipped");
    assert!(!result.to_string().contains("PRIVATE"));
    std::fs::write(&cfg, "[provider]\nbad = 'PRIVATE-PARSE-LINE' broken\n").unwrap();
    let result = report(&doctor(&cfg, &setup.home(), &[]).await, false);
    assert_eq!(result["findings"][0]["code"], "profile_unavailable");
    assert!(!result.to_string().contains("PRIVATE"));
    assert!(server.requests.lock().unwrap().is_empty());
    assert!(!setup.home().exists());
}

#[tokio::test]
async fn live_checks_send_only_bounded_synthetic_payloads_and_never_execute_functions() {
    let server = start(vec![
        ok(text_body("HARNESS_DOCTOR_OK")),
        ok(sse(&[
            json!({"choices":[{"index":0,"delta":{"content":"HARNESS_DOCTOR_"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"content":"OK"},"finish_reason":"stop"}]}),
        ])),
        ok(calls_body(&[(
            "dummy",
            "harness_doctor_echo",
            r#"{"token":"HARNESS_DOCTOR_OK"}"#,
        )])),
        ok(text_body("RED GREEN BLUE")),
    ]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.instructions = "PRIVATE-INSTRUCTIONS";
    setup.provider_extra = "api_key_env='HARNESS_DOCTOR_FIXTURE_KEY'\n[provider.extra_body]\nprivate_field='PRIVATE-EXTRA'";
    let cfg = setup.config_path();
    let before = std::fs::read(&cfg).unwrap();
    let output = doctor(
        &cfg,
        &setup.home(),
        &["--live", "vision,tools,streaming,text,tools"],
    )
    .await;
    let result = report(&output, true);
    assert_eq!(result["mode"], "live");
    assert_eq!(result["provider"]["request_extras_configured"], true);
    let probes = result["probes"].as_array().unwrap();
    assert_eq!(probes.len(), 4);
    assert!(
        probes.iter().all(|probe| probe["status"] == "passed"),
        "{result}"
    );
    assert!(!result.to_string().contains("fake-served"));
    assert!(!result.to_string().contains("HARNESS_DOCTOR_OK"));
    assert!(!result.to_string().contains("PRIVATE-"));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    let requests: Vec<Value> = requests
        .iter()
        .map(|text| {
            assert!(!text.contains("PRIVATE-"));
            assert!(!text.contains("write_file"));
            serde_json::from_str(text).unwrap()
        })
        .collect();
    for request in &requests {
        assert_eq!(request["messages"].as_array().unwrap().len(), 1);
        assert_eq!(request["messages"][0]["role"], "user");
        assert_eq!(request["max_tokens"], 1024);
    }
    assert_eq!(requests[1]["stream"], true);
    assert_eq!(requests[2]["tool_choice"], "required");
    assert_eq!(requests[2]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(
        requests[2]["tools"][0]["function"]["name"],
        "harness_doctor_echo"
    );
    let image = requests[3]["messages"][0]["content"][1]["image_url"]["url"]
        .as_str()
        .unwrap();
    assert!(image.starts_with("data:image/png;base64,"));
    assert_eq!(std::fs::read(&cfg).unwrap(), before);
    assert!(!setup.home().exists());
}

#[tokio::test]
async fn probe_failures_are_redacted_and_do_not_retry_or_follow_redirects() {
    let other = start(vec![]).await;
    let redirect = Box::leak(format!("Location: {}/private\r\n", other.url).into_boxed_str());
    let server = start_with_reply_headers(vec![
        (
            Step {
                delay_ms: 0,
                status: 302,
                body: "PRIVATE-REDIRECT".into(),
            },
            redirect,
        ),
        (ok(text_body("HARNESS_DOCTOR_OK")), ""),
        (
            ok(calls_body(&[(
                "hostile",
                "write_file",
                r#"{"path":"PRIVATE-NOT-EXECUTED","content":"no"}"#,
            )])),
            "",
        ),
        (ok(text_body("PRIVATE-VISION-REPLY")), ""),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let setup = Setup::new(dir.path(), &server.url);
    let output = doctor(
        &setup.config_path(),
        &setup.home(),
        &["--live", "text,streaming,tools,vision"],
    )
    .await;
    let result = report(&output, false);
    assert_eq!(result["probes"][0]["http_status"], 302);
    assert_eq!(result["probes"][1]["code"], "stream_not_observed");
    assert_eq!(result["probes"][2]["code"], "unexpected_response");
    assert_eq!(result["probes"][3]["code"], "unexpected_response");
    assert!(!result.to_string().contains("PRIVATE"));
    assert_eq!(server.requests.lock().unwrap().len(), 4);
    assert!(other.requests.lock().unwrap().is_empty());
    assert!(!setup.workspace().join("PRIVATE-NOT-EXECUTED").exists());
    assert!(!setup.home().exists());
}

#[tokio::test]
async fn bare_live_flag_checks_text_and_a_credential_shaped_model_is_never_sent() {
    let server = start(vec![Step {
        delay_ms: 0,
        status: 401,
        body: r#"{"error":{"message":"PRIVATE-FIXTURE-CREDENTIAL"}}"#.into(),
    }])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.provider_extra = "api_key_env='HARNESS_DOCTOR_FIXTURE_KEY'";
    let result = report(
        &doctor(&setup.config_path(), &setup.home(), &["--live"]).await,
        false,
    );
    assert_eq!(result["probes"].as_array().unwrap().len(), 1);
    assert_eq!(result["probes"][0]["feature"], "text");
    assert_eq!(result["probes"][0]["http_status"], 401);
    assert!(!result.to_string().contains("PRIVATE"));
    setup.model = "PRIVATE-FIXTURE-CREDENTIAL";
    let result = report(
        &doctor(&setup.config_path(), &setup.home(), &["--live"]).await,
        false,
    );
    assert_eq!(result["provider"]["model"], Value::Null);
    assert_eq!(result["probes"][0]["status"], "skipped");
    assert!(result["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["code"] == "model_label_unsafe"));
    assert!(!result.to_string().contains("PRIVATE"));
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn gemini_profile_reports_supported_streaming_and_rejects_vision() {
    let server = start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.provider_extra = "kind = 'gemini-generate-content'\napi_key_env = 'HARNESS_DOCTOR_FIXTURE_KEY'\nstream = true";
    let output = doctor(&setup.config_path(), &setup.home(), &[]).await;
    let result = report(&output, true);
    assert_eq!(result["provider"]["adapter"], "gemini-generate-content");
    assert_eq!(result["provider"]["credential"], "available");
    assert_eq!(result["provider"]["configured_streaming"], true);
    let unsupported = result["provider"]["unsupported"].as_array().unwrap();
    assert!(unsupported.contains(&json!("vision")));
    assert!(unsupported.contains(&json!("reasoning_effort")));
    assert!(!unsupported.contains(&json!("streaming")));
    assert!(server.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn connections_distinguish_host_local_dependencies_without_contact_or_identifiers() {
    let server = start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.extra_toml = r#"
[[mcp_servers]]
name = "private-worker"
transport = "stdio"
command = "/no/such/private-command"
env_pass = ["HARNESS_DOCTOR_FIXTURE_KEY"]

[[mcp_servers]]
name = "private-board"
transport = "http"
url = "https://localhost.private.invalid/PRIVATE-ROUTE"
header_value_env = "HARNESS_DOCTOR_FIXTURE_KEY"
ca_file = "PRIVATE-CA"

[[mcp_servers]]
name = "private-local"
transport = "http"
url = "http://[::1]:8080/PRIVATE-ROUTE"
"#;
    let path = setup.config_path();
    let result = report(
        &doctor(&path, &setup.home(), &["--connections"]).await,
        true,
    );
    assert_eq!(
        result["connections"],
        json!([
            {"role":"provider","index":1,"transport":"http","scope":"loopback","security":"plaintext","environment":"not_required"},
            {"role":"mcp","index":1,"transport":"stdio","scope":"process","security":"local","environment":"available"},
            {"role":"mcp","index":2,"transport":"streamable-http","scope":"network","security":"custom_ca","environment":"available"},
            {"role":"mcp","index":3,"transport":"streamable-http","scope":"loopback","security":"plaintext","environment":"not_required"}
        ])
    );
    let rendered = result.to_string();
    assert!(!rendered.to_lowercase().contains("private"));
    assert!(!rendered.contains("HARNESS_DOCTOR_FIXTURE_KEY"));
    let conflict = doctor(&path, &setup.home(), &["--connections", "--live"]).await;
    assert_eq!(conflict.status.code(), Some(2));
    assert!(server.requests.lock().unwrap().is_empty());
    assert!(!setup.home().exists());
}

#[tokio::test]
async fn connections_fail_locally_for_missing_integration_settings_only_when_requested() {
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), "https://router.example.invalid/v1");
    setup.extra_toml = r#"
[[mcp_servers]]
name = "private"
transport = "http"
url = "https://private.invalid/mcp"
header_value_env = "HARNESS_DOCTOR_PRIVATE_MISSING"

[[mcp_servers]]
name = "worker"
transport = "stdio"
command = "false"
env_pass = ["HARNESS_DOCTOR_PRIVATE_MISSING"]

[a2a]
enabled = true
token_env = "HARNESS_DOCTOR_PRIVATE_MISSING"
[a2a_peers.private]
address = "127.0.0.1:8470"
token_env = "HARNESS_DOCTOR_PRIVATE_MISSING"
"#;
    let path = setup.config_path();
    let default = report(&doctor(&path, &setup.home(), &[]).await, true);
    assert!(default.get("connections").is_none());
    let result = report(
        &doctor(&path, &setup.home(), &["--connections"]).await,
        false,
    );
    let entries = result["connections"].as_array().unwrap();
    assert_eq!(entries.len(), 5);
    assert_eq!(entries[0]["security"], "tls");
    assert_eq!(entries[3]["role"], "a2a_peer");
    assert_eq!(entries[4]["role"], "a2a_listener");
    assert!(entries[1..]
        .iter()
        .all(|e| e["environment"] == "missing_or_invalid"));
    assert!(!result.to_string().to_lowercase().contains("private"));
    assert!(result["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["code"] == "integration_environment_unavailable"));
}

#[tokio::test]
async fn connections_report_configured_a2a_tls_without_probing_or_identifiers() {
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), "http://127.0.0.1:1/v1");
    setup.extra_toml = r#"
[a2a]
enabled = true
bind = "192.0.2.10:1"
tls_cert = "private-missing-cert.pem"
tls_key = "private-missing-key.pem"
token_env = "HARNESS_DOCTOR_A2A_FIXTURE_KEY"

[a2a_peers.private-legacy]
address = "127.0.0.1:1"
token_env = "HARNESS_DOCTOR_A2A_FIXTURE_KEY"

[a2a_peers.private-secure]
url = "https://private-peer.example.invalid/a2a"
token_env = "HARNESS_DOCTOR_A2A_FIXTURE_KEY"
"#;
    let result = report(
        &doctor(&setup.config_path(), &setup.home(), &["--connections"]).await,
        true,
    );
    let entries = result["connections"].as_array().unwrap();
    assert_eq!(
        entries[1..],
        [
            json!({"role":"a2a_peer","index":1,"transport":"http","scope":"loopback","security":"plaintext","environment":"available"}),
            json!({"role":"a2a_peer","index":2,"transport":"http","scope":"network","security":"tls","environment":"available"}),
            json!({"role":"a2a_listener","index":1,"transport":"http","scope":"network","security":"tls","environment":"available"}),
        ]
    );
    let rendered = result.to_string();
    assert!(!rendered.to_lowercase().contains("private"));
    assert!(!rendered.contains("HARNESS_DOCTOR_A2A_FIXTURE_KEY"));
    assert!(!rendered.contains("192.0.2.10"));
    assert!(!setup.home().exists());
}

#[tokio::test]
async fn connections_flag_a_plaintext_network_provider_without_a_live_request() {
    let dir = tempfile::tempdir().unwrap();
    let setup = Setup::new(dir.path(), "http://router.example.invalid/v1");
    let result = report(
        &doctor(&setup.config_path(), &setup.home(), &["--connections"]).await,
        false,
    );
    assert!(result["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["code"] == "network_plaintext"));
}

#[tokio::test]
async fn connections_accept_mapped_loopback_for_chat_completions() {
    let dir = tempfile::tempdir().unwrap();
    let mut setup = Setup::new(dir.path(), "http://[::ffff:127.0.0.1]:1/v1");
    setup.provider_extra = "api_key_env = 'HARNESS_DOCTOR_FIXTURE_KEY'";
    let result = report(
        &doctor(&setup.config_path(), &setup.home(), &["--connections"]).await,
        true,
    );
    assert_eq!(result["connections"][0]["scope"], "loopback");
    assert_eq!(result["connections"][0]["security"], "plaintext");
    assert_eq!(result["connections"][0]["environment"], "available");
    assert!(!setup.home().exists());
}

#[tokio::test]
async fn connections_keep_accepting_unauthenticated_localhost_with_root_label() {
    let dir = tempfile::tempdir().unwrap();
    let setup = Setup::new(dir.path(), "http://localhost.:1/v1");
    let result = report(
        &doctor(&setup.config_path(), &setup.home(), &["--connections"]).await,
        true,
    );
    assert_eq!(result["connections"][0]["scope"], "loopback");
    assert_eq!(result["connections"][0]["environment"], "not_required");
}

#[tokio::test]
async fn connections_check_provider_header_credentials_without_contact_or_disclosure() {
    let server = start(vec![]).await;
    for kind in [
        "openai-compat",
        "openai-responses",
        "anthropic-messages",
        "gemini-generate-content",
    ] {
        let dir = tempfile::tempdir().unwrap();
        for (valid, env) in [
            (true, "HARNESS_DOCTOR_FIXTURE_KEY"),
            (false, "HARNESS_DOCTOR_INVALID_KEY"),
        ] {
            let profile = format!("kind = '{kind}'\napi_key_env = '{env}'");
            let mut setup = Setup::new(dir.path(), &server.url);
            setup.provider_extra = &profile;
            let result = report(
                &doctor(&setup.config_path(), &setup.home(), &["--connections"]).await,
                valid,
            );
            assert_eq!(result["ready"], valid);
            assert_eq!(
                result["connections"][0]["environment"],
                if valid {
                    "available"
                } else {
                    "missing_or_invalid"
                }
            );
            assert!(!result.to_string().contains("PRIVATE-FIXTURE"));
            assert!(!result.to_string().contains(env));
            assert!(!setup.home().exists());
        }
    }
    assert!(server.requests.lock().unwrap().is_empty());
}
