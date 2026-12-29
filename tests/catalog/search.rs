use super::*;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn literal_search_shows_only_matching_project_ids_unless_snippets_are_requested() {
    let root = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(text_body("The code is [A.É] for team Alpha.")),
        ok(text_body("The code is [A.É] for team Beta.")),
    ])
    .await;
    let mut s = Setup::new(root.path(), &server.url);
    s.tools = &[];
    let alpha = s.workspace().join("alpha");
    let beta = s.workspace().join("beta");
    for path in [&alpha, &beta] {
        fs::create_dir_all(path).unwrap();
    }
    let one = start_session(&s, &alpha, "Private question for Alpha").await;
    let two = start_session(&s, &beta, "Beta only").await;
    let original = fs::read(s.session_path(&one)).unwrap();
    let path = alpha.to_str().unwrap();
    let matches = value(cli(&s, &["sessions", "search", "[a.é]", "--workspace", path]).await);
    assert_eq!(matches["limited"], false);
    assert_eq!(matches["matches"].as_array().unwrap().len(), 1);
    assert_eq!(matches["matches"][0]["session_id"], one);
    assert_eq!(matches["matches"][0]["source"], "assistant");
    assert!(matches["matches"][0]["record"].is_number());
    for hidden in [&two, "Beta", "Alpha", path, "question", "[A.É]", "snippet"] {
        assert!(!matches.to_string().contains(hidden));
    }
    let wrong = value(cli(&s, &["sessions", "search", "[A.*]", "--all-projects"]).await);
    assert_eq!(wrong["matches"], serde_json::json!([]));
    let all = value(
        cli(
            &s,
            &[
                "sessions",
                "search",
                "[a.é]",
                "--all-projects",
                "--snippets",
            ],
        )
        .await,
    );
    assert_eq!(all["matches"].as_array().unwrap().len(), 2);
    assert!(all.to_string().contains("team Alpha") && all.to_string().contains("team Beta"));
    let limited = value(
        cli(
            &s,
            &[
                "sessions",
                "search",
                "[a.é]",
                "--all-projects",
                "--limit",
                "1",
            ],
        )
        .await,
    );
    assert_eq!(limited["limited"], true);
    assert_eq!(limited["matches"].as_array().unwrap().len(), 1);
    value(
        cli(
            &s,
            &[
                "sessions",
                "rename",
                &one,
                "Saved reference",
                "--workspace",
                path,
            ],
        )
        .await,
    );
    let title = value(
        cli(
            &s,
            &["sessions", "search", "reference", "--workspace", path],
        )
        .await,
    );
    assert_eq!(title["matches"][0]["source"], "title");
    assert!(title["matches"][0].get("record").is_none());
    value(cli(&s, &["sessions", "archive", &one, "--workspace", path]).await);
    let active = value(cli(&s, &["sessions", "search", "Alpha", "--workspace", path]).await);
    assert_eq!(active["matches"], serde_json::json!([]));
    let hidden = value(
        cli(
            &s,
            &[
                "sessions",
                "search",
                "question",
                "--workspace",
                path,
                "--archived",
            ],
        )
        .await,
    );
    assert_eq!(hidden["matches"][0]["source"], "user");
    assert_eq!(hidden["matches"][0]["session_id"], one);
    assert_eq!(fs::read(s.session_path(&one)).unwrap(), original);
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn search_ignores_tool_records_and_unsafe_snapshots_and_sanitizes_snippets() {
    let root = tempfile::tempdir().unwrap();
    let server = start(vec![
        ok(calls_body(&[(
            "r",
            "read_file",
            r#"{"path":"private-argument.txt"}"#,
        )])),
        ok(text_body(&format!(
            "{}🔵release\x1b[123m\u{202e}{}",
            "Ω".repeat(160),
            "ζ".repeat(150)
        ))),
    ])
    .await;
    let s = Setup::new(root.path(), &server.url);
    fs::write(
        s.workspace().join("private-argument.txt"),
        "only-in-tool-results",
    )
    .unwrap();
    let id = start_session(&s, &s.workspace(), "Read the note").await;
    let path = s.session_path(&id);
    let original = fs::read(&path).unwrap();
    let args = ["sessions", "search", "release", "--snippets"];
    let matches = value(cli(&s, &args).await);
    let snippet = matches["matches"][0]["snippet"].as_str().unwrap();
    assert!(snippet.contains("🔵release"), "{snippet}");
    assert!(snippet.starts_with('…') && snippet.ends_with('…'));
    assert!(!snippet.contains(['\x1b', '\u{202e}']));
    assert!(snippet.len() <= 160);
    for private in [
        "private-argument",
        "only-in-tool-results",
        "Be brief.",
        "read_file",
    ] {
        assert_eq!(
            value(cli(&s, &["sessions", "search", private]).await)["matches"],
            serde_json::json!([])
        );
    }
    let store = SessionStore::new(&s.home(), s.agent);
    let held = store.lock(&id).unwrap();
    let busy = value(cli(&s, &args).await);
    assert_eq!(busy["matches"], serde_json::json!([]));
    assert_eq!(busy["limited"], true);
    drop(held);
    let other = root.path().join("hard-link");
    fs::hard_link(&path, &other).unwrap();
    let linked = value(cli(&s, &args).await);
    assert_eq!(linked["matches"], serde_json::json!([]));
    assert_eq!(linked["limited"], true);
    fs::remove_file(other).unwrap();
    assert_eq!(fs::read(&path).unwrap(), original);
    let mut torn = original;
    torn.extend(b"{\"interrupted");
    fs::write(&path, &torn).unwrap();
    let hidden = value(cli(&s, &args).await);
    assert_eq!(hidden["matches"], serde_json::json!([]));
    assert_eq!(hidden["limited"], true);
    assert_eq!(fs::read(path).unwrap(), torn);
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn search_accepts_bounded_stdin_without_echoing_it_or_starting_the_provider() {
    let root = tempfile::tempdir().unwrap();
    let server = start(vec![ok(text_body("Passwordless local search"))]).await;
    let s = Setup::new(root.path(), &server.url);
    let id = start_session(&s, &s.workspace(), "Ordinary chat").await;
    let stdin = async |line: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .arg("--config")
            .arg(s.config_path())
            .arg("--home")
            .arg(s.home())
            .args(["sessions", "search", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(line.as_bytes())
            .await
            .unwrap();
        child.wait_with_output().await.unwrap()
    };
    let result = value(stdin("Passwordless\r\n").await);
    assert_eq!(result["matches"][0]["session_id"], id);
    assert!(!result.to_string().contains("Passwordless"));
    for bad in ["", "  ", "PrivateQuery\ttext", &"PrivateQuery".repeat(32)] {
        let out = stdin(bad).await;
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("PrivateQuery"));
        assert!(!String::from_utf8_lossy(&out.stdout).contains("PrivateQuery"));
    }
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}
