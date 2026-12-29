use super::*;
use serde_json::{json, Value};

const ASK: &str = r#"{"question":"Which layout?","choices":["Compact","Detailed"]}"#;

fn tool_reply(request: &str, call: &str) -> String {
    let request: Value = serde_json::from_str(request).unwrap();
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["role"] == "tool" && row["tool_call_id"] == call)
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .into()
}

#[tokio::test(flavor = "multi_thread")]
async fn number_reaches_only_the_model_and_a_write_still_requires_permission() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(calls_body(&[
            ("q", "ask_operator", ASK),
            (
                "edit",
                "write_file",
                r#"{"path":"choice.txt","content":"never"}"#,
            ),
        ])),
        ok(text_body("Choice received and edit declined.")),
    ])
    .await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.tools = &["ask_operator", "write_file"];
    setup.grants_extra = "approval = { write_file = 'ask' }";
    let pty = open_pty();
    let child = spawn_terminal(&pty, &setup.config_path(), &setup.home(), true, true, true);
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.type_bytes(b"Request a choice\r");
    assert!(pty.wait_for_rendered("Choose 1-2, then Enter.", 10));
    let question = pty.rendered_text();
    for label in [
        "Agent question",
        "Which layout?",
        "1. Compact",
        "2. Detailed",
        "Esc skip",
    ] {
        assert!(question.contains(label), "{question}");
    }
    pty.type_bytes(b"\x1b[200~1\x1b[201~2\r");
    assert!(pty.wait_for_rendered("Approval required", 10));
    assert!(pty.wait_for_rendered("choice.txt", 5));
    assert!(!setup.workspace().join("choice.txt").exists());
    // A longer string that starts with yes must never grant approval.
    pty.type_bytes(b"yes!\r");
    assert!(pty.wait_for_rendered("Choice received and edit declined.", 10));
    assert!(!pty.rendered_text().contains("Which layout?"));
    assert!(!setup.workspace().join("choice.txt").exists());
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 5).0, Some(0));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let choice: Value = serde_json::from_str(&tool_reply(&requests[1], "q")).unwrap();
    assert_eq!(choice, json!({"choice":2}));
}

#[tokio::test(flavor = "multi_thread")]
async fn narrow_question_waits_for_full_review_and_decline_does_not_choose() {
    const LONG: &str = r#"{"question":"Which layout should we use to display the latest project activity?","choices":["Compact with project name and last completed activity","Detailed with project name and all completed activities"]}"#;
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(calls_body(&[("q", "ask_operator", LONG)])),
        ok(calls_body(&[("skip", "ask_operator", LONG)])),
        ok(calls_body(&[("third", "ask_operator", LONG)])),
        ok(text_body("Explicit choices only.")),
    ])
    .await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.tools = &["ask_operator"];
    let pty = open_pty();
    let child = spawn_terminal(&pty, &setup.config_path(), &setup.home(), true, true, true);
    assert!(pty.wait_for_rendered("Compose", 5));
    pty.resize(42, 14);
    assert!(pty.wait_for_rendered("Ctrl-F find", 5));
    pty.type_bytes(b"Ask for a layout\r");
    assert!(pty.wait_for_rendered("PgDn to review choices.", 10));
    pty.type_bytes(b"2\x1b[6~");
    assert!(pty.wait_for_rendered("Choose 1-2, then Enter.", 5));
    // The pre-review 2 cannot be combined with an answer from this page.
    pty.type_bytes(b"12\r");
    wait_for_provider_calls(&server, 2);
    assert!(pty.wait_for_rendered("PgDn to review choices.", 5));
    pty.type_bytes(b"\x1b");
    wait_for_provider_calls(&server, 3);
    assert!(pty.wait_for_rendered("PgDn to review choices.", 5));
    pty.resize(108, 30);
    assert!(pty.wait_for_rendered("Choose 1-2, then Enter.", 5));
    pty.type_bytes(b"1\r");
    assert!(pty.wait_for_rendered("Explicit choices only.", 8));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 5).0, Some(0));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for (index, call) in [(1, "q"), (2, "skip")] {
        assert!(tool_reply(&requests[index], call).contains("without an answer"));
    }
    assert_eq!(tool_reply(&requests[3], "third"), r#"{"choice":1}"#);
}

#[tokio::test(flavor = "multi_thread")]
async fn dropped_question_and_approval_waits_release_the_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(calls_body(&[("q", "ask_operator", ASK)])),
        ok(calls_body(&[(
            "edit",
            "write_file",
            r#"{"path":"no.txt","content":"never"}"#,
        )])),
        ok(text_body("Recovered terminal.")),
    ])
    .await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.tools = &["ask_operator", "write_file"];
    setup.grants_extra = "approval = { write_file = 'ask' }";
    setup.limits = "deadline_secs = 3";
    let pty = open_pty();
    let child = spawn_terminal(&pty, &setup.config_path(), &setup.home(), true, true, true);
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.type_bytes(b"First turn\r");
    assert!(pty.wait_for_rendered("Choose 1-2, then Enter.", 5));
    pty.type_bytes(b"2");
    assert!(pty.wait_for_rendered("Compose", 8));
    pty.type_bytes(b"Second turn\r");
    assert!(pty.wait_for_rendered("Approval required", 5));
    pty.type_bytes(b"yes");
    assert!(pty.wait_for_rendered("Compose", 8));
    pty.type_bytes(b"Third turn\r");
    assert!(pty.wait_for_rendered("Recovered terminal.", 8));
    assert!(!setup.workspace().join("no.txt").exists());
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 5).0, Some(0));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(!requests[1].contains(r#"\"choice\":2"#));
    assert!(!requests[2].contains("yesThird"));
}

#[tokio::test(flavor = "multi_thread")]
async fn no_terminal_question_without_an_interactive_grant_and_separate_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let server = start((0..3).map(|_| ok(text_body("Questions absent."))).collect()).await;
    for mode in ["denied", "overlap", "missing"] {
        let mut setup = Setup::new(dir.path(), &server.url);
        setup.tools = &["ask_operator"];
        if mode == "denied" {
            setup.grants_extra = "approval = { ask_operator = 'deny' }";
        } else if mode == "missing" {
            setup.tools = &[];
        }
        let home = if mode == "overlap" {
            setup.workspace().join(".private")
        } else {
            setup.home()
        };
        let pty = open_pty();
        let child = spawn_terminal(&pty, &setup.config_path(), &home, true, true, true);
        assert!(pty.wait_for_rendered("Compose", 5));
        pty.type_bytes(b"Check visible tools\r");
        assert!(
            pty.wait_for_rendered("Questions absent.", 5),
            "{mode} {}",
            pty.rendered_text()
        );
        pty.type_bytes(b"/exit\r");
        assert_eq!(finish(child, 5).0, Some(0));
    }
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for request in requests.iter() {
        let body: Value = serde_json::from_str(request).unwrap();
        assert!(body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|tool| tool["function"]["name"] != "ask_operator"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupting_a_question_never_reuses_the_choice_or_discards_the_draft() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(vec![
        Step {
            delay_ms: 900,
            ..ok(calls_body(&[("first", "ask_operator", ASK)]))
        },
        ok(calls_body(&[("second", "ask_operator", ASK)])),
        ok(text_body("Fresh reply.")),
    ])
    .await;
    let mut setup = Setup::new(dir.path(), &server.url);
    setup.tools = &["ask_operator"];
    let pty = open_pty();
    let child = spawn_terminal(&pty, &setup.config_path(), &setup.home(), true, true, true);
    assert!(pty.wait_for_rendered("Compose", 10));
    pty.type_bytes(b"First request\r");
    wait_for_provider_calls(&server, 1);
    pty.type_bytes(b"New independent request");
    assert!(pty.wait_for_rendered("New independent request", 5));
    assert!(pty.wait_for_rendered("Choose 1-2, then Enter.", 5));
    pty.type_bytes(b"2\x03");
    assert!(pty.wait_for_rendered("New independent request", 5));
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    pty.type_bytes(b"\r");
    assert!(pty.wait_for_rendered("Choose 1-2, then Enter.", 5));
    pty.type_bytes(b"1\r");
    assert!(pty.wait_for_rendered("Fresh reply.", 5));
    pty.type_bytes(b"/exit\r");
    assert_eq!(finish(child, 5).0, Some(0));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[1].contains("New independent request"));
    assert!(!requests[1].contains(r#"\"choice\":2"#));
    assert_eq!(tool_reply(&requests[2], "second"), r#"{"choice":1}"#);
}
