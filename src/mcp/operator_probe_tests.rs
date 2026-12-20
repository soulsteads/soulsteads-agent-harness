use super::{probe_operator_read_only, Limits};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ErrorData, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use rmcp::ServerHandler;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const SAMPLE_TOOL: &str = "sample_status";

#[derive(Clone, Copy)]
enum Catalog {
    Small,
    TooMany,
    WideSchema,
}

#[derive(Clone)]
struct Fixture {
    catalog: Catalog,
    lists: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
}

impl ServerHandler for Fixture {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        let mut schema = json!({"type":"object", "properties":{}, "additionalProperties":false});
        let limits = Limits::default();
        if matches!(self.catalog, Catalog::WideSchema) {
            schema["description"] = json!("x".repeat(limits.mcp_max_schema_bytes));
        }
        let mut selected = Tool::new(
            SAMPLE_TOOL,
            "Report disposable fixture status",
            Arc::new(schema.as_object().unwrap().clone()),
        );
        selected.annotations = Some(ToolAnnotations::from_raw(
            None,
            Some(true),
            None,
            None,
            Some(false),
        ));
        let tools = if matches!(self.catalog, Catalog::TooMany) {
            let mut tools = vec![selected.clone()];
            for n in 0..limits.mcp_max_tools_per_server {
                let mut extra = selected.clone();
                extra.name = format!("sample_{n}").into();
                tools.push(extra);
            }
            tools
        } else {
            vec![selected]
        };
        let mut page = ListToolsResult::with_all_items(tools);
        if matches!(self.catalog, Catalog::TooMany) {
            if request.and_then(|params| params.cursor).is_none() {
                page.next_cursor = Some("second-page".into());
            } else {
                page.tools.truncate(1);
                page.tools[0].name = "sample_last".into();
            }
        }
        Ok(page)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        assert_eq!(request.name.as_ref(), SAMPLE_TOOL);
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(CallToolResponse::Complete(CallToolResult::success(vec![])))
    }
}

async fn check_catalog(catalog: Catalog, allowed: bool) {
    let server = Fixture {
        catalog,
        lists: Arc::default(),
        calls: Arc::default(),
    };
    let (lists, calls) = (server.lists.clone(), server.calls.clone());
    let scope = CancellationToken::new();
    let service: StreamableHttpService<Fixture, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(server.clone()),
        Default::default(),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_cancellation_token(scope.child_token()),
    );
    let router = axum::Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    let shutdown = scope.clone();
    let task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
            .unwrap();
    });
    let mut attestations = 0;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let outcome = probe_operator_read_only(client, &endpoint, "fixture-only", SAMPLE_TOOL, || {
        attestations += 1;
        std::future::ready(Ok(()))
    })
    .await;
    scope.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        lists.load(Ordering::SeqCst),
        1,
        "the peer must serve its catalog"
    );
    assert_eq!(
        (outcome.is_ok(), attestations, calls.load(Ordering::SeqCst)),
        (allowed, usize::from(allowed), usize::from(allowed))
    );
}

#[tokio::test]
async fn operator_probe_accepts_bounded_read_only_catalog() {
    check_catalog(Catalog::Small, true).await;
}

#[tokio::test]
async fn operator_probe_rejects_excess_catalog_before_attestation_or_dispatch() {
    check_catalog(Catalog::TooMany, false).await;
}

#[tokio::test]
async fn operator_probe_rejects_wide_schema_before_attestation_or_dispatch() {
    check_catalog(Catalog::WideSchema, false).await;
}
