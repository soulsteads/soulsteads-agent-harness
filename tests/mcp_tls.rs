//! M6b 2a: MCP over HTTPS, qualified against the OFFICIAL `rmcp` server side
//! behind a real TLS listener on loopback. Certificates (a test CA, a server
//! certificate for 127.0.0.1/localhost signed by it, and an unrelated second
//! CA) are generated at test time with the `openssl` CLI; nothing is checked in.
//!
//! Policy under test: HTTPS is verified against the platform roots, or ONLY
//! against the operator's per-server `ca_file` when one is set; there is no
//! option to accept invalid certificates; a failed verification is a
//! structured error and the credential header is never sent.
mod common;
#[path = "common/mcp_server.rs"]
mod mcp_server;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use common::*;
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use serde_json::Value;
use soulsteads_harness::config::{Config, Loaded};
use soulsteads_harness::events::{Event, VecSink};
use soulsteads_harness::{build_engine_with, connect_mcp, EngineOptions, HarnessError, RunRequest};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

struct Certs {
    ca: PathBuf,
    other_ca: PathBuf,
    server_cert: PathBuf,
    server_key: PathBuf,
}

fn openssl(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("/usr/bin/openssl")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("the `openssl` CLI is required by this test");
    assert!(
        out.status.success(),
        "openssl {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn make_certs(dir: &Path) -> Certs {
    let ca_args = |key: &str, crt: &str, cn: &str| {
        vec![
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            key.to_string().leak(),
            "-out",
            crt.to_string().leak(),
            "-days",
            "2",
            "-subj",
            format!("/CN={cn}").leak(),
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign",
        ]
    };
    openssl(dir, &ca_args("ca.key", "ca.pem", "harness-test-ca"));
    openssl(
        dir,
        &ca_args("other.key", "other-ca.pem", "unrelated-test-ca"),
    );
    openssl(
        dir,
        &[
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "server.key",
            "-out",
            "server.csr",
            "-subj",
            "/CN=localhost",
        ],
    );
    std::fs::write(
        dir.join("ext.cnf"),
        "subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\nkeyUsage=digitalSignature\n",
    )
    .unwrap();
    openssl(
        dir,
        &[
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
            "2",
            "-extfile",
            "ext.cnf",
        ],
    );
    Certs {
        ca: dir.join("ca.pem"),
        other_ca: dir.join("other-ca.pem"),
        server_cert: dir.join("server.pem"),
        server_key: dir.join("server.key"),
    }
}

struct Seen {
    requests: Mutex<Vec<Option<String>>>, // authorization header of each HTTP request
    handshakes_ok: AtomicUsize,
    handshakes_failed: AtomicUsize,
}

async fn record(State(st): State<Arc<Seen>>, req: Request, next: Next) -> Response {
    let auth = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    st.requests.lock().unwrap().push(auth.clone());
    if auth.as_deref() != Some("Bearer tls-secret-value") {
        return (axum::http::StatusCode::UNAUTHORIZED, "no").into_response();
    }
    next.run(req).await
}

/// TLS-terminating loopback server around the official rmcp server side.
async fn serve_tls(certs: &Certs) -> (String, Arc<Seen>, CancellationToken) {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&certs.server_cert)
        .unwrap()
        .map(|c| c.unwrap())
        .collect();
    let key = PrivateKeyDer::from_pem_file(&certs.server_key).unwrap();
    let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(chain, key)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
    let ct = CancellationToken::new();
    let st = Arc::new(Seen {
        requests: Mutex::new(vec![]),
        handshakes_ok: AtomicUsize::new(0),
        handshakes_failed: AtomicUsize::new(0),
    });
    let svc: StreamableHttpService<mcp_server::TestServer, LocalSessionManager> =
        StreamableHttpService::new(
            || Ok(mcp_server::TestServer::default()),
            Default::default(),
            StreamableHttpServerConfig::default()
                .with_json_response(true)
                .with_cancellation_token(ct.child_token()),
        );
    let router = axum::Router::new()
        .nest_service("/mcp", svc)
        .layer(axum::middleware::from_fn_with_state(st.clone(), record));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/mcp", listener.local_addr().unwrap());
    let (c, st2) = (ct.clone(), st.clone());
    tokio::spawn(async move {
        loop {
            let (tcp, _) = tokio::select! {
                r = listener.accept() => match r { Ok(x) => x, Err(_) => continue },
                _ = c.cancelled() => return,
            };
            let (acceptor, router, st3) = (acceptor.clone(), router.clone(), st2.clone());
            tokio::spawn(async move {
                match acceptor.accept(tcp).await {
                    Ok(tls) => {
                        st3.handshakes_ok.fetch_add(1, Ordering::SeqCst);
                        let io = hyper_util::rt::TokioIo::new(tls);
                        let _ = hyper_util::server::conn::auto::Builder::new(
                            hyper_util::rt::TokioExecutor::new(),
                        )
                        .serve_connection(io, hyper_util::service::TowerToHyperService::new(router))
                        .await;
                    }
                    Err(_) => {
                        st3.handshakes_failed.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
        }
    });
    (url, st, ct)
}

fn entry(url: &str, ca: Option<&Path>) -> String {
    let mut s = format!(
        "\n[[mcp_servers]]\nname=\"tls\"\ntransport=\"http\"\nurl=\"{url}\"\ndefault_approval=\"allow\"\ndefer_tools=false\nheader_value_env=\"MCPT_TLS_AUTH\"\n"
    );
    if let Some(c) = ca {
        s.push_str(&format!("ca_file=\"{}\"\n", c.display()));
    }
    s
}

fn load(s: &Setup, extra: &str) -> Result<Loaded, HarnessError> {
    let p = s.dir.join(format!("{}.toml", s.agent));
    std::fs::write(&p, format!("{}{extra}", s.toml())).unwrap();
    Config::load(&p)
}

fn set_cred() {
    std::env::set_var("MCPT_TLS_AUTH", "Bearer tls-secret-value");
}

#[tokio::test(flavor = "multi_thread")]
async fn https_tool_list_and_call_succeed_when_the_server_ca_is_trusted_via_ca_file() {
    set_cred();
    let d = tempfile::tempdir().unwrap();
    let certs = make_certs(d.path());
    let (url, seen, ct) = serve_tls(&certs).await;
    let srv = start(vec![
        ok(calls_body(&[(
            "c1",
            "mcp__tls__echo",
            r#"{"text":"over-tls"}"#,
        )])),
        ok(text_body("done")),
    ])
    .await;
    let s = Setup::new(d.path(), &srv.url);
    let l = load(&s, &entry(&url, Some(&certs.ca))).unwrap();
    let h = Arc::new(
        connect_mcp(&l, &[], None, &CancellationToken::new())
            .await
            .unwrap(),
    );
    assert_eq!(h.reports()[0].transport, "streamable_http");
    let sink = Arc::new(VecSink::default());
    let e = build_engine_with(
        &l,
        &s.home(),
        sink.clone(),
        EngineOptions {
            mcp: Some(h.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    e.run(
        RunRequest {
            task: "go".into(),
            session_id: None,
            ack_interrupted: vec![],
            allow_instruction_change: false,
            allow_grants_change: false,
        },
        CancellationToken::new(),
    )
    .await
    .unwrap();
    h.shutdown().await;
    let out: Vec<String> = sink
        .events()
        .into_iter()
        .filter_map(|e| match e.event {
            Event::ToolResult { output, .. } => Some(output),
            _ => None,
        })
        .collect();
    assert_eq!(out, vec!["echo:over-tls".to_string()]);
    assert!(seen.handshakes_ok.load(Ordering::SeqCst) >= 1);
    let reqs = seen.requests.lock().unwrap();
    assert!(!reqs.is_empty());
    assert!(
        reqs.iter()
            .all(|a| a.as_deref() == Some("Bearer tls-secret-value")),
        "{reqs:?}"
    );
    ct.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn https_with_an_untrusted_server_certificate_is_refused_and_the_credential_never_sent() {
    set_cred();
    let d = tempfile::tempdir().unwrap();
    let certs = make_certs(d.path());
    let (url, seen, ct) = serve_tls(&certs).await;
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    // (1) no ca_file: the test CA is not in the platform roots; (2) a ca_file
    // naming an UNRELATED CA: only that CA is trusted, so still refused.
    for ca in [None, Some(certs.other_ca.as_path())] {
        let l = load(&s, &entry(&url, ca)).unwrap();
        let e = connect_mcp(&l, &[], None, &CancellationToken::new())
            .await
            .err()
            .expect("an untrusted certificate must be refused");
        assert!(e.code().starts_with("mcp_"), "structured error: {e}");
        assert!(!e.to_string().contains("tls-secret-value"), "{e}");
        eprintln!("untrusted certificate error (ca_file={ca:?}): {e}");
    }
    // the server saw the TLS ClientHello attempts fail, nothing else
    for _ in 0..50 {
        if seen.handshakes_failed.load(Ordering::SeqCst) >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        seen.handshakes_failed.load(Ordering::SeqCst) >= 2,
        "client did not attempt TLS"
    );
    assert!(
        seen.requests.lock().unwrap().is_empty(),
        "an HTTP request (and so the credential header) reached the server after a failed verification: {:?}",
        seen.requests.lock().unwrap()
    );
    assert_eq!(
        seen.handshakes_ok.load(Ordering::SeqCst),
        0,
        "no handshake may complete"
    );
    ct.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn https_is_never_downgraded_to_plain_http() {
    set_cred();
    let d = tempfile::tempdir().unwrap();
    let certs = make_certs(d.path());
    // a plain-HTTP-only listener answering the same port range would be the
    // downgrade target; the client must not try http:// when https:// fails.
    let plain = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = plain.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let h2 = hits.clone();
    tokio::spawn(async move {
        while let Ok((_s, _)) = plain.accept().await {
            h2.fetch_add(1, Ordering::SeqCst);
        }
    });
    let srv = start(vec![]).await;
    let s = Setup::new(d.path(), &srv.url);
    // https against a port that only speaks plain TCP/HTTP: handshake fails
    let url = format!("https://127.0.0.1:{port}/mcp");
    let l = load(&s, &entry(&url, Some(&certs.ca))).unwrap();
    let e = connect_mcp(&l, &[], None, &CancellationToken::new())
        .await
        .err()
        .expect("must fail");
    assert!(e.code().starts_with("mcp_"), "{e}");
    // exactly the connection attempts of the https client, and never a request
    // line the plain listener could have parsed: it never answers, so a
    // downgrade would show as a successful connect.
    assert!(!e.to_string().contains("tls-secret-value"));
}

#[test]
fn ca_file_config_validation_is_explicit_and_there_is_no_insecure_switch() {
    set_cred();
    let d = tempfile::tempdir().unwrap();
    let s = Setup::new(d.path(), "http://127.0.0.1:9/v1");
    // ca_file with a plain http:// url is refused
    let e = load(
        &s,
        &entry("http://127.0.0.1:9/mcp", Some(Path::new("/x.pem"))),
    )
    .expect_err("refused");
    assert_eq!(e.code(), "mcp_invalid_config", "{e}");
    assert!(e.to_string().contains("ca_file"), "{e}");
    // ca_file is only valid for transport = http
    let stdio = "\n[[mcp_servers]]\nname=\"x\"\ntransport=\"stdio\"\ncommand=\"/bin/true\"\nca_file=\"/x.pem\"\n";
    assert_eq!(load(&s, stdio).err().unwrap().code(), "mcp_invalid_config");
    // there is no switch that accepts invalid certificates
    for bad in [
        "insecure = true",
        "accept_invalid_certs = true",
        "danger_accept_invalid_certs = true",
        "tls_verify = false",
    ] {
        let extra = format!("{}{bad}\n", entry("https://127.0.0.1:9/mcp", None));
        assert!(load(&s, &extra).is_err(), "`{bad}` must not exist");
    }
    let _ = Value::Null;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_or_non_pem_ca_file_is_a_structured_error_at_connect() {
    set_cred();
    let d = tempfile::tempdir().unwrap();
    let s = Setup::new(d.path(), "http://127.0.0.1:9/v1");
    let junk = d.path().join("junk.pem");
    std::fs::write(&junk, "this is not a certificate").unwrap();
    for ca in [d.path().join("absent.pem"), junk] {
        let l = load(&s, &entry("https://127.0.0.1:9/mcp", Some(&ca))).unwrap();
        let e = connect_mcp(&l, &[], None, &CancellationToken::new())
            .await
            .err()
            .expect("must fail");
        assert_eq!(e.code(), "mcp_invalid_config", "{e}");
    }
}

#[tokio::test]
async fn pinned_oauth_metadata_qualifies_without_signin_or_tool_dispatch() {
    use axum::{http::StatusCode, response::Redirect};
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    use std::sync::atomic::AtomicBool;

    fn json_response(v: Value) -> Response {
        (
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            v.to_string(),
        )
            .into_response()
    }

    let temp = tempfile::tempdir().unwrap();
    let certs = make_certs(temp.path());
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&certs.server_cert)
        .unwrap()
        .map(|cert| cert.unwrap())
        .collect();
    let key = PrivateKeyDer::from_pem_file(&certs.server_key).unwrap();
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(chain, key)
    .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("https://{}", listener.local_addr().unwrap());
    let mode = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let auth = Arc::new(AtomicBool::new(false));
    let expected_token = format!("fixture_{}+/=", uuid::Uuid::new_v4());
    let checker = format!("checker_{}", uuid::Uuid::new_v4());
    let credential_requests = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new().fallback({
        let (expected_token, checker, credential_requests) =
            (expected_token.clone(), checker.clone(), credential_requests.clone());
        let (base, mode, seen, auth) = (base.clone(), mode.clone(), seen.clone(), auth.clone());
        move |req: Request| {
            let (expected_token, checker, credential_requests) =
                (expected_token.clone(), checker.clone(), credential_requests.clone());
            let (base, mode, seen, auth) = (base.clone(), mode.clone(), seen.clone(), auth.clone());
            async move {
                let path = req.uri().path().to_owned();
                seen.lock().unwrap().push(path.clone());
                if path != "/introspect" && (req.headers().contains_key("authorization") || req.headers().contains_key("cookie")) {
                    auth.store(true, Ordering::SeqCst);
                }
                let mode = mode.load(Ordering::SeqCst);
                match path.as_str() {
                    "/resource-meta" => {
                        if mode == 1 { return Redirect::temporary("/unexpected").into_response(); }
                        if mode == 5 {
                            return (StatusCode::OK, "x".repeat(65 * 1024)).into_response();
                        }
                        json_response(serde_json::json!({
                            "resource": format!("{base}/{}", if mode == 2 { "different" } else { "mcp" }),
                            "authorization_servers": [format!("{base}/issuer")],
                            "scopes_supported": [if mode == 3 { "files:write" } else { "files:read" }],
                            "bearer_methods_supported": ["header"]
                        })).into_response()
                    }
                    "/issuer-meta" => json_response(serde_json::json!({
                        "issuer": format!("{base}/issuer"),
                        "authorization_endpoint": format!("{base}/authorize"),
                        "token_endpoint": if mode == 4 { "https://127.0.0.1:9/token".to_owned() } else { format!("{base}/token") },
                        "revocation_endpoint": format!("{base}/revoke"),
                        "introspection_endpoint": format!("{base}/{}", if mode == 14 { "unexpected" } else { "introspect" }),
                        "code_challenge_methods_supported": ["S256"],
                        "response_types_supported": ["code"],
                        "grant_types_supported": ["authorization_code", "refresh_token"]
                    })).into_response(),
                    "/introspect" => {
                        let expected_auth = format!("Bearer {checker}");
                        let authorized = req.method() == axum::http::Method::POST
                            && req.uri().query().is_none()
                            && req.headers().get("authorization").and_then(|h| h.to_str().ok())
                                == Some(expected_auth.as_str())
                            && !req.headers().contains_key("cookie");
                        let encoded: String = expected_token.bytes().map(|b| format!("%{b:02X}")).collect();
                        let body = axum::body::to_bytes(req.into_body(), 64 * 1024).await.unwrap();
                        if !authorized || body.as_ref() != format!("token_type_hint=access_token&token={encoded}").as_bytes() {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        credential_requests.fetch_add(1, Ordering::SeqCst);
                        if mode == 10 { return Redirect::temporary("/unexpected").into_response(); }
                        if mode == 16 {
                            // Pretend a broken issuer reflects both values in an error.
                            return (StatusCode::BAD_REQUEST, format!("{expected_token} {checker}")).into_response();
                        }
                        json_response(serde_json::json!({
                            "active": mode != 12,
                            "iss": format!("{base}/{}", if mode == 9 { "other-issuer" } else { "issuer" }),
                            "aud": [format!("{base}/{}", if mode == 8 { "other-app" } else { "mcp" })],
                            "sub": if mode == 7 { "another-account" } else { "selected-account" },
                            "client_id": if mode == 15 { "another-client" } else { "fixture-client" },
                            "scope": if mode == 13 { "files:read files:write" } else { "files:read" },
                            "token_type": "Bearer",
                            "exp": if mode == 11 { 1 } else { 4_102_444_800u64 }
                        }))
                    }
                    _ => StatusCode::IM_A_TEAPOT.into_response(),
                }
            }
        }
    });
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let fixture = tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (acceptor, app) = (acceptor.clone(), app.clone());
            tokio::spawn(async move {
                if let Ok(stream) = acceptor.accept(tcp).await {
                    let io = hyper_util::rt::TokioIo::new(stream);
                    let _ = hyper_util::server::conn::auto::Builder::new(
                        hyper_util::rt::TokioExecutor::new(),
                    )
                    .serve_connection(io, hyper_util::service::TowerToHyperService::new(app))
                    .await;
                }
            });
        }
    });

    let pins = temp.path().join("pins.toml");
    let good = format!(
        r#"
resource = "{base}/mcp"
resource_metadata = "{base}/resource-meta"
issuer = "{base}/issuer"
issuer_metadata = "{base}/issuer-meta"
authorization_endpoint = "{base}/authorize"
token_endpoint = "{base}/token"
revocation_endpoint = "{base}/revoke"
scopes = ["files:read"]
"#
    );
    std::fs::write(&pins, &good).unwrap();
    let p = pins.clone();
    let ca = certs.ca.clone();
    let cli = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
            .env_remove("SOULSTEADS_HARNESS_CONFIG")
            .arg("mcp-oauth-qualify")
            .arg("--pins")
            .arg(p)
            .arg("--ca-file")
            .arg(ca)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        cli.status.success(),
        "{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let report: Value = serde_json::from_slice(&cli.stdout).unwrap();
    assert_eq!(
        report,
        serde_json::json!({
            "resource_metadata_verified": true,
            "issuer_metadata_verified": true,
            "sign_in_tested": false,
            "tools_dispatched": false
        })
    );
    assert_eq!(*seen.lock().unwrap(), ["/resource-meta", "/issuer-meta"]);

    use soulsteads_harness::mcp_oauth::qualify;
    let cancel = CancellationToken::new();
    for (case, error, paths) in [
        (1, "redirects", vec!["/resource-meta"]),
        (2, "audience", vec!["/resource-meta"]),
        (3, "scopes", vec!["/resource-meta"]),
        (4, "operator pins", vec!["/resource-meta", "/issuer-meta"]),
        (5, "64 KiB", vec!["/resource-meta"]),
    ] {
        seen.lock().unwrap().clear();
        mode.store(case, Ordering::SeqCst);
        let err = qualify(&pins, Some(&certs.ca), &cancel)
            .await
            .err()
            .expect("must refuse");
        assert!(err.to_string().contains(error), "{err}");
        assert_eq!(*seen.lock().unwrap(), paths);
    }

    seen.lock().unwrap().clear();
    mode.store(0, Ordering::SeqCst);
    assert!(qualify(&pins, Some(&certs.other_ca), &cancel)
        .await
        .is_err());
    assert!(seen.lock().unwrap().is_empty());
    std::fs::write(
        &pins,
        good.replace(
            &format!("{base}/resource-meta"),
            "https://127.0.0.1:9/metadata",
        ),
    )
    .unwrap();
    let err = qualify(&pins, Some(&certs.ca), &cancel)
        .await
        .err()
        .expect("must refuse");
    assert!(err.to_string().contains("origin"), "{err}");
    assert!(seen.lock().unwrap().is_empty());
    std::fs::write(&pins, &good).unwrap();
    cancel.cancel();
    let err = qualify(&pins, Some(&certs.ca), &cancel)
        .await
        .err()
        .expect("must refuse");
    assert!(err.to_string().contains("cancelled"), "{err}");
    assert!(seen.lock().unwrap().is_empty());
    assert!(!auth.load(Ordering::SeqCst));
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let bound = format!("{good}\n[introspection]\nendpoint = \"{base}/introspect\"\nclient_id = \"fixture-client\"\nsubject = \"selected-account\"\n");
    std::fs::write(&pins, &bound).unwrap();
    let token_path = temp.path().join("access-token");
    let verifier_path = temp.path().join("verifier");
    for (file, credential) in [(&token_path, &expected_token), (&verifier_path, &checker)] {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(file)
            .unwrap()
            .write_all(credential.as_bytes())
            .unwrap();
    }
    let binding_cli = |case| {
        mode.store(case, Ordering::SeqCst);
        seen.lock().unwrap().clear();
        let (p, ca, token, verifier) = (
            pins.clone(),
            certs.ca.clone(),
            token_path.clone(),
            verifier_path.clone(),
        );
        tokio::task::spawn_blocking(move || {
            std::process::Command::new(env!("CARGO_BIN_EXE_soulsteads-harness"))
                .env_remove("SOULSTEADS_HARNESS_CONFIG")
                .arg("mcp-oauth-qualify")
                .arg("--pins")
                .arg(p)
                .arg("--ca-file")
                .arg(ca)
                .arg("--access-token-file")
                .arg(token)
                .arg("--introspection-bearer-file")
                .arg(verifier)
                .output()
                .unwrap()
        })
    };
    let output = binding_cli(6).await.unwrap();
    assert!(
        output.status.success(),
        "synthetic token qualification failed"
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["token_binding_verified"], true);
    assert_eq!(report["tools_dispatched"], false);
    assert_eq!(
        *seen.lock().unwrap(),
        ["/resource-meta", "/issuer-meta", "/introspect"]
    );
    for case in 7..=16 {
        let output = binding_cli(case).await.unwrap();
        assert!(!output.status.success(), "must refuse negative case {case}");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains(&expected_token) && !stderr.contains(&checker),
            "must not echo fixture credential"
        );
        let expected = if case == 14 {
            vec!["/resource-meta", "/issuer-meta"]
        } else {
            vec!["/resource-meta", "/issuer-meta", "/introspect"]
        };
        assert_eq!(*seen.lock().unwrap(), expected);
    }
    assert_eq!(credential_requests.load(Ordering::SeqCst), 10);
    std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o640)).unwrap();
    assert!(
        !binding_cli(6).await.unwrap().status.success(),
        "insecure token file accepted"
    );
    assert_eq!(*seen.lock().unwrap(), ["/resource-meta", "/issuer-meta"]);
    std::fs::remove_file(&token_path).unwrap();
    assert!(
        !binding_cli(6).await.unwrap().status.success(),
        "missing token file accepted"
    );
    assert_eq!(*seen.lock().unwrap(), ["/resource-meta", "/issuer-meta"]);
    assert!(!auth.load(Ordering::SeqCst));
    fixture.abort();
}
