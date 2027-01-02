use serde_json::{json, Value};
use std::{
    io::Write,
    process::{Command, Stdio},
};

fn example() -> Value {
    serde_json::from_str(include_str!("../examples/backend-shadow.json")).unwrap()
}

fn invoke(input: &str, port: Option<u16>) -> std::process::Output {
    let home = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
    command.arg("--home").arg(home.path()).arg("backend-shadow");
    if let Some(port) = port {
        command.args(["--vela-port", &port.to_string()]);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(home.path().read_dir().unwrap().next().is_none());
    result
}

fn decide(input: &Value, port: Option<u16>) -> Value {
    let out = invoke(&input.to_string(), port);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn privacy_budget_and_manual_selection_never_bypass_one_another() {
    let mut q = example();
    let output = decide(&q, None);
    assert_eq!(output["recommendation"]["id"], "local-fast");
    assert_eq!(output["excluded"][0]["reason"], "privacy");
    q["manual"] = json!("remote");
    assert_eq!(decide(&q, None)["reason"], "manual_blocked");
    q["allow_cloud"] = json!(true);
    assert_eq!(decide(&q, None)["recommendation"]["id"], "remote");
    q["budget_micros"] = json!(100);
    assert!(decide(&q, None)["recommendation"].is_null());
    q["manual"] = Value::Null;
    q["profiles"][0]["available"] = json!(false);
    assert_eq!(decide(&q, None)["reason"], "no_eligible_profile");
}

#[test]
fn pinned_revision_cannot_move_or_switch_on_lost_eligibility() {
    let mut q = example();
    q["pin"] = json!({"id":"local-review","revision":"r2"});
    assert_eq!(decide(&q, None)["reason"], "pinned");
    q["manual"] = json!("local-fast");
    assert!(decide(&q, None)["recommendation"].is_null());
    q["manual"] = Value::Null;
    q["profiles"][1]["revision"] = json!("r4");
    assert_eq!(decide(&q, None)["reason"], "pin_blocked");
    q["pin"] = Value::Null;
    q["complexity"] = json!("difficult");
    assert_eq!(decide(&q, Some(1024))["reason"], "only_eligible");
    q["required"] = json!(["browser"]);
    assert_eq!(decide(&q, None)["reason"], "no_eligible_profile");
}

#[test]
fn malformed_profiles_do_not_echo_input() {
    let mut q = example();
    q["profiles"][1]["id"] = json!("local-fast");
    assert!(!invoke(&q.to_string(), None).status.success());
    let mut q = example();
    q["prompt"] = json!("sensitive");
    let out = invoke(&q.to_string(), None);
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("sensitive"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_choice_uses_anonymous_eligible_profiles_and_can_abstain() {
    use axum::{routing::get, Router};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let ready = json!({"deployments":[{"id":"primary","model":"primary","family":"vela2","ready":true,
        "artifact":"/models/vela-0.3b","question_types":["choice"]}]});
    fn reply(v: Value) -> impl axum::response::IntoResponse {
        ([("content-type", "application/json")], v.to_string())
    }
    let app=Router::new().route("/api/v1/diagnostics/models/systemone",
        get(move||async move{reply(ready)}).post(|content:String|async move{
            let body:Value=serde_json::from_str(&content).unwrap();
            assert!(!content.contains("local-review") && !content.contains("remote"));
            assert_eq!(body["request"]["questions"]["task"]["criteria"].as_object().unwrap().len(),2);
            let confidence=if content.contains("diagnose"){0.9}else{0.3};
            reply(json!({"model":"primary","answers":{"task":{"type":"choice","choice":"p1",
                "probabilities":{"p0":0.1,"p1":0.9},"confidence":confidence,"abstain_probability":0.0}}}))
        }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut q = example();
    assert_eq!(
        decide(&q, Some(port))["recommendation"]["id"],
        "local-review"
    );
    q["stage"] = json!("review");
    assert_eq!(decide(&q, Some(port))["reason"], "abstained");
    server.abort();
    let _ = server.await;
    assert_eq!(decide(&q, Some(port))["reason"], "decision_unavailable");
}
