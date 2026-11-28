//! Typed image input through the installed CLI entry point and a scripted peer.
mod common;

use common::*;
use serde_json::{json, Value};
use soulsteads_harness::image::{base64_decode, base64_encode};
use soulsteads_harness::instructions::sha256_hex;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::process::Output;
use std::time::Duration;

async fn cli(s: &Setup<'_>, args: &[&str]) -> Output {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"));
    cmd.arg("--config")
        .arg(s.config_path())
        .arg("--home")
        .arg(s.home())
        .args(args)
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(15), cmd.output())
        .await
        .expect("CLI should finish")
        .unwrap()
}

fn lines(bytes: &[u8]) -> Vec<Value> {
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn outcome(out: &Output, exit: i32) -> Value {
    assert_eq!(
        out.status.code(),
        Some(exit),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    lines(&out.stdout).pop().unwrap()
}

fn image(dir: &Path) -> (std::path::PathBuf, Vec<u8>) {
    let p = dir.join("image.bin");
    let data = base64_decode(PNG64, 1024).unwrap();
    fs::write(&p, &data).unwrap();
    (p, data)
}

fn request(srv: &FakeServer, index: usize) -> Value {
    serde_json::from_str(&srv.requests.lock().unwrap()[index]).unwrap()
}

fn assert_wire_png(req: &Value, task: &str, png: &[u8]) {
    let expected = json!([
        {"type":"text","text":task},
        {"type":"image_url","image_url":{"url":format!("data:image/png;base64,{}", base64_encode(png))}}
    ]);
    assert!(
        req["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| { m["role"] == "user" && m["content"] == expected }),
        "{req}"
    );
}

#[tokio::test]
async fn cli_restart_reads_private_sidecar_and_refuses_missing_or_changed_history() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("first")), ok(text_body("second"))]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.provider_extra = "vision = true";
    let (p, png) = image(d.path());
    let first = cli(&s, &["run", "--image", p.to_str().unwrap(), "attach"]).await;
    let started = outcome(&first, 0);
    let sid = started["session_id"].as_str().unwrap();
    assert_wire_png(&request(&srv, 0), "attach", &png);
    let journal = s.session_path(sid);
    let hash = sha256_hex(&png);
    let dir = journal.with_extension("images");
    let sidecar = dir.join(&hash);
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&sidecar).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read(&sidecar).unwrap(), png);
    fs::remove_file(&p).unwrap();

    let next = ["run", "--session", sid, "continue"];
    outcome(&cli(&s, &next).await, 0);
    assert_wire_png(&request(&srv, 1), "attach", &png);
    assert_eq!(
        request(&srv, 1)["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"],
        "continue"
    );

    let raw = fs::read(&journal).unwrap();
    let users: Vec<_> = lines(&raw)
        .into_iter()
        .filter(|r| r["kind"] == "user_message")
        .collect();
    assert_eq!(
        users[0]["images"],
        json!([{"sha256":hash,"mime":"image/png","bytes":png.len()}])
    );
    assert!(users[1].get("images").is_none());
    assert!(!String::from_utf8_lossy(&raw).contains(PNG64));

    s.provider_extra = "";
    assert_eq!(
        outcome(&cli(&s, &next).await, 2)["code"],
        "unsupported_media"
    );
    s.provider_extra = "vision = true";
    fs::remove_file(&sidecar).unwrap();
    assert_eq!(outcome(&cli(&s, &next).await, 2)["code"], "session_invalid");
    fs::write(&sidecar, vec![0; png.len()]).unwrap();
    assert_eq!(outcome(&cli(&s, &next).await, 2)["code"], "session_invalid");
    fs::remove_file(&sidecar).unwrap();
    fs::write(&p, &png).unwrap();
    symlink(&p, &sidecar).unwrap();
    assert_eq!(outcome(&cli(&s, &next).await, 2)["code"], "session_invalid");
    assert_eq!(fs::read(&p).unwrap(), png);
    assert_eq!(fs::read(&journal).unwrap(), raw);
    assert_eq!(srv.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn cli_refuses_unsupported_or_invalid_files_before_creating_state() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.limits = "max_image_bytes = 1024\nmax_images_per_message = 1";
    let (p, mut png) = image(d.path());
    let p = p.to_str().unwrap();
    assert_eq!(
        outcome(&cli(&s, &["run", "--image", p, "attach"]).await, 2)["code"],
        "unsupported_media"
    );
    s.provider_extra = "vision = true";
    let wrong = d.path().join("text.png");
    fs::write(&wrong, b"plain text").unwrap();
    let large = d.path().join("large.png");
    png.resize(1025, 0);
    fs::write(&large, png).unwrap();
    let missing = d.path().join("missing");
    let link = d.path().join("link");
    symlink(p, &link).unwrap();
    for path in [
        wrong.as_path(),
        large.as_path(),
        missing.as_path(),
        link.as_path(),
        d.path(),
    ] {
        let out = cli(&s, &["run", "--image", path.to_str().unwrap(), "attach"]).await;
        assert_eq!(outcome(&out, 2)["code"], "invalid_image", "{path:?}");
    }
    assert_eq!(
        outcome(
            &cli(&s, &["run", "--image", p, "--image", p, "attach"]).await,
            2
        )["code"],
        "invalid_image"
    );
    assert!(!s.home().exists());
    assert!(srv.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn image_bytes_count_against_context_and_only_older_pixels_can_be_elided() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("first")), ok(text_body("second"))]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.provider_extra = "vision = true";
    let (p, mut png) = image(d.path());
    // A signature-bearing fixture of a controlled size; the peer validates the
    // exact wire bytes without attempting to render the fixture.
    png.resize(3600, 0);
    fs::write(&p, &png).unwrap();
    let attach = ["run", "--image", p.to_str().unwrap(), "attach"];
    let good = cli(&s, &attach).await;
    let attached = outcome(&good, 0);
    let sid = attached["session_id"].as_str().unwrap();
    assert_wire_png(&request(&srv, 0), "attach", &png);
    s.limits = "max_context_bytes = 4096";
    let refused = outcome(&cli(&s, &attach).await, 6);
    assert_eq!(refused["reason"], "max_context_bytes");
    assert!(
        refused["context_limit"]["latest_user_bytes"]
            .as_u64()
            .unwrap()
            > 4800
    );
    assert_eq!(srv.requests.lock().unwrap().len(), 1);

    outcome(&cli(&s, &["run", "--session", sid, "continue"]).await, 0);
    let sent = request(&srv, 1);
    assert!(sent.to_string().contains("image elided"));
    assert!(!sent.to_string().contains("data:image"));
    assert_eq!(
        fs::read(
            s.session_path(sid)
                .with_extension("images")
                .join(sha256_hex(&png))
        )
        .unwrap(),
        png
    );
}

#[tokio::test]
async fn malformed_sidecar_metadata_blocks_resume_and_automatic_compaction() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(text_body("first")),
        ok(text_body("second")),
        ok(text_body("third")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.provider_extra = "vision = true";
    let (p, png) = image(d.path());
    let path = p.to_str().unwrap();
    let big_task = "history ".repeat(700);
    let o = outcome(&cli(&s, &["run", "--image", path, &big_task]).await, 0);
    let sid = o["session_id"].as_str().unwrap();
    outcome(
        &cli(&s, &["run", "--session", sid, "--image", path, "second"]).await,
        0,
    );
    outcome(&cli(&s, &["run", "--session", sid, "third"]).await, 0);

    let journal = s.session_path(sid);
    let mut recs = lines(&fs::read(&journal).unwrap());
    let mut refs = recs.iter_mut().filter(|r| r["images"].is_array());
    assert_eq!(
        refs.next().unwrap()["images"][0]["sha256"],
        sha256_hex(&png)
    );
    let repeated = &mut refs.next().unwrap()["images"][0];
    assert_eq!(repeated["sha256"], sha256_hex(&png));
    assert_eq!(
        fs::read_dir(journal.with_extension("images"))
            .unwrap()
            .count(),
        1
    );
    // Benign fixture edits cover a conflicting repeat and a declared size
    // just above the configured bound. Both use the same small sidecar.
    repeated["bytes"] = json!(png.len() + 1);
    let modified = recs.iter().map(|r| format!("{r}\n")).collect::<String>();
    fs::write(&journal, &modified).unwrap();
    s.limits = "max_image_bytes = 1024\nauto_compact_bytes = 4096";
    let refused = outcome(&cli(&s, &["run", "--session", sid, "fourth"]).await, 2);
    assert_eq!(refused["code"], "session_invalid");
    assert!(refused["message"]
        .as_str()
        .unwrap()
        .contains("conflicting recorded sizes"));
    assert_eq!(fs::read_to_string(&journal).unwrap(), modified);
    let over_limit = modified.replace(&format!("\"bytes\":{}", png.len() + 1), "\"bytes\":1025");
    fs::write(&journal, &over_limit).unwrap();
    let refused = outcome(&cli(&s, &["context", "compact", "--session", sid]).await, 2);
    assert_eq!(refused["code"], "session_invalid");
    assert!(refused["message"]
        .as_str()
        .unwrap()
        .contains("outside limits.max_image_bytes"));
    assert_eq!(fs::read_to_string(journal).unwrap(), over_limit);
    assert_eq!(srv.requests.lock().unwrap().len(), 3);
    assert_eq!(fs::read(p).unwrap(), png);
}

#[tokio::test]
async fn cli_resume_refuses_complete_invalid_image_record_without_newline() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.provider_extra = "vision = true";
    let sid = "invalid-image-tail";
    // The different model pin blocks provider work even if resume reaches
    // the old path that repairs the tail before checking the pin.
    let journal = s.seed_with(sid, json!({"model":"recorded-model"}), &[]);
    const TAIL: &[u8] =
        br#"{"ts_ms":2,"kind":"user_message","run_id":"r0","content":"attach","images":null}"#;
    fs::OpenOptions::new()
        .append(true)
        .open(&journal)
        .unwrap()
        .write_all(TAIL)
        .unwrap();
    let before = fs::read(&journal).unwrap();

    let resumed = cli(&s, &["run", "--session", sid, "continue"]).await;
    let reported = lines(&resumed.stdout).pop().unwrap();
    let journal_unchanged = fs::read(&journal).unwrap() == before;
    let torn_sidecar = fs::read_dir(journal.parent().unwrap())
        .unwrap()
        .any(|entry| {
            let name = entry.unwrap().file_name();
            name.to_string_lossy().contains(".torn-")
        });
    let peer_requests = srv.requests.lock().unwrap().len();
    assert_eq!(
        json!({"exit":resumed.status.code(), "code":reported["code"],
               "peer_requests":peer_requests, "journal_unchanged":journal_unchanged,
               "torn_sidecar":torn_sidecar}),
        json!({"exit":3, "code":"journal_corrupt", "peer_requests":0,
               "journal_unchanged":true, "torn_sidecar":false}),
        "resume outcome: {reported}"
    );
}

#[tokio::test]
async fn inspection_and_compaction_project_image_metadata_and_verify_covered_images() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(text_body(&"Recorded answer. ".repeat(100))),
        ok(text_body("second")),
        ok(text_body("third")),
        ok(text_body("Continuity summary.")),
        ok(text_body("after compaction")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.provider_extra = "vision = true";
    s.tools = &["session_search", "session_read"];
    let (p, png) = image(d.path());
    let path = p.to_str().unwrap();
    let task = "initial attachment";
    let o = outcome(&cli(&s, &["run", "--image", path, task]).await, 0);
    let sid = o["session_id"].as_str().unwrap();
    for task in ["second", "third"] {
        outcome(&cli(&s, &["run", "--session", sid, task]).await, 0);
    }
    let hash = sha256_hex(&png);
    let view = outcome(&cli(&s, &["show", sid]).await, 0);
    assert_eq!(view["images"][0]["sha256"], hash);
    let evidence = outcome(
        &cli(
            &s,
            &[
                "evidence",
                sid,
                "session_search",
                r#"{"query":"initial attachment","max_results":1,"max_bytes":128}"#,
            ],
        )
        .await,
        0,
    );
    let result = &evidence["results"][0];
    assert_eq!(result["content"], task);
    assert_eq!(result["total_content_bytes"], task.len());
    let label = result["image_attachments"][0].as_str().unwrap();
    assert!(label.contains(&hash) && label.contains("pixels are not part of this text"));
    let args = json!({"source":result["source"],"offset":0,"max_bytes":128}).to_string();
    let read = outcome(&cli(&s, &["evidence", sid, "session_read", &args]).await, 0);
    assert_eq!(read["result"]["content"], task);
    assert_eq!(read["result"]["image_attachments"][0], label);
    let compact = outcome(&cli(&s, &["context", "compact", "--session", sid]).await, 0);
    assert_eq!(compact["kind"], "semantic_summary_completed");
    let summary_req = request(&srv, 3);
    let summary_input = summary_req["messages"][1]["content"].as_str().unwrap();
    assert!(summary_input.contains(label));
    assert!(!summary_input.contains(PNG64));
    assert!(summary_req.get("tools").is_none());

    outcome(
        &cli(
            &s,
            &["run", "--session", sid, "--image", path, "new attachment"],
        )
        .await,
        0,
    );
    let worker_req = request(&srv, 4);
    assert_wire_png(&worker_req, "new attachment", &png);
    assert!(worker_req.to_string().contains(label));
    let journal = s.session_path(sid);
    let raw = fs::read(&journal).unwrap();
    let used = lines(&raw)
        .into_iter()
        .find(|r| r["kind"] == "compaction_used")
        .unwrap();
    assert!(!used.to_string().contains(PNG64));
    let images = used["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["images"].is_array())
        .unwrap();
    assert_eq!(
        images["images"][0],
        json!({"sha256":hash,"mime":"image/png","bytes":png.len()})
    );
    fs::remove_file(journal.with_extension("images").join(hash)).unwrap();
    assert_eq!(
        outcome(&cli(&s, &["run", "--session", sid, "again"]).await, 2)["code"],
        "session_invalid"
    );
    assert_eq!(srv.requests.lock().unwrap().len(), 5);
    assert_eq!(fs::read(journal).unwrap(), raw);
}

#[tokio::test]
async fn serialized_image_ceiling_refuses_new_excess_and_elides_older_images() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![ok(text_body("first")), ok(text_body("second"))]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.provider_extra = "vision = true";
    s.limits = "max_image_bytes = 9437184";
    let (p, _) = image(d.path());
    fs::OpenOptions::new()
        .write(true)
        .open(&p)
        .unwrap()
        .set_len(9 * 1024 * 1024)
        .unwrap();
    let path = p.to_str().unwrap();
    // Exactly 24 MiB of base64 across two parts. Framing takes it over.
    let result = outcome(
        &cli(&s, &["run", "--image", path, "--image", path, "attach"]).await,
        2,
    );
    assert_eq!(result["code"], "invalid_image");
    assert!(result["message"]
        .as_str()
        .unwrap()
        .contains("provider request limit"));
    assert!(!s.home().exists());
    assert!(srv.requests.lock().unwrap().is_empty());

    let first = outcome(&cli(&s, &["run", "--image", path, "first"]).await, 0);
    let sid = first["session_id"].as_str().unwrap();
    outcome(
        &cli(&s, &["run", "--session", sid, "--image", path, "second"]).await,
        0,
    );
    let requests = srv.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(!requests[0].contains("image elided"));
    assert!(requests[1].contains("image elided"));
    assert_eq!(requests[1].matches("data:image/png;base64,").count(), 1);
}

#[tokio::test]
async fn an_image_rejected_by_the_provider_has_one_request_and_a_typed_error() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![Step {
        status: 400,
        delay_ms: 0,
        body: "image input unsupported".into(),
    }])
    .await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.provider_extra = "vision = true\nstream = true";
    let (p, png) = image(d.path());
    let result = outcome(
        &cli(&s, &["run", "--image", p.to_str().unwrap(), "attach"]).await,
        3,
    );
    assert_eq!(result["provider_failure"]["http_status"], 400);
    assert_eq!(result["provider_failure"]["request_ordinal"], 1);
    assert_eq!(srv.requests.lock().unwrap().len(), 1);
    let sent = request(&srv, 0);
    assert_eq!(sent["stream"], true);
    assert_wire_png(&sent, "attach", &png);
}

#[tokio::test]
async fn checker_receives_attachment_metadata_even_when_task_text_is_truncated() {
    let d = tempfile::tempdir().unwrap();
    let srv = start(vec![
        ok(text_body("Worker proposes completion.")),
        ok(text_body(r#"{"decision":"complete","reason":"fixture","evidence":[{"ref":"final_message","claim":"fixture"}]}"#)),
    ]).await;
    let mut s = Setup::new(d.path(), &srv.url);
    s.provider_extra = "vision = true";
    s.extra_toml = "[hooks.before_stop]\nenabled = true\nprompt = 'Check the task.'\n";
    let (p, png) = image(d.path());
    let task = "check the input ".repeat(1024);
    let result = cli(&s, &["run", "--image", p.to_str().unwrap(), &task]).await;
    outcome(&result, 0);
    assert_wire_png(&request(&srv, 0), &task, &png);
    let checker = request(&srv, 1);
    let text = checker["messages"][1]["content"].as_str().unwrap();
    assert!(text.contains(&sha256_hex(&png)));
    assert!(text.contains("pixels are not part of this text"));
    assert!(!text.contains(PNG64));
}
