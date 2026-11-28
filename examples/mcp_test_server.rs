//! Test-only MCP server (official `rmcp` server side) over stdio. Not part of
//! the product; built by `cargo test` for the MCP client tests.
#[path = "../tests/common/mcp_server.rs"]
mod mcp_server;

use rmcp::ServiceExt;

#[tokio::main]
async fn main() {
    let svc = mcp_server::TestServer::from_env()
        .serve(rmcp::transport::stdio())
        .await
        .expect("serve");
    let _ = svc.waiting().await;
}
