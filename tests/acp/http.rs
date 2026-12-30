use super::*;
use reqwest::{Client, RequestBuilder, Response};

const CONNECTION: &str = "acp-connection-id";
const SESSION: &str = "acp-session-id";

struct Events(Response, Vec<u8>);

impl Events {
    async fn open(request: RequestBuilder) -> Self {
        let response = request
            .header("accept", "text/event-stream")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        Self(response, Vec::new())
    }

    async fn next(&mut self) -> Value {
        loop {
            if let Some(end) = self.1.windows(2).position(|s| s == b"\n\n") {
                let event: Vec<_> = self.1.drain(..end + 2).collect();
                if let Some(data) = event.strip_prefix(b"data:") {
                    return serde_json::from_slice(data).unwrap();
                }
            } else {
                self.1
                    .extend(self.0.chunk().await.unwrap().expect("unexpected SSE EOF"));
            }
        }
    }
}

async fn status(request: RequestBuilder, expected: u16) {
    let response = request.send().await.unwrap();
    assert_eq!(
        response.status(),
        expected,
        "{}",
        response.text().await.unwrap()
    );
}

#[tokio::test]
async fn http2_over_tls_streams_updates_and_routes_permission_replies() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (ca, cert, key) = certificates(&root);
    let provider = start(vec![
        ok(calls_body(&[(
            "write",
            "write_file",
            r#"{"path":"report.txt","content":"approved"}"#,
        )])),
        ok(text_body("done")),
        ok(calls_body(&[(
            "pending",
            "write_file",
            r#"{"path":"cancelled.txt","content":"must never run"}"#,
        )])),
    ])
    .await;
    let mut setup = Setup::new(&root, &provider.url);
    setup.grants_extra = "approval = { write_file = \"ask\" }";
    let service = Service::start(&setup, Some((&cert, &key))).await;
    let url = format!("https://{}/acp", service.addr);
    let http = Client::builder()
        .timeout(WAIT)
        .no_proxy()
        .tls_certs_only(reqwest::Certificate::from_pem_bundle(&std::fs::read(ca).unwrap()).unwrap())
        .build()
        .unwrap();
    let init = rpc(1, "initialize", json!({"protocolVersion":1}));
    status(http.post(&url).json(&init), 401).await;
    status(
        http.post(&url)
            .bearer_auth(TOKEN)
            .header("origin", "null")
            .json(&init),
        403,
    )
    .await;
    status(http.post(&url).bearer_auth(TOKEN).body("bad"), 415).await;
    let batch = http
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&[&init])
        .send()
        .await
        .unwrap();
    assert_eq!(batch.status(), 400);
    assert_eq!(
        batch.json::<Value>().await.unwrap()["error"]["code"],
        -32600
    );
    let response = http
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&init)
        .send()
        .await
        .unwrap();
    assert_eq!(response.version(), reqwest::Version::HTTP_2);
    assert_eq!(response.status(), 200);
    let id = response.headers()[CONNECTION].to_str().unwrap().to_owned();
    assert_eq!(
        response.json::<Value>().await.unwrap()["result"]["connectionId"],
        id
    );
    let get = || http.get(&url).bearer_auth(TOKEN).header(CONNECTION, &id);
    let post = |v: Value| {
        http.post(&url)
            .bearer_auth(TOKEN)
            .header(CONNECTION, &id)
            .json(&v)
    };
    status(get(), 406).await;
    let mut control = Events::open(get()).await;
    status(get().header("accept", "text/event-stream"), 409).await;
    status(
        post(rpc(
            2,
            "session/new",
            json!({"cwd":setup.workspace(),"mcpServers":[]}),
        )),
        202,
    )
    .await;
    let reply = control.next().await;
    let sid = reply["result"]["sessionId"].as_str().unwrap();
    let mut session = Events::open(get().header(SESSION, sid)).await;
    assert_commands(session.next().await, sid);
    let turn = prompt(3, sid, "write report");
    status(post(turn.clone()), 400).await;
    status(post(turn.clone()).header(SESSION, sid), 202).await;
    status(post(turn).header(SESSION, sid), 400).await;
    loop {
        let value = session.next().await;
        assert_eq!(value["params"]["sessionId"], sid);
        if value["method"] == "session/request_permission" {
            let reply = json!({"jsonrpc":"2.0","id":value["id"],
                "result":{"outcome":{"outcome":"selected","optionId":"allow"}}});
            status(post(reply.clone()), 400).await;
            status(post(reply).header(SESSION, sid), 202).await;
            break;
        }
    }
    loop {
        let value = session.next().await;
        if value["id"] == 3 {
            assert_eq!(value["result"]["stopReason"], "end_turn", "{value}");
            break;
        }
    }
    assert_eq!(
        std::fs::read_to_string(setup.workspace().join("report.txt")).unwrap(),
        "approved"
    );
    status(
        post(rpc(4, "session/close", json!({"sessionId":sid}))).header(SESSION, sid),
        202,
    )
    .await;
    assert_eq!(session.next().await["id"], 4);
    assert!(session.0.bytes().await.unwrap().is_empty());
    let mut replay = Events::open(get().header(SESSION, sid)).await;
    status(
        post(rpc(
            5,
            "session/load",
            json!({"sessionId":sid,"cwd":setup.workspace(),"mcpServers":[]}),
        ))
        .header(SESSION, sid),
        202,
    )
    .await;
    assert_eq!(replay.next().await["method"], "session/update");
    let loaded = control.next().await;
    assert_eq!(loaded["id"], 5);
    assert!(loaded["result"].is_object(), "{loaded}");

    // No permission reply is required when a cancellation settles the turn.
    status(
        post(prompt(6, sid, "cancel this")).header(SESSION, sid),
        202,
    )
    .await;
    let pending = loop {
        let message = replay.next().await;
        if message["method"] == "session/request_permission" {
            break message["id"].clone();
        }
    };
    let cancel = json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}});
    status(post(cancel).header(SESSION, sid), 202).await;
    loop {
        let value = replay.next().await;
        if value["id"] == 6 {
            assert_eq!(value["result"]["stopReason"], "cancelled", "{value}");
            break;
        }
    }
    // The SDK withdraws the pending permission by request ID on the
    // connection stream. The notification has no sessionId.
    let withdrawn = control.next().await;
    assert_eq!(withdrawn["method"], "$/cancel_request");
    assert_eq!(withdrawn["params"]["requestId"], pending);
    assert!(!setup.workspace().join("cancelled.txt").exists());
    status(http.delete(&url).header(CONNECTION, &id), 401).await;
    status(
        http.delete(&url).bearer_auth(TOKEN).header(CONNECTION, &id),
        202,
    )
    .await;
    assert!(control.0.bytes().await.unwrap().is_empty());
    status(get().header("accept", "text/event-stream"), 404).await;
    service.stop().await;
}

#[tokio::test]
async fn http_disconnect_releases_attachment_for_websocket() {
    let dir = tempfile::tempdir().unwrap();
    let provider = start(vec![]).await;
    let root = dir.path().canonicalize().unwrap();
    let setup = Setup::new(&root, &provider.url);
    let service = Service::start(&setup, None).await;
    let url = format!("http://{}/acp", service.addr);
    let http = Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .http2_prior_knowledge()
        .build()
        .unwrap();
    let init = rpc(1, "initialize", json!({"protocolVersion":1}));
    let http1 = Client::builder()
        .http1_only()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    status(http1.post(&url).bearer_auth(TOKEN).json(&init), 505).await;
    let response = http
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&init)
        .send()
        .await
        .unwrap();
    let id = response.headers()[CONNECTION].to_str().unwrap();
    let mut control = Events::open(http.get(&url).bearer_auth(TOKEN).header(CONNECTION, id)).await;
    status(
        http.post(&url)
            .bearer_auth(TOKEN)
            .header(CONNECTION, id)
            .json(&rpc(
                2,
                "session/new",
                json!({"cwd":setup.workspace(),"mcpServers":[]}),
            )),
        202,
    )
    .await;
    let created = control.next().await;
    let mut ws = service.peer().await;
    ws.init().await;
    let params =
        json!({"cwd":setup.workspace(),"mcpServers":[],"sessionId":created["result"]["sessionId"]});
    let busy = ws.call(2, "session/resume", params.clone()).await;
    assert!(busy["error"].is_object(), "{busy}");
    drop(control);
    tokio::time::timeout(WAIT, async {
        for id in 3.. {
            let reply = ws.call(id, "session/resume", params.clone()).await;
            if reply["result"].is_object() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    service.stop().await;
}
