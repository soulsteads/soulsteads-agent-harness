//! Test-only MCP server (official `rmcp` server side) over Streamable HTTP on
//! loopback. `MCPT_PORT` selects the port (default 0 = ephemeral); the bound URL
//! is printed on stdout. Not part of the product.
#[path = "../tests/common/mcp_server.rs"]
mod mcp_server;

use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};

#[tokio::main]
async fn main() {
    let server = mcp_server::TestServer::from_env();
    let ct = tokio_util::sync::CancellationToken::new();
    let svc: StreamableHttpService<mcp_server::TestServer, LocalSessionManager> =
        StreamableHttpService::new(
            move || Ok(server.clone()),
            Default::default(),
            StreamableHttpServerConfig::default()
                .with_legacy_session_mode(false)
                .with_json_response(true)
                .with_cancellation_token(ct.child_token()),
        );
    let router = axum::Router::new().nest_service("/mcp", svc);
    let port: u16 = std::env::var("MCPT_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind");
    println!("http://{}/mcp", listener.local_addr().unwrap());
    axum::serve(listener, router).await.expect("serve");
}
