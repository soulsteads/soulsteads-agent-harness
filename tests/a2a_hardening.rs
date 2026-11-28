//! A2A hardening tests (M5 review fixes): token grammar, admission before any
//! state is created, Host validation, ListTasks status filter.
mod common;
use common::*;
use serde_json::{json, Value};
use soulsteads_harness::a2a::{self, A2aServer};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

static N: AtomicUsize = AtomicUsize::new(0);

fn unique_var() -> String {
    format!(
        "A2A_HARD_TOKEN_{}_{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    )
}

fn a2a_toml(var: &str, extra: &str) -> String {
    format!("\n[a2a]\nenabled = true\nbind = \"127.0.0.1:0\"\ntoken_env = \"{var}\"\n{extra}\n")
}

const GOOD_TOKEN: &str = "Zq7-hardening-token-0123456789-ABCDEF";

struct T {
    srv: A2aServer,
    base: String,
    token: String,
    http: reqwest::Client,
}

async fn start_with_token(s: &mut Setup<'_>, token: &str, extra: &str) -> Result<T, String> {
    let var = unique_var();
    std::env::set_var(&var, token);
    s.extra_toml = Box::leak(a2a_toml(&var, extra).into_boxed_str());
    match a2a::start(s.loaded(), s.home()).await {
        Ok(srv) => Ok(T {
            base: format!("http://{}", srv.local_addr()),
            srv,
            token: token.to_string(),
            http: reqwest::Client::new(),
        }),
        Err(e) => Err(e.to_json().to_string()),
    }
}

async fn start_with(s: &mut Setup<'_>, extra: &str) -> T {
    start_with_token(s, GOOD_TOKEN, extra).await.unwrap()
}

fn user_msg(text: &str) -> Value {
    json!({"messageId": uuid::Uuid::new_v4().to_string(), "role": "ROLE_USER", "parts": [{"text": text}]})
}

impl T {
    async fn post(&self, token: &str, body: Value) -> (u16, Value) {
        let resp = self
            .http
            .post(format!("{}/a2a", self.base))
            .header("content-type", "application/json")
            .header("a2a-version", "1.0")
            .header("authorization", format!("Bearer {token}"))
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let st = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (
            st,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }
    async fn rpc(&self, method: &str, params: Value) -> (u16, Value) {
        self.post(
            &self.token,
            json!({"jsonrpc":"2.0","id":7,"method":method,"params":params}),
        )
        .await
    }
}

/// Every file and directory under `root` with its mode and size (sorted), so
/// "byte-for-byte unchanged" is a listing comparison.
fn listing(root: &Path) -> Vec<String> {
    use std::os::unix::fs::MetadataExt;
    let mut out = vec![];
    fn walk(p: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(p) else { return };
        for e in rd.flatten() {
            let md = std::fs::symlink_metadata(e.path()).unwrap();
            out.push(format!(
                "{} {:o} {}",
                e.path().display(),
                md.mode(),
                md.len()
            ));
            if md.is_dir() {
                walk(&e.path(), out);
            }
        }
    }
    walk(root, &mut out);
    out.sort();
    out
}

#[tokio::test]
async fn token_grammar_is_enforced_at_start_and_a_valid_token_authenticates() {
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![ok(text_body("hi"))]).await;
    let long_ctl = format!("{GOOD_TOKEN}\u{7}x");
    let bad: Vec<(&str, String)> = vec![
        ("empty", String::new()),
        ("trailing newline", format!("{GOOD_TOKEN}\n")),
        ("trailing space", format!("{GOOD_TOKEN} ")),
        ("leading space", format!(" {GOOD_TOKEN}")),
        (
            "internal space",
            "Zq7-hardening token-0123456789-ABCDEF".to_string(),
        ),
        (
            "internal tab",
            "Zq7-hardening\ttoken-0123456789-ABCDEF".to_string(),
        ),
        ("control char", long_ctl),
        (
            "non-ascii",
            "Zq7-hardening-t\u{f6}ken-0123456789-ABCDEF".to_string(),
        ),
        ("too short", "a".repeat(31)),
    ];
    for (what, tok) in bad {
        let mut s = Setup::new(d.path(), &fake.url);
        match start_with_token(&mut s, &tok, "").await {
            Ok(t) => {
                t.srv.shutdown().await;
                panic!("{what}: start must refuse this token");
            }
            Err(e) => {
                let v: Value = serde_json::from_str(&e).unwrap();
                assert_eq!(v["code"], "a2a_token_invalid", "{what}: {e}");
                assert!(
                    !e.contains(&tok) || tok.is_empty(),
                    "{what}: error echoes the token"
                );
            }
        }
    }
    // exactly the minimum length (32) of visible ASCII is accepted and works
    let mut s = Setup::new(d.path(), &fake.url);
    let exact = "k".repeat(32);
    let t = start_with_token(&mut s, &exact, "").await.unwrap();
    let (st, b) = t
        .rpc(
            "SendMessage",
            json!({"message": user_msg("hi"), "configuration": {"returnImmediately": true}}),
        )
        .await;
    assert_eq!(st, 200, "{b}");
    assert!(b["result"]["task"]["id"].is_string(), "{b}");
    // a token with surrounding whitespace is a different (wrong) token
    let (st, _) = t
        .post(
            &format!(" {exact}"),
            json!({"jsonrpc":"2.0","id":1,"method":"ListTasks","params":{}}),
        )
        .await;
    assert_eq!(st, 401);
    t.srv.shutdown().await;
}

fn send_params(text: &str) -> Value {
    json!({"message": user_msg(text), "configuration": {"returnImmediately": true}})
}

/// A run that cannot even start (the configured MCP server does not exist)
/// must not leave a session, marker, directory or journal behind.
#[tokio::test]
async fn a_failed_admission_leaves_the_state_directory_untouched() {
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![ok(text_body("never"))]).await;
    let mut s = Setup::new(d.path(), &fake.url);
    let t = start_with(
        &mut s,
        "\n[[mcp_servers]]\nname=\"gone\"\ntransport=\"stdio\"\ncommand=\"/nonexistent/mcp-server\"\n",
    )
    .await;
    let before = listing(&s.home());
    let (st, b) = t.rpc("SendMessage", send_params("hello")).await;
    assert_eq!(st, 200, "{b}");
    assert!(b["error"].is_object(), "the run must be refused: {b}");
    assert!(fake.requests.lock().unwrap().is_empty());
    assert_eq!(
        listing(&s.home()),
        before,
        "failed admission left state behind"
    );
    assert!(!s.home().join("agents").exists());
    t.srv.shutdown().await;
}

fn slow(body: String, ms: u64) -> Step {
    Step {
        delay_ms: ms,
        status: 200,
        body,
    }
}

/// Invalid and over-limit authenticated requests leave the state directory
/// byte-for-byte unchanged (listing of paths, modes and sizes before/after).
#[tokio::test]
async fn invalid_and_over_limit_requests_leave_the_state_directory_unchanged() {
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![slow(text_body("slow one"), 2500)]).await;
    let mut s = Setup::new(d.path(), &fake.url);
    let t = start_with(&mut s, "max_concurrent_tasks = 1\nmax_message_bytes = 64").await;
    let (st, b) = t
        .rpc("SendMessage", send_params("occupy the only slot"))
        .await;
    assert_eq!(st, 200, "{b}");
    assert!(b["result"]["task"]["id"].is_string(), "{b}");
    let before = listing(&s.home());
    assert!(!before.is_empty());
    // over the concurrency limit
    let (st, b) = t.rpc("SendMessage", send_params("second")).await;
    assert_eq!(st, 429, "{b}");
    // invalid: missing message, unsupported part, unknown context, too long
    let cases = [
        json!({}),
        json!({"message": {"messageId":"m","role":"ROLE_USER","parts":[{"url":"http://x"}]}}),
        json!({"message": {"messageId":"m","role":"ROLE_USER","contextId":"00000000-dead-beef-0000-000000000000","parts":[{"text":"x"}]}}),
        json!({"message": user_msg(&"z".repeat(100))}),
    ];
    for p in cases {
        let (_, b) = t.rpc("SendMessage", p).await;
        assert!(b["error"].is_object(), "{b}");
    }
    assert_eq!(listing(&s.home()), before, "refused requests changed state");
    t.srv.shutdown().await;
}

/// DNS-rebinding defence in depth: a request whose Host is not a loopback
/// name/address consistent with the bound listener is refused before any work,
/// on the card route and the RPC route; cross-origin stays non-permissive.
#[tokio::test]
async fn requests_with_a_foreign_host_header_are_refused_before_any_work() {
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![ok(text_body("never"))]).await;
    let mut s = Setup::new(d.path(), &fake.url);
    let t = start_with(&mut s, "").await;
    let port = t.base.rsplit(':').next().unwrap().to_string();
    let body = json!({"jsonrpc":"2.0","id":1,"method":"SendMessage","params":send_params("x")})
        .to_string();
    let wrong = [
        "evil.example.com".to_string(),
        format!("evil.example.com:{port}"),
        format!("127.0.0.1.evil.example:{port}"),
        format!("127.0.0.1:{}", port.parse::<u16>().unwrap().wrapping_add(1)),
        format!("[::1]:{port}"),
        "0.0.0.0".to_string(),
        String::new(),
    ];
    for h in &wrong {
        let r = t
            .http
            .get(format!("{}/.well-known/agent-card.json", t.base))
            .header("host", h)
            .send()
            .await
            .unwrap();
        assert!(
            r.status() == 400 || r.status() == 421,
            "card Host {h:?}: {}",
            r.status()
        );
        let r = t
            .http
            .post(format!("{}/a2a", t.base))
            .header("host", h)
            .header("a2a-version", "1.0")
            .header("authorization", format!("Bearer {}", t.token))
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert!(
            r.status() == 400 || r.status() == 421,
            "rpc Host {h:?}: {}",
            r.status()
        );
        let text = r.text().await.unwrap();
        assert!(!text.contains(&t.token));
    }
    assert!(fake.requests.lock().unwrap().is_empty(), "no engine work");
    assert!(!s.home().join("agents").exists(), "no state");
    // the legitimate forms are accepted
    for h in [format!("127.0.0.1:{port}"), format!("localhost:{port}")] {
        let r = t
            .http
            .get(format!("{}/.well-known/agent-card.json", t.base))
            .header("host", &h)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "Host {h}");
        assert!(r.headers().get("access-control-allow-origin").is_none());
    }
    // cross-origin stays non-permissive: no CORS headers on a preflight
    let r = t
        .http
        .request(reqwest::Method::OPTIONS, format!("{}/a2a", t.base))
        .header("origin", "http://evil.example")
        .header("access-control-request-method", "POST")
        .send()
        .await
        .unwrap();
    assert!(!r.status().is_success());
    assert!(r
        .headers()
        .keys()
        .all(|k| !k.as_str().starts_with("access-control-")));
    t.srv.shutdown().await;
}

/// Every state name the spec defines is a valid ListTasks filter (the server
/// never reaches most of them, so the result is empty); only unknown names
/// are invalid params.
#[tokio::test]
async fn list_tasks_accepts_every_spec_state_name_and_rejects_unknown_ones() {
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![ok(text_body("done"))]).await;
    let mut s = Setup::new(d.path(), &fake.url);
    let t = start_with(&mut s, "").await;
    let (_, b) = t
        .rpc("SendMessage", json!({"message": user_msg("x")}))
        .await;
    assert_eq!(
        b["result"]["task"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    for state in [
        "TASK_STATE_SUBMITTED",
        "TASK_STATE_WORKING",
        "TASK_STATE_FAILED",
        "TASK_STATE_CANCELED",
        "TASK_STATE_INPUT_REQUIRED",
        "TASK_STATE_REJECTED",
        "TASK_STATE_AUTH_REQUIRED",
    ] {
        let (_, b) = t.rpc("ListTasks", json!({"status": state})).await;
        assert_eq!(b["result"]["totalSize"], 0, "{state}: {b}");
        assert_eq!(b["result"]["tasks"], json!([]), "{state}: {b}");
    }
    let (_, b) = t
        .rpc("ListTasks", json!({"status": "TASK_STATE_COMPLETED"}))
        .await;
    assert_eq!(b["result"]["totalSize"], 1, "{b}");
    let (_, b) = t
        .rpc("ListTasks", json!({"status": "TASK_STATE_BOGUS"}))
        .await;
    assert_eq!(b["error"]["code"], -32602, "{b}");
    t.srv.shutdown().await;
}

/// Contexts are bounded: `max_contexts` fresh contexts, then a protocol error;
/// the bound survives a restart (markers are counted at start).
#[tokio::test]
async fn contexts_are_bounded_and_the_bound_survives_restart() {
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![
        ok(text_body("a")),
        ok(text_body("b")),
        ok(text_body("again")),
        ok(text_body("never")),
    ])
    .await;
    let mut s = Setup::new(d.path(), &fake.url);
    let t = start_with(&mut s, "max_contexts = 2").await;
    let mut ctxs = vec![];
    for i in 0..2 {
        let (_, b) = t
            .rpc(
                "SendMessage",
                json!({"message": user_msg(&format!("m{i}"))}),
            )
            .await;
        ctxs.push(
            b["result"]["task"]["contextId"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    let before = listing(&s.home());
    let (_, b) = t
        .rpc("SendMessage", json!({"message": user_msg("third")}))
        .await;
    assert_eq!(b["error"]["data"][0]["reason"], "RESOURCE_EXHAUSTED", "{b}");
    assert!(b["error"]["message"].as_str().unwrap().contains("2"), "{b}");
    assert_eq!(listing(&s.home()), before, "refused context left state");
    // an existing context keeps working: it does not need a new context
    let mut m = user_msg("again");
    m["contextId"] = json!(ctxs[0]);
    let (_, b) = t.rpc("SendMessage", json!({"message": m})).await;
    assert_eq!(
        b["result"]["task"]["status"]["state"], "TASK_STATE_COMPLETED",
        "{b}"
    );
    t.srv.shutdown().await;
    // restart over the same home: still at the bound
    let t2 = start_with(&mut s, "max_contexts = 2").await;
    let (_, b) = t2
        .rpc("SendMessage", json!({"message": user_msg("after restart")}))
        .await;
    assert_eq!(b["error"]["data"][0]["reason"], "RESOURCE_EXHAUSTED", "{b}");
    assert_eq!(fake.requests.lock().unwrap().len(), 3);
    t2.srv.shutdown().await;
}

/// One raw HTTP/1.1 request; returns the status code.
async fn raw_status(addr: std::net::SocketAddr, method: &str, path: &str, hosts: &[&str]) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\n");
    for h in hosts {
        req.push_str(&format!("Host: {h}\r\n"));
    }
    req.push_str("Connection: close\r\nContent-Length: 0\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out).await;
    out.split_whitespace()
        .nth(1)
        .unwrap_or("0")
        .parse()
        .unwrap_or(0)
}

/// Strict `Host` grammar on every route: `host[:port]` with the port written as
/// the bound port's plain decimal digits; no `+`, leading zeros or empty port;
/// exactly one Host header; 404 and 405 answers are Host-checked too.
#[tokio::test]
async fn host_grammar_is_strict_on_every_route() {
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![]).await;
    let mut s = Setup::new(d.path(), &fake.url);
    let t = start_with(&mut s, "").await;
    let addr = t.srv.local_addr();
    let p = addr.port();
    let good = format!("127.0.0.1:{p}");
    for bad in [
        format!("127.0.0.1:+{p}"),
        format!("127.0.0.1:0{p}"),
        "127.0.0.1:".to_string(),
        format!("localhost:+{p}"),
        format!("127.0.0.1:{p}x"),
        format!("127.0.0.1:{p}:{p}"),
        format!("127.0.0.1.:{p}"),
    ] {
        for (m, path) in [
            ("GET", "/.well-known/agent-card.json"),
            ("POST", "/a2a"),
            ("GET", "/nope"),
            ("GET", "/a2a"),
        ] {
            let st = raw_status(addr, m, path, &[&bad]).await;
            assert_eq!(st, 400, "{m} {path} with Host {bad:?}");
        }
    }
    // duplicate Host headers are refused even when the first one is fine
    for hosts in [
        [good.as_str(), "evil.example"],
        ["evil.example", good.as_str()],
        [good.as_str(), good.as_str()],
    ] {
        for (m, path) in [("GET", "/.well-known/agent-card.json"), ("GET", "/nope")] {
            assert_eq!(raw_status(addr, m, path, &hosts).await, 400, "{hosts:?}");
        }
    }
    // good Host: routes answer normally (404 / 405 / 200), not 400
    assert_eq!(raw_status(addr, "GET", "/nope", &[&good]).await, 404);
    assert_eq!(raw_status(addr, "GET", "/a2a", &[&good]).await, 405);
    assert_eq!(
        raw_status(addr, "GET", "/.well-known/agent-card.json", &[&good]).await,
        200
    );
    assert_eq!(
        raw_status(addr, "GET", "/nope", &[&format!("LOCALHOST:{p}")]).await,
        404
    );
    t.srv.shutdown().await;
}

/// Concurrent admissions never exceed `a2a.max_contexts`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_admissions_never_exceed_max_contexts() {
    let d = tempfile::tempdir().unwrap();
    let steps: Vec<Step> = (0..24).map(|_| ok(text_body("ok"))).collect();
    let fake = start(steps).await;
    let mut s = Setup::new(d.path(), &fake.url);
    let t = Arc::new(start_with(&mut s, "max_contexts = 3\nmax_concurrent_tasks = 32").await);
    let mut hs = vec![];
    for i in 0..24 {
        let t = t.clone();
        hs.push(tokio::spawn(async move {
            let (_, b) = t
                .rpc(
                    "SendMessage",
                    json!({"message": user_msg(&format!("m{i}"))}),
                )
                .await;
            b
        }));
    }
    let mut admitted = 0;
    let mut refused = 0;
    for h in hs {
        let b = h.await.unwrap();
        if b["result"]["task"]["id"].is_string() {
            admitted += 1;
        } else {
            let reason = b["error"]["data"][0]["reason"]
                .as_str()
                .unwrap_or("")
                .to_string();
            assert!(reason == "RESOURCE_EXHAUSTED", "unexpected refusal: {b}");
            refused += 1;
        }
    }
    let markers = s.home().join("agents").join(s.agent).join("a2a-contexts");
    let marked = std::fs::read_dir(&markers).unwrap().count();
    assert_eq!(admitted, 3, "admitted {admitted}, refused {refused}");
    assert_eq!(marked, 3, "markers on disk");
    assert_eq!(refused, 21);
    Arc::try_unwrap(t).ok().unwrap().srv.shutdown().await;
}

/// Pin: the A2A Task state/engineStatus/note derived from seeded journals, for
/// every terminal shape. Written BEFORE the run-status derivation is shared with
/// `show` (M6b 3a); the wire must not change.
#[tokio::test]
async fn task_states_derived_from_journals_are_pinned() {
    let d = tempfile::tempdir().unwrap();
    let fake = start(vec![]).await;
    let mut s = Setup::new(d.path(), &fake.url);
    let attempt = |r: &str| {
        vec![
            rec(
                "assistant_message",
                json!({"run_id":r,"content":null,"tool_calls":[{"id":"c","name":"write_file","arguments":"{}"}],"attempt_ids":["att"]}),
            ),
            rec(
                "tool_attempt",
                json!({"run_id":r,"attempt_id":"att","call_id":"c","name":"write_file","arguments":"{}","effect":"mutating"}),
            ),
        ]
    };
    let fin = |r: &str, st: &str, reason: Value| {
        rec(
            "run_finished",
            json!({"run_id":r,"status":st,"reason":reason}),
        )
    };
    let head = |r: &str| {
        vec![
            rec("run_admitted", json!({"run_id":r})),
            rec("user_message", json!({"run_id":r,"content":"hello"})),
            rec("run_started", json!({"run_id":r,"system_sha256":"x"})),
        ]
    };
    // (run id, extra records after head, expected state, expected engineStatus, note fragment)
    type Case<'a> = (&'a str, Vec<Value>, &'a str, &'a str, Option<&'a str>);
    let mut cases: Vec<Case> = vec![];
    cases.push((
        "r-completed",
        vec![
            rec(
                "assistant_message",
                json!({"run_id":"r-completed","content":"done","tool_calls":[],"attempt_ids":[]}),
            ),
            fin("r-completed", "completed", json!(null)),
        ],
        "TASK_STATE_COMPLETED",
        "completed",
        None,
    ));
    cases.push((
        "r-cancelled",
        vec![fin("r-cancelled", "cancelled", json!(null))],
        "TASK_STATE_CANCELED",
        "cancelled",
        Some("cancelled"),
    ));
    cases.push((
        "r-timed",
        vec![fin("r-timed", "timed_out", json!("deadline"))],
        "TASK_STATE_FAILED",
        "timed_out",
        Some("deadline"),
    ));
    cases.push((
        "r-limit",
        vec![fin("r-limit", "limit_exceeded", json!("max_turns"))],
        "TASK_STATE_FAILED",
        "limit_exceeded",
        Some("configured limit"),
    ));
    cases.push((
        "r-uncertain",
        vec![fin("r-uncertain", "uncertain", json!(null))],
        "TASK_STATE_FAILED",
        "uncertain",
        Some("UNKNOWN"),
    ));
    cases.push((
        "r-provider",
        vec![fin(
            "r-provider",
            "failed",
            json!("provider error (timeout): x"),
        )],
        "TASK_STATE_FAILED",
        "failed",
        Some("model provider failed (timeout)"),
    ));
    cases.push((
        "r-reconciled",
        vec![fin(
            "r-reconciled",
            "failed",
            json!("run interrupted: reconciled"),
        )],
        "TASK_STATE_FAILED",
        "failed",
        Some("interrupted before it finished"),
    ));
    cases.push((
        "r-nofinish",
        vec![],
        "TASK_STATE_FAILED",
        "interrupted",
        Some("did not finish"),
    ));
    let mut nf = attempt("r-nofinish-tool");
    nf.push(rec("run_admitted", json!({"run_id":"r-pad"})));
    nf.pop();
    cases.push((
        "r-nofinish-tool",
        nf,
        "TASK_STATE_FAILED",
        "interrupted",
        Some("effect is UNKNOWN"),
    ));
    let mut cu = attempt("r-cancel-unknown");
    cu.push(fin("r-cancel-unknown", "cancelled", json!(null)));
    cases.push((
        "r-cancel-unknown",
        cu,
        "TASK_STATE_CANCELED",
        "cancelled",
        Some("cancelled"),
    ));
    let mut fu = attempt("r-failed-unknown");
    fu.push(fin("r-failed-unknown", "failed", json!("boom")));
    cases.push((
        "r-failed-unknown",
        fu,
        "TASK_STATE_FAILED",
        "failed",
        Some("The run failed."),
    ));
    let mut cmp = attempt("r-completed-unknown");
    cmp.push(fin("r-completed-unknown", "completed", json!(null)));
    cases.push((
        "r-completed-unknown",
        cmp,
        "TASK_STATE_COMPLETED",
        "completed",
        None,
    ));

    let markers = s.home().join("agents").join(s.agent).join("a2a-contexts");
    std::fs::create_dir_all(&markers).unwrap();
    for (i, (run, extra, ..)) in cases.iter().enumerate() {
        let sid = format!("b0000000-0000-0000-0000-{i:012}");
        let mut lines = head(run);
        lines.extend(extra.iter().cloned());
        s.seed(&sid, &lines);
        std::fs::write(markers.join(&sid), "").unwrap();
    }
    let t = start_with(&mut s, "").await;
    for (i, (run, _, state, engine, note)) in cases.iter().enumerate() {
        let sid = format!("b0000000-0000-0000-0000-{i:012}");
        let (_, b) = t.rpc("GetTask", json!({"id": run})).await;
        let task = &b["result"];
        assert_eq!(task["contextId"], sid.as_str(), "{run}: {b}");
        assert_eq!(task["status"]["state"], *state, "{run}: {b}");
        assert_eq!(
            task["metadata"]["soulsteads"]["engineStatus"], *engine,
            "{run}: {b}"
        );
        match note {
            Some(n) => {
                let m = task["status"]["message"]["parts"][0]["text"]
                    .as_str()
                    .unwrap_or("");
                assert!(m.contains(n), "{run}: note {m:?} lacks {n:?}");
            }
            None => assert!(task["status"]["message"].is_null(), "{run}: {b}"),
        }
    }
    t.srv.shutdown().await;
}
