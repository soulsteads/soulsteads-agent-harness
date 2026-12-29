//! Drive the built launcher through real WebSocket and TLS handshakes. Use the
//! official Rust ACP client for normal traffic and a wire peer for edge cases.

mod common;

use acp::schema::ProtocolVersion;
use acp::v1::schema as s;
use agent_client_protocol as acp;
use common::*;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStderr, Command};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest, Message};
use tokio_tungstenite::WebSocketStream;

const BIN: &str = env!("CARGO_BIN_EXE_soulsteads-harness");
const TOKEN: &str = "synthetic-acp-transport-test-token-64";
const WAIT: Duration = Duration::from_secs(12);

struct Service {
    addr: SocketAddr,
    child: Child,
    stderr: tokio::io::Lines<BufReader<ChildStderr>>,
}

fn token_file(dir: &Path) -> PathBuf {
    let path = dir.join("acp.token");
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .unwrap()
        .write_all(format!("{TOKEN}\n").as_bytes())
        .unwrap();
    path
}

fn command(setup: &Setup<'_>, token: &Path) -> Command {
    let config = setup.dir.join("agent.toml");
    std::fs::write(&config, setup.toml()).unwrap();
    let mut command = Command::new(BIN);
    command
        .arg("--config")
        .arg(config)
        .arg("--home")
        .arg(setup.home())
        .args(["acp", "--listen", "127.0.0.1:0", "--token-file"])
        .arg(token)
        .kill_on_drop(true);
    command
}

impl Service {
    async fn start(setup: &Setup<'_>, tls: Option<(&Path, &Path)>) -> Self {
        let token = token_file(setup.dir);
        let mut command = command(setup, &token);
        if let Some((cert, key)) = tls {
            command
                .arg("--tls-cert")
                .arg(cert)
                .arg("--tls-key")
                .arg(key);
        }
        let mut child = command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        let banner = tokio::time::timeout(WAIT, stderr.next_line())
            .await
            .expect("listener start deadline")
            .unwrap()
            .expect("listener banner");
        let scheme = if tls.is_some() { "wss" } else { "ws" };
        let addr = banner
            .strip_prefix(&format!("acp websocket: listening on {scheme}://"))
            .and_then(|s| s.strip_suffix("/acp"))
            .unwrap_or_else(|| panic!("unexpected listener banner: {banner}"))
            .parse()
            .unwrap();
        Self {
            addr,
            child,
            stderr,
        }
    }

    async fn stop(mut self) {
        let pid = self.child.id().unwrap();
        assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGTERM) }, 0);
        let result = tokio::time::timeout(WAIT, self.child.wait())
            .await
            .expect("listener shutdown deadline")
            .unwrap();
        let mut diagnostics = Vec::new();
        while let Some(line) = self.stderr.next_line().await.unwrap() {
            diagnostics.push(line);
        }
        assert!(result.success(), "{result}: {diagnostics:?}");
        assert!(!diagnostics.iter().any(|line| line.contains(TOKEN)));
    }

    async fn peer(&self) -> Peer<TcpStream> {
        let (socket, response) = self.connect("/acp", Some(TOKEN), false).await.unwrap();
        assert_eq!(response.status(), 101);
        let id = response.headers()["acp-connection-id"].to_str().unwrap();
        assert!(uuid::Uuid::parse_str(id).is_ok());
        Peer {
            socket,
            id: id.into(),
        }
    }

    async fn connect(
        &self,
        path: &str,
        token: Option<&str>,
        origin: bool,
    ) -> tungstenite::Result<(
        WebSocketStream<TcpStream>,
        tungstenite::handshake::client::Response,
    )> {
        let request = request(format!("ws://{}{path}", self.addr), token, origin);
        let tcp = TcpStream::connect(self.addr).await.unwrap();
        tokio::time::timeout(WAIT, tokio_tungstenite::client_async(request, tcp))
            .await
            .expect("WebSocket handshake deadline")
    }
}

fn request(
    url: String,
    token: Option<&str>,
    origin: bool,
) -> tungstenite::handshake::client::Request {
    let mut request = url.into_client_request().unwrap();
    if let Some(token) = token {
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
    }
    if origin {
        request
            .headers_mut()
            .insert("origin", "https://example.invalid".parse().unwrap());
    }
    request
}

struct Peer<S> {
    socket: WebSocketStream<S>,
    id: String,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Peer<S> {
    async fn send(&mut self, value: Value) {
        self.socket
            .send(Message::Text(value.to_string().into()))
            .await
            .unwrap();
    }

    async fn recv(&mut self) -> Value {
        tokio::time::timeout(WAIT, async {
            loop {
                match self.socket.next().await.expect("ACP socket EOF").unwrap() {
                    Message::Text(text) => return serde_json::from_str(text.as_str()).unwrap(),
                    Message::Ping(_) | Message::Pong(_) => {}
                    message => panic!("unexpected WebSocket message {message:?}"),
                }
            }
        })
        .await
        .expect("ACP receive deadline")
    }

    async fn call(&mut self, id: u32, method: &str, params: Value) -> Value {
        self.send(rpc(id, method, params)).await;
        self.response(id).await
    }

    async fn response(&mut self, id: u32) -> Value {
        loop {
            let value = self.recv().await;
            if value["id"] == id && value.get("method").is_none() {
                return value;
            }
        }
    }

    async fn init(&mut self) {
        let response = self
            .call(1, "initialize", json!({"protocolVersion":1}))
            .await;
        assert_eq!(response["result"]["protocolVersion"], 1, "{response}");
        assert!(
            response["result"]["agentCapabilities"]["sessionCapabilities"]
                .get("delete")
                .is_none()
        );
    }

    async fn new_session(&mut self, workspace: &Path) -> String {
        let response = self
            .call(2, "session/new", json!({"cwd":workspace,"mcpServers":[]}))
            .await;
        response["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("{response}"))
            .into()
    }

    async fn permission(&mut self, sid: &str) -> Value {
        let mut announced = false;
        loop {
            let value = self.recv().await;
            if value["method"] == "session/update"
                && value["params"]["update"]["sessionUpdate"] == "tool_call"
            {
                announced = true;
                assert_eq!(value["params"]["sessionId"], sid);
            }
            if value["method"] == "session/request_permission" {
                assert!(announced, "permission arrived before the tool call update");
                assert_eq!(value["params"]["sessionId"], sid);
                return value["id"].clone();
            }
        }
    }
}

fn rpc(id: u32, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

fn prompt(id: u32, sid: &str, text: &str) -> Value {
    rpc(
        id,
        "session/prompt",
        json!({"sessionId":sid,"prompt":[{"type":"text","text":text}]}),
    )
}

fn records(setup: &Setup<'_>, sid: &str) -> Vec<Value> {
    std::fs::read_to_string(setup.session_path(sid))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn handshake_and_workspace_guards_run_before_session_admission() {
    let dir = tempfile::tempdir().unwrap();
    let provider = start(vec![]).await;
    let root = dir.path().canonicalize().unwrap();
    let mut setup = Setup::new(&root, &provider.url);
    setup.extra_toml = "[acp]\nclient_mcp_servers = \"allow\"\n";
    let service = Service::start(&setup, None).await;
    for (path, token, origin, status) in [
        ("/", Some(TOKEN), false, 404),
        ("/acp?x=1", Some(TOKEN), false, 400),
        ("/acp", None, false, 401),
        (
            "/acp",
            Some("different-bearer-secret-cannot-authenticate"),
            false,
            401,
        ),
        ("/acp", Some(TOKEN), true, 403),
    ] {
        match service.connect(path, token, origin).await {
            Err(tungstenite::Error::Http(response)) => assert_eq!(response.status(), status),
            other => panic!("unexpected upgrade result: {other:?}"),
        }
    }
    let endpoint = format!("ws://{}/acp", service.addr);
    let mut duplicate = request(endpoint, Some(TOKEN), false);
    duplicate
        .headers_mut()
        .append("authorization", format!("Bearer {TOKEN}").parse().unwrap());
    let tcp = TcpStream::connect(service.addr).await.unwrap();
    assert!(matches!(
        tokio_tungstenite::client_async(duplicate, tcp).await,
        Err(tungstenite::Error::Http(response)) if response.status() == 401
    ));

    let mut peer = service.peer().await;
    peer.send(rpc(
        4,
        "session/new",
        json!({"cwd":setup.workspace(),"mcpServers":[]}),
    ))
    .await;
    assert_eq!(peer.recv().await["error"]["code"], -32600);
    let bad = peer
        .call(8, "initialize", json!({"protocolVersion":"invalid"}))
        .await;
    assert!(bad.get("error").is_some());
    peer.send(rpc(8, "initialize", json!({"protocolVersion":1})))
        .await;
    assert_eq!(
        peer.recv().await["error"]["message"],
        "request id already used on this connection"
    );
    peer.init().await;
    let sibling = setup.dir.join("other");
    let nested = setup.workspace().join("nested");
    std::fs::create_dir(&sibling).unwrap();
    std::fs::create_dir(&nested).unwrap();
    for (id, cwd) in [(5, sibling), (6, nested)] {
        let response = peer
            .call(id, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
            .await;
        assert_eq!(
            response["error"]["message"],
            "cwd must be the configured ACP workspace"
        );
    }
    let response = peer
        .call(
            7,
            "session/new",
            json!({
                "cwd":setup.workspace(),
                "mcpServers":[{"name":"client","command":"/bin/false","args":[],"env":[]}]
            }),
        )
        .await;
    assert_eq!(
        response["error"]["message"],
        "client-supplied MCP servers are unavailable over WebSocket"
    );
    assert!(provider.requests.lock().unwrap().is_empty());
    assert!(setup.home().read_dir().unwrap().next().is_none());
    // Keep an open socket across graceful process stop.
    service.stop().await;
}

#[tokio::test]
async fn websocket_replays_large_history_in_order_and_releases_interrupted_load() {
    // Larger than the production queue's update count; enough bytes to also
    // keep a disconnected reader from finishing entirely in socket buffers.
    const ROWS: usize = 8_600;
    let dir = tempfile::tempdir().unwrap();
    let provider = start(vec![]).await;
    let root = dir.path().canonicalize().unwrap();
    let setup = Setup::new(&root, &provider.url);
    let service = Service::start(&setup, None).await;
    let mut first = service.peer().await;
    first.init().await;
    let sid = first.new_session(&setup.workspace()).await;
    assert_commands(first.recv().await, &sid);
    let path = setup.session_path(&sid);
    let mut seed = std::fs::read(&path).unwrap();
    let header: Value = serde_json::from_slice(&seed).unwrap();
    let run = uuid::Uuid::new_v4().to_string();
    let padding = "x".repeat(1024);
    let text = |i| format!("history-message-{i:04}:{padding}");
    let mut append = |record: Value| {
        serde_json::to_writer(&mut seed, &record).unwrap();
        seed.push(b'\n');
    };
    append(json!({"ts_ms":1,"kind":"run_admitted","run_id":run}));
    append(
        json!({"ts_ms":2,"kind":"run_started","run_id":run,"system_sha256":header["system_sha256"]}),
    );
    for i in 0..ROWS {
        append(json!({"ts_ms":i+3,"kind":"user_message","run_id":run,"content":text(i)}));
    }
    append(json!({"ts_ms":ROWS+3,"kind":"run_finished","run_id":run,"status":"completed"}));
    std::fs::write(&path, &seed).unwrap();
    let load = || json!({"sessionId":sid,"cwd":setup.workspace(),"mcpServers":[]});

    first.send(rpc(3, "session/load", load())).await;
    let early = first.recv().await;
    assert_eq!(early["method"], "session/update");
    assert_eq!(
        early.pointer("/params/update/content/text"),
        Some(&json!(text(0)))
    );
    drop(first);

    // Reattach on a fresh socket after the first load is interrupted.
    let mut second = service.peer().await;
    second.init().await;
    tokio::time::timeout(WAIT, async {
        for id in 3..100 {
            let reply = second.call(id, "session/resume", load()).await;
            if reply.get("result").is_some() {
                return;
            }
            assert_eq!(
                reply["error"]["message"],
                "session is attached to another ACP connection"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("disconnected load retained its session attachment");
    })
    .await
    .unwrap();
    assert_commands(second.recv().await, &sid);
    second.send(rpc(101, "session/load", load())).await;
    tokio::time::timeout(Duration::from_secs(45), async {
        for i in 0..ROWS {
            let update = second.recv().await;
            assert_eq!(
                update["method"], "session/update",
                "response before replay row {i}"
            );
            assert_eq!(update["params"]["sessionId"], sid);
            assert_eq!(
                update.pointer("/params/update/content/text"),
                Some(&json!(text(i)))
            );
        }
        assert_commands(second.recv().await, &sid);
        let completed = second.recv().await;
        assert_eq!(completed["id"], 101);
        assert!(completed.get("result").is_some(), "{completed}");
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), seed);
    assert!(provider.requests.lock().unwrap().is_empty());
    service.stop().await;
}

fn assert_commands(update: Value, sid: &str) {
    assert_eq!(update["method"], "session/update");
    assert_eq!(update["params"]["sessionId"], sid);
    let menu = &update["params"]["update"];
    assert_eq!(menu["sessionUpdate"], "available_commands_update");
    assert_eq!(menu["availableCommands"][0]["name"], "usage");
    assert_eq!(menu["availableCommands"][1]["name"], "compact");
}

#[tokio::test]
async fn websocket_fork_and_title_require_the_source_attachment() {
    let dir = tempfile::tempdir().unwrap();
    let provider = start(vec![
        ok(text_body("source reply")),
        ok(text_body("fork reply")),
    ])
    .await;
    let workspace_root = dir.path().canonicalize().unwrap();
    let setup = Setup::new(&workspace_root, &provider.url);
    let service = Service::start(&setup, None).await;
    let mut owner = service.peer().await;
    let mut other = service.peer().await;
    owner.init().await;
    other.init().await;
    let sid = owner.new_session(&setup.workspace()).await;
    owner
        .send(prompt(3, &sid, "source context for own workspace"))
        .await;
    assert_eq!(owner.response(3).await["result"]["stopReason"], "end_turn");
    let delete = owner
        .call(301, "session/delete", json!({"sessionId":sid}))
        .await;
    assert_eq!(delete["error"]["code"], -32601);
    assert!(!setup.session_path(&sid).with_extension("archive").exists());
    let fork = json!({"sessionId":sid,"cwd":setup.workspace(),"mcpServers":[]});
    let title = json!({"sessionId":sid,"title":"Owner sees this title"});
    assert!(other.call(3, "session/fork", fork.clone()).await["error"].is_object());
    assert!(other.call(4, "session/set_title", title.clone()).await["error"].is_object());
    assert_eq!(
        owner.call(4, "session/set_title", title).await["result"]["title"],
        "Owner sees this title"
    );
    let result = owner.call(5, "session/fork", fork).await;
    let child = result["result"]["sessionId"]
        .as_str()
        .expect("owner can fork");
    assert_ne!(child, sid);
    assert!(other
        .call(
            5,
            "session/resume",
            json!({"sessionId":child,"cwd":setup.workspace()})
        )
        .await["error"]
        .is_object());
    owner.send(prompt(6, child, "branch continuation")).await;
    assert_eq!(owner.response(6).await["result"]["stopReason"], "end_turn");
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].contains("source context for own workspace"));
    drop(requests);
    service.stop().await;
}

#[tokio::test]
async fn websocket_reports_rejected_batches_and_keeps_message_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let provider = start(vec![]).await;
    let root = dir.path().canonicalize().unwrap();
    let setup = Setup::new(&root, &provider.url);
    let service = Service::start(&setup, None).await;
    let mut peer = service.peer().await;
    peer.socket
        .send(Message::Text(
            "[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}]".into(),
        ))
        .await
        .unwrap();
    let error = peer.recv().await;
    assert_eq!(error["id"], Value::Null);
    assert_eq!(error["error"]["code"], -32600);
    peer.socket
        .send(Message::Text("bad JSON".into()))
        .await
        .unwrap();
    assert_eq!(peer.recv().await["error"]["code"], -32700);
    peer.socket
        .send(Message::Binary(vec![1, 2, 3].into()))
        .await
        .unwrap();
    peer.socket
        .send(Message::Ping("health".into()))
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(WAIT, peer.socket.next()).await.unwrap().unwrap().unwrap(),
        Message::Pong(payload) if payload.as_ref() == b"health"
    ));
    let line =
        serde_json::to_string_pretty(&rpc(1, "initialize", json!({"protocolVersion":1}))).unwrap();
    let (first, second) = line.split_at(line.len() / 2);
    use tungstenite::protocol::frame::{
        coding::{Data, OpCode},
        Frame,
    };
    peer.socket
        .send(Message::Frame(Frame::message(
            first.as_bytes().to_vec(),
            OpCode::Data(Data::Text),
            false,
        )))
        .await
        .unwrap();
    peer.socket
        .send(Message::Frame(Frame::message(
            second.as_bytes().to_vec(),
            OpCode::Data(Data::Continue),
            true,
        )))
        .await
        .unwrap();
    assert_eq!(peer.response(1).await["result"]["protocolVersion"], 1);
    let chunk = vec![b'x'; soulsteads_harness::acp::MAX_FRAME_BYTES / 2 + 1];
    peer.socket
        .send(Message::Frame(Frame::message(
            chunk.clone(),
            OpCode::Data(Data::Text),
            false,
        )))
        .await
        .unwrap();
    let _ = peer
        .socket
        .send(Message::Frame(Frame::message(
            chunk,
            OpCode::Data(Data::Continue),
            true,
        )))
        .await;
    assert!(matches!(
        tokio::time::timeout(WAIT, peer.socket.next())
            .await
            .unwrap(),
        None | Some(Err(_)) | Some(Ok(Message::Close(_)))
    ));
    assert!(provider.requests.lock().unwrap().is_empty());
    service.stop().await;
}

#[tokio::test]
async fn request_id_profile_refuses_before_dispatch_and_preserves_notifications() {
    let dir = tempfile::tempdir().unwrap();
    let provider = start(vec![ok(calls_body(&[(
        "waiting",
        "write_file",
        r#"{"path":"blocked.txt","content":"never"}"#,
    )]))])
    .await;
    let root = dir.path().canonicalize().unwrap();
    let mut setup = Setup::new(&root, &provider.url);
    setup.grants_extra = "approval = { write_file = \"ask\" }";
    let service = Service::start(&setup, None).await;
    let mut peer = service.peer().await;
    peer.init().await;
    let cwd = setup.workspace();
    for id in [
        Value::Null,
        json!(9_223_372_036_854_775_808_u64),
        json!(1.5),
        json!(true),
        json!("é".repeat(129)),
    ] {
        peer.send(json!({
            "jsonrpc":"2.0","id":id,"method":"session/new",
            "params":{"cwd":cwd,"mcpServers":[]}
        }))
        .await;
        let refusal = peer.recv().await;
        assert_eq!(refusal["id"], Value::Null);
        assert_eq!(refusal["error"]["code"], -32600);
        assert!(setup.home().read_dir().unwrap().next().is_none());
        assert!(provider.requests.lock().unwrap().is_empty());
    }
    for id in [
        json!("é".repeat(128)),
        json!(i64::MIN),
        json!(i64::MAX),
        json!(17),
    ] {
        peer.send(json!({"jsonrpc":"2.0","id":id,"method":"session/list","params":{}}))
            .await;
        let response = peer.recv().await;
        assert_eq!(response["id"], id);
        assert_eq!(response["result"]["sessions"], json!([]));
    }
    let sid = peer.new_session(&cwd).await;
    peer.send(prompt(3, &sid, "gated write")).await;
    peer.permission(&sid).await;
    peer.send(json!({"jsonrpc":"2.0","id":null,"method":"session/cancel",
                    "params":{"sessionId":sid}}))
        .await;
    assert_eq!(peer.recv().await["error"]["code"], -32600);
    peer.send(json!({"jsonrpc":"2.0","method":"session/cancel",
                    "params":{"sessionId":sid}}))
        .await;
    assert_eq!(peer.response(3).await["result"]["stopReason"], "cancelled");
    assert!(!cwd.join("blocked.txt").exists());
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    service.stop().await;
}

#[tokio::test]
async fn close_settles_an_active_turn_before_releasing_the_websocket_attachment() {
    let root = tempfile::tempdir().unwrap();
    let provider = start(vec![
        ok(calls_body(&[(
            "write",
            "write_file",
            r#"{"path":"must-not-run.txt","content":"declined"}"#,
        )])),
        ok(text_body("continued from another connection")),
    ])
    .await;
    let workspace_root = root.path().canonicalize().unwrap();
    let mut setup = Setup::new(&workspace_root, &provider.url);
    setup.grants_extra = "approval = { write_file = \"ask\" }";
    let service = Service::start(&setup, None).await;
    let mut first = service.peer().await;
    first.init().await;
    let session = first.new_session(&setup.workspace()).await;
    first.send(prompt(3, &session, "wait for approval")).await;
    first.permission(&session).await;
    first
        .send(
            json!({"jsonrpc":"2.0","id":4,"method":"session/close","params":{"sessionId":session}}),
        )
        .await;
    assert_eq!(first.response(3).await["result"]["stopReason"], "cancelled");
    assert_eq!(first.response(4).await["result"], json!({}));
    assert!(!setup.workspace().join("must-not-run.txt").exists());
    assert!(records(&setup, &session)
        .iter()
        .any(|row| row["kind"] == "run_finished" && row["status"] == "cancelled"));

    let mut second = service.peer().await;
    second.init().await;
    let attached = second
        .call(
            2,
            "session/resume",
            json!({"sessionId":session,"cwd":setup.workspace(),"mcpServers":[]}),
        )
        .await;
    assert!(attached["result"].is_object(), "{attached}");
    second.send(prompt(3, &session, "next turn")).await;
    assert_eq!(second.response(3).await["result"]["stopReason"], "end_turn");
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
    service.stop().await;
}

#[tokio::test]
async fn reconnect_waits_for_cleanup_and_does_not_replay_requested_effects() {
    let dir = tempfile::tempdir().unwrap();
    let effect = r#"{"path":"effect.txt","content":"once"}"#;
    let provider = start(vec![
        ok(calls_body(&[("lost", "write_file", effect)])),
        ok(calls_body(&[("cancelled", "write_file", effect)])),
        ok(calls_body(&[("explicit", "write_file", effect)])),
        ok(text_body("success")),
    ])
    .await;
    let root = dir.path().canonicalize().unwrap();
    let mut setup = Setup::new(&root, &provider.url);
    setup.grants_extra = "approval = { write_file = \"ask\" }";
    let service = Service::start(&setup, None).await;
    let mut first = service.peer().await;
    first.init().await;
    let sid = first.new_session(&setup.workspace()).await;
    let in_flight = prompt(3, &sid, "do not replay this prompt");
    first.send(in_flight.clone()).await;
    let permission = first.permission(&sid).await;
    first.send(in_flight.clone()).await;
    let replay = first.recv().await;
    assert_eq!(
        replay["error"]["message"], "request id already used on this connection",
        "{replay}"
    );
    let mut second = service.peer().await;
    assert_ne!(first.id, second.id);
    second.init().await;
    let load = json!({"sessionId":sid,"cwd":setup.workspace(),"mcpServers":[]});
    let refused = second.call(2, "session/load", load.clone()).await;
    assert_eq!(
        refused["error"]["message"],
        "session is attached to another ACP connection"
    );
    second.send(json!({"jsonrpc":"2.0","id":permission,"result":{"outcome":{"outcome":"selected","optionId":"allow"}}})).await;
    second
        .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}))
        .await;
    assert_eq!(
        second.call(3, "session/list", json!({})).await["result"]["sessions"],
        json!([])
    );
    assert!(!setup.workspace().join("effect.txt").exists());
    assert_eq!(provider.requests.lock().unwrap().len(), 1);

    drop(first); // Break the TCP stream without a WebSocket close handshake.
    tokio::time::timeout(WAIT, async {
        let mut rpc_id = 4;
        loop {
            let result = second.call(rpc_id, "session/load", load.clone()).await;
            if result.get("result").is_some() {
                break;
            }
            assert_eq!(
                result["error"]["message"],
                "session is attached to another ACP connection"
            );
            rpc_id += 1;
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("session lease was not released");

    assert!(!setup.workspace().join("effect.txt").exists());
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    let journal = records(&setup, &sid);
    assert!(journal
        .iter()
        .any(|r| r["kind"] == "run_finished" && r["status"] == "cancelled"));
    assert!(!journal.iter().any(|r| r["kind"] == "tool_attempt"));

    second
        .send(prompt(100, &sid, "cancel my permission wait"))
        .await;
    second.permission(&sid).await;
    second
        .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}))
        .await;
    assert_eq!(
        second.response(100).await["result"]["stopReason"],
        "cancelled"
    );
    assert!(!setup.workspace().join("effect.txt").exists());

    let explicit = prompt(101, &sid, "one deliberate prompt after load");
    second.send(explicit.clone()).await;
    let permission = second.permission(&sid).await;
    second.send(json!({"jsonrpc":"2.0","id":permission,"result":{"outcome":{"outcome":"selected","optionId":"allow"}}})).await;
    assert_eq!(
        second.response(101).await["result"]["stopReason"],
        "end_turn"
    );
    second.send(explicit).await;
    assert_eq!(second.recv().await["error"]["code"], -32600);
    assert_eq!(
        std::fs::read_to_string(setup.workspace().join("effect.txt")).unwrap(),
        "once"
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 4);
    assert_eq!(
        records(&setup, &sid)
            .iter()
            .filter(|r| r["kind"] == "tool_attempt")
            .count(),
        1
    );
    service.stop().await;
}

#[tokio::test]
async fn startup_refuses_live_secret_aliases_and_an_insecure_listener() {
    let dir = tempfile::tempdir().unwrap();
    let provider = start(vec![]).await;
    let root = dir.path().canonicalize().unwrap();
    let setup = Setup::new(&root, &provider.url);
    let token = token_file(dir.path());

    let mut non_loopback = command(&setup, &token);
    let args: Vec<_> = non_loopback
        .as_std()
        .get_args()
        .map(|a| {
            if a == "127.0.0.1:0" {
                "0.0.0.0:0".into()
            } else {
                a.to_owned()
            }
        })
        .collect();
    let response = Command::new(BIN).args(args).output().await.unwrap();
    assert!(!response.status.success());
    assert!(String::from_utf8_lossy(&response.stderr).contains("requires TLS"));

    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o644)).unwrap();
    let response = non_loopback.output().await.unwrap();
    assert!(!response.status.success());
    assert!(String::from_utf8_lossy(&response.stderr).contains("owner-only"));
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let alias = setup.workspace().join("alias");
    std::fs::hard_link(&token, &alias).unwrap();
    let response = command(&setup, &token).output().await.unwrap();
    assert!(!response.status.success());
    assert!(String::from_utf8_lossy(&response.stderr).contains("single-link"));
    assert!(!String::from_utf8_lossy(&response.stderr).contains(TOKEN));
}

#[tokio::test]
async fn command_profiles_are_refused_before_native_wss_starts() {
    let dir = tempfile::tempdir().unwrap();
    let provider = start(vec![]).await;
    let root = dir.path().canonicalize().unwrap();
    let mut setup = Setup::new(&root, &provider.url);
    let (_ca, tls_cert, tls_key) = certificates(dir.path());
    let token = token_file(dir.path());
    let commands = "[commands]\nsandbox = \"landlock\"\nallow = [[\"/usr/bin/true\"]]\n";
    let trusted = format!("{commands}\n[trusted_launch]\nuid = 200001\ngid = 200001\n");
    setup.tools = &["run_command"];
    let trusted_diagnostic = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "[trusted_launch] supports CLI run and session inspection only"
    } else {
        "[trusted_launch] requires Linux x86_64"
    };
    for (profile, diagnostic) in [
        (
            commands,
            "ACP WebSocket does not support foreground run_command grants",
        ),
        (&trusted, trusted_diagnostic),
    ] {
        setup.extra_toml = profile;
        let mut command = command(&setup, &token);
        let result = command
            .arg("--tls-cert")
            .arg(&tls_cert)
            .arg("--tls-key")
            .arg(&tls_key)
            .output()
            .await
            .unwrap();
        assert_eq!(result.status.code(), Some(2));
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(!stderr.contains("acp websocket: listening"), "{stderr}");
        assert!(!setup.home().join("agents").exists());
    }
    let stdio = Command::new(BIN)
        .arg("--config")
        .arg(setup.dir.join("agent.toml"))
        .arg("--home")
        .arg(setup.home())
        .arg("acp")
        .output()
        .await
        .unwrap();
    assert_eq!(stdio.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&stdio.stderr).contains(trusted_diagnostic));
    assert!(provider.requests.lock().unwrap().is_empty());
}

fn certificates(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let openssl = |args: &[&str]| {
        let output = std::process::Command::new("/usr/bin/openssl")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    // Match the repository's cross-platform MCP TLS fixture. This tests
    // certificate validation without depending on EC output from the host CLI.
    openssl(&[
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-keyout",
        "ca.key",
        "-out",
        "ca.pem",
        "-nodes",
        "-days",
        "1",
        "-subj",
        "/CN=ACP Test CA",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign",
    ]);
    openssl(&[
        "req",
        "-newkey",
        "rsa:2048",
        "-keyout",
        "server.key",
        "-out",
        "server.csr",
        "-nodes",
        "-subj",
        "/CN=localhost",
    ]);
    std::fs::write(
        dir.join("ext"),
        "subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\nkeyUsage=digitalSignature\n",
    ).unwrap();
    openssl(&[
        "x509",
        "-req",
        "-in",
        "server.csr",
        "-CA",
        "ca.pem",
        "-CAkey",
        "ca.key",
        "-CAcreateserial",
        "-out",
        "server.pem",
        "-days",
        "1",
        "-extfile",
        "ext",
    ]);
    // Normalize the generated fixture key and confirm the pair before listen.
    openssl(&[
        "pkcs8",
        "-topk8",
        "-nocrypt",
        "-in",
        "server.key",
        "-out",
        "server.pk8.pem",
    ]);
    assert_eq!(
        openssl(&["x509", "-in", "server.pem", "-pubkey", "-noout"]),
        openssl(&["pkey", "-in", "server.pk8.pem", "-pubout"]),
        "test TLS certificate and key must form a pair"
    );
    let key = dir.join("server.pk8.pem");
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    (dir.join("ca.pem"), dir.join("server.pem"), key)
}

fn tls_connector(ca: Option<&Path>) -> tokio_rustls::TlsConnector {
    use rustls::pki_types::{pem::PemObject, CertificateDer};
    let mut roots = rustls::RootCertStore::empty();
    if let Some(path) = ca {
        roots
            .add(CertificateDer::from_pem_file(path).unwrap())
            .unwrap();
    }
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tokio_rustls::TlsConnector::from(Arc::new(tls))
}

#[tokio::test]
async fn official_acp_client_uses_wss_with_streaming_and_real_permission_decisions() {
    let dir = tempfile::tempdir().unwrap();
    let (ca, cert, key) = certificates(dir.path());
    let denied = r#"{"path":"denied.txt","content":"no"}"#;
    let accepted = r#"{"path":"allowed.txt","content":"yes"}"#;
    let provider = start(vec![
        ok(calls_body(&[("reject", "write_file", denied)])),
        ok(calls_body(&[("allow", "write_file", accepted)])),
        ok(sse(&[
            json!({"model":"fake-model","choices":[{"index":0,"delta":{"content":"stream "},"finish_reason":null}]}),
            json!({"model":"fake-model","choices":[{"index":0,"delta":{"content":"complete"},"finish_reason":"stop"}]}),
        ])),
    ]).await;
    let root = dir.path().canonicalize().unwrap();
    let mut setup = Setup::new(&root, &provider.url);
    setup.grants_extra = "approval = { write_file = \"ask\" }";
    setup.provider_extra = "stream = true";
    let service = Service::start(&setup, Some((&cert, &key))).await;
    for (hostname, roots) in [("localhost", None), ("invalid.example", Some(ca.as_path()))] {
        let name = rustls::pki_types::ServerName::try_from(hostname).unwrap();
        let tcp = TcpStream::connect(service.addr).await.unwrap();
        let failed = tls_connector(roots).connect(name, tcp).await;
        assert!(failed.is_err(), "accepted TLS with wrong trust or hostname");
    }
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let tcp = TcpStream::connect(service.addr).await.unwrap();
    let tls = tls_connector(Some(&ca)).connect(name, tcp).await.unwrap();
    let request = request(
        format!("wss://localhost:{}/acp", service.addr.port()),
        Some(TOKEN),
        false,
    );
    let (socket, response) = tokio_tungstenite::client_async(request, tls).await.unwrap();
    assert_eq!(response.status(), 101);
    assert!(response.headers().contains_key("acp-connection-id"));

    let (sink, stream) = socket.split();
    let lines_in = stream.filter_map(|message| async {
        match message {
            Ok(Message::Text(text)) => Some(Ok(text.as_str().to_owned())),
            Err(error) => Some(Err(io::Error::other(error))),
            _ => None,
        }
    });
    let lines_out = futures::sink::unfold(sink, |mut sink, line: String| async move {
        sink.send(Message::Text(line.into()))
            .await
            .map_err(io::Error::other)?;
        Ok::<_, io::Error>(sink)
    });
    let observed = Arc::new(Mutex::new(Vec::<String>::new()));
    let updates = observed.clone();
    let approvals = observed.clone();
    let client = acp::Client
        .v1()
        .on_receive_notification(
            async move |notification: s::SessionNotification, _cx| {
                match notification.update {
                    s::SessionUpdate::ToolCall(call) => {
                        updates.lock().unwrap().push(call.title);
                    }
                    s::SessionUpdate::AgentMessageChunk(chunk) => {
                        if let s::ContentBlock::Text(text) = chunk.content {
                            updates.lock().unwrap().push(text.text);
                        }
                    }
                    _ => {}
                }
                Ok(())
            },
            acp::on_receive_notification!(),
        )
        .on_receive_request(
            async move |permission: s::RequestPermissionRequest, responder, _cx| {
                let title = permission.tool_call.fields.title.as_deref().unwrap();
                let option = match title {
                    "write_file denied.txt" => "reject",
                    "write_file allowed.txt" => "allow",
                    _ => panic!("unexpected permission callback: {title}"),
                };
                let mut events = approvals.lock().unwrap();
                assert_eq!(events.last().map(String::as_str), Some(title));
                events.push(option.into());
                responder.respond(s::RequestPermissionResponse::new(
                    s::RequestPermissionOutcome::Selected(s::SelectedPermissionOutcome::new(
                        option,
                    )),
                ))
            },
            acp::on_receive_request!(),
        );
    let workspace = setup.workspace();
    let conversation = client.connect_with(
        acp::Lines::new(Box::pin(lines_out), Box::pin(lines_in)),
        async move |cx| {
            let initialized = cx
                .send_request(s::InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            assert_eq!(initialized.protocol_version, ProtocolVersion::V1);
            assert!(initialized.agent_capabilities.load_session);
            let session = cx
                .send_request(s::NewSessionRequest::new(workspace))
                .block_task()
                .await?;
            let result = cx
                .send_request(s::PromptRequest::new(
                    session.session_id,
                    vec![s::ContentBlock::Text(s::TextContent::new(
                        "request both writes",
                    ))],
                ))
                .block_task()
                .await?;
            assert_eq!(result.stop_reason, s::StopReason::EndTurn);
            Ok(())
        },
    );
    tokio::time::timeout(WAIT, conversation)
        .await
        .expect("official ACP WSS conversation deadline")
        .unwrap();
    assert!(!setup.workspace().join("denied.txt").exists());
    assert_eq!(
        std::fs::read_to_string(setup.workspace().join("allowed.txt")).unwrap(),
        "yes"
    );
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        [
            "write_file denied.txt",
            "reject",
            "write_file allowed.txt",
            "allow",
            "stream ",
            "complete"
        ]
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 3);
    service.stop().await;
}

#[tokio::test]
async fn disconnect_reaps_owned_mcp_group_while_listener_keeps_serving() {
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("notes");
    std::fs::create_dir(&notes).unwrap();
    let provider = start(vec![
        ok(calls_body(&[(
            "select",
            "mcp_discover",
            r#"{"tool":"mcp__op__spawn_child"}"#,
        )])),
        ok(calls_body(&[("start", "mcp__op__spawn_child", "{}")])),
    ])
    .await;
    let root = dir.path().canonicalize().unwrap();
    let mut setup = Setup::new(&root, &provider.url);
    let mcp = format!(
        "[[mcp_servers]]\nname = \"op\"\ntransport = \"stdio\"\ncommand = \"{}\"\ndefault_approval = \"allow\"\n[mcp_servers.env]\nMCPT_DIR = \"{}\"\n",
        mcp_example_bin().display(), notes.display(),
    );
    setup.extra_toml = &mcp;
    let service = Service::start(&setup, None).await;
    let mut peer = service.peer().await;
    peer.init().await;
    let sid = peer.new_session(&setup.workspace()).await;
    peer.send(prompt(3, &sid, "start the synthetic tool")).await;
    let pids: Vec<i32> = tokio::time::timeout(WAIT, async {
        loop {
            let pids: Vec<i32> = ["server.pid", "grandchild.pid"]
                .iter()
                .filter_map(|name| {
                    std::fs::read_to_string(notes.join(name))
                        .ok()?
                        .trim()
                        .parse()
                        .ok()
                })
                .collect();
            if pids.len() == 2 {
                break pids;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("owned MCP process group did not start");
    assert!(pids
        .iter()
        .all(|pid| process_state(*pid).is_some_and(live_state)));
    drop(peer);

    // Reattach via a different live socket to the identical session while
    // the listener is still running rather than relying on process exit.
    let mut next = service.peer().await;
    next.init().await;
    tokio::time::timeout(WAIT, async {
        let mut id = 2;
        loop {
            let result = next
                .call(
                    id,
                    "session/resume",
                    json!({
                        "sessionId":sid,"cwd":setup.workspace(),"mcpServers":[]
                    }),
                )
                .await;
            if result.get("result").is_some() {
                break;
            }
            assert_eq!(
                result["error"]["message"],
                "session is attached to another ACP connection"
            );
            id += 1;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("MCP attachment cleanup deadline");
    assert!(
        pids.iter()
            .all(|pid| !process_state(*pid).is_some_and(live_state)),
        "{pids:?}"
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
    let journal = records(&setup, &sid);
    assert!(journal
        .iter()
        .any(|record| record["kind"] == "run_finished" && record["status"] == "cancelled"));
    let result = next
        .call(
            500,
            "session/prompt",
            json!({
                "sessionId":sid,"prompt":[{"type":"text","text":"/retry"}]
            }),
        )
        .await;
    assert!(result["error"]["message"]
        .as_str()
        .unwrap()
        .contains("receipt-backed Workboard goal"));
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
    service.stop().await;
}

#[tokio::test]
async fn local_skill_picker_never_exposes_or_accepts_selections_over_websocket() {
    let dir = tempfile::tempdir().unwrap();
    let provider = start(vec![]).await;
    let root = dir.path().canonicalize().unwrap();
    let package = root.join("skills/dispatch");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(
        package.join("SKILL.md"),
        "---\nname: dispatch\ndescription: Receipt\ndisable-model-invocation: true\n---\nPrivate\n",
    )
    .unwrap();
    let mut setup = Setup::new(&root, &provider.url);
    setup.extra_toml =
        "[acp]\nlocal_skill_picker=true\n[skills]\nroots=[{path='skills',format='openclaw'}]\n";
    let service = Service::start(&setup, None).await;
    let mut peer = service.peer().await;
    peer.call(
        1,
        "initialize",
        json!({"protocolVersion":1, "clientCapabilities":{"session":{"configOptions":{}}}}),
    )
    .await;
    let session = peer
        .call(
            2,
            "session/new",
            json!({"cwd":setup.workspace(),"mcpServers":[]}),
        )
        .await;
    assert!(session["result"]["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|option| option["id"] != "local-skill-once"));
    assert!(!session.to_string().contains("dispatch"));
    let refused = peer.call(3, "session/set_config_option",json!({
        "sessionId":session["result"]["sessionId"],"configId":"local-skill-once","value":"none"
    })).await;
    assert_eq!(refused["error"]["code"], -32602);
    drop(peer);
    service.stop().await;
}
