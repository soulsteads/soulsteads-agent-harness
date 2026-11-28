//! MCP CLIENT (modelcontextprotocol.io): operator-configured (or ACP-client-
//! supplied) MCP servers whose tools join the ONE engine loop, policy gate and
//! journal as namespaced tools `mcp__<server>__<tool>`.
//!
//! This is a client only: the harness is NOT an MCP server. Protocol and
//! transports come from the official Rust SDK (`rmcp`); versions and the feature
//! matrix are in `docs/PROTOCOLS.md`.
//!
//! Trust model: everything a server sends (names, descriptions, schemas, results,
//! instructions) is untrusted model context. It never grants anything: a tool
//! runs only if the operator's per-server/per-tool mode says so, names are
//! validated and namespaced so they cannot shadow built-ins or each other, and
//! sizes are bounded. A stdio server is an arbitrary subprocess with the
//! operator's OS privileges; it is NOT sandboxed.

use crate::config::{Limits, McpServerConfig, McpSource, McpTransport};
use crate::error::HarnessError;
use crate::policy::{ApprovalMode, Policy};
use crate::tools::{Effect, Tool, ToolError, ToolOutput, ToolRegistry};
use async_trait::async_trait;
#[allow(deprecated)]
use rmcp::model::ListRootsResult;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ClientCapabilities, ClientConfig, ErrorCode,
    ErrorData, Implementation, PaginatedRequestParams, ProtocolVersion,
};
use rmcp::service::{NotificationContext, Peer, RequestContext, RoleClient, RunningService};
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{ClientHandler, ClientLifecycleMode, ClientServiceExt, ServiceError};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

pub const NAME_PREFIX: &str = "mcp__";
/// Longest model-visible tool name (the common provider limit).
pub const MAX_FULL_NAME: usize = 64;
const STDERR_TAIL: usize = 2048;

/// Protocol versions this client will talk. Anything else a server negotiates is
/// refused with `mcp_unsupported_version` (the spec says to disconnect).
pub fn accepted_versions() -> Vec<ProtocolVersion> {
    vec![ProtocolVersion::V_2026_07_28, ProtocolVersion::V_2025_11_25]
}

#[derive(Debug, Clone, Serialize)]
pub struct Rejected {
    pub name: String,
    pub reason: String,
}

/// What connecting to one server yielded. Emitted as an event on every run.
#[derive(Debug, Clone, Serialize)]
pub struct McpReport {
    pub server: String,
    pub source: &'static str,
    pub transport: &'static str,
    pub protocol_version: String,
    /// `discover` (2026-07-28 `server/discover`) or `initialize` (handshake).
    pub lifecycle: &'static str,
    pub server_name: Option<String>,
    pub server_version: Option<String>,
    pub tools_listed: usize,
    pub tools_exposed: Vec<String>,
    pub tools_rejected: Vec<Rejected>,
    /// Configured tool names the server does not offer.
    pub unknown_configured_tools: Vec<String>,
    /// sha256 over the exposed tool names and schemas, for the record only
    /// (the session pins the server CONFIGURATION, not the discovered set).
    pub tool_set_sha256: String,
}

/// Full names of tools the server offers but policy denies (never shown).
type DeniedNames = Vec<String>;

struct ToolEntry {
    full_name: String,
    server_tool: String,
    description: String,
    schema: Value,
    mode: ApprovalMode,
}

struct ProcGroup {
    pgid: i32,
    armed: AtomicBool,
}

impl ProcGroup {
    fn kill(&self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            // SAFETY: plain signal syscall to the child's own process group.
            unsafe {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
        }
    }
}

impl Drop for ProcGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

struct Handler {
    info: ClientConfig,
    tools_changed: Arc<AtomicBool>,
}

fn unsupported(what: &str) -> ErrorData {
    ErrorData::new(
        ErrorCode::METHOD_NOT_FOUND,
        format!("{what} is not supported by this client"),
        None,
    )
}

/// The client advertises NO optional capabilities (no sampling, roots or
/// elicitation), and rejects such server-initiated requests anyway.
impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        self.info.clone()
    }
    #[allow(deprecated)]
    async fn list_roots(
        &self,
        _: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, ErrorData> {
        Err(unsupported("roots/list"))
    }
    async fn create_elicitation(
        &self,
        _: rmcp::model::ElicitRequestParams,
        _: RequestContext<RoleClient>,
    ) -> Result<rmcp::model::ElicitResult, ErrorData> {
        Err(unsupported("elicitation"))
    }
    /// `tools/list_changed` is NOT acted on: the tool set (and so the model's
    /// schemas and the policy decisions) is frozen at connect time for the
    /// lifetime of the connection. The flag is only observable via
    /// [`McpHost::tools_changed`].
    async fn on_tool_list_changed(&self, _: NotificationContext<RoleClient>) {
        self.tools_changed.store(true, Ordering::SeqCst);
    }
}

struct Server {
    #[allow(dead_code)]
    name: String,
    service: tokio::sync::Mutex<Option<RunningService<RoleClient, Handler>>>,
    group: Option<ProcGroup>,
    tools: Vec<ToolEntry>,
    denied: DeniedNames,
    report: McpReport,
    identity: String,
    tools_changed: Arc<AtomicBool>,
    peer: Peer<RoleClient>,
}

/// All MCP connections of one agent (CLI run) or one ACP session.
pub struct McpHost {
    servers: Vec<Server>,
    limits: Limits,
}

fn validate_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_FULL_NAME
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn truncate_utf8(s: &str, max: usize) -> (String, bool) {
    if s.len() <= max {
        return (s.to_string(), false);
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_string(), true)
}

fn mode_for(cfg: &McpServerConfig, tool: &str) -> ApprovalMode {
    match cfg.source {
        // A client can extend the tool set, so it never gets `allow`: every
        // tool of a client-supplied server asks.
        McpSource::AcpClient => ApprovalMode::Ask,
        McpSource::Operator => cfg.tools.get(tool).copied().unwrap_or(cfg.default_approval),
    }
}

async fn drain_stderr(mut err: tokio::process::ChildStderr, tail: Arc<Mutex<VecDeque<u8>>>) {
    let mut buf = [0u8; 1024];
    loop {
        match err.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                let mut t = tail.lock().unwrap();
                t.extend(&buf[..n]);
                while t.len() > STDERR_TAIL {
                    t.pop_front();
                }
            }
        }
    }
}

fn tail_text(tail: &Arc<Mutex<VecDeque<u8>>>) -> String {
    let t = tail.lock().unwrap();
    let bytes: Vec<u8> = t.iter().copied().collect();
    let s = String::from_utf8_lossy(&bytes);
    let s: String = s
        .chars()
        .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
        .collect();
    let s = s.trim();
    if s.is_empty() {
        String::new()
    } else {
        format!("; server stderr (tail): {s}")
    }
}

fn client_info() -> ClientConfig {
    ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("soulsteads-harness", env!("CARGO_PKG_VERSION")),
    )
}

fn lifecycle() -> ClientLifecycleMode {
    ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        legacy_version: Some(ProtocolVersion::V_2025_11_25),
    }
}

impl McpHost {
    pub fn empty(limits: &Limits) -> Self {
        Self {
            servers: vec![],
            limits: limits.clone(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// Start every server, handshake, and list its tools. Any failure shuts down
    /// what was already started and returns a structured error (fail closed).
    /// `cwd` of each stdio config must already be resolved to an absolute path.
    pub async fn connect(
        configs: &[McpServerConfig],
        limits: &Limits,
        cancel: &CancellationToken,
    ) -> Result<McpHost, HarnessError> {
        let mut host = McpHost::empty(limits);
        let mut seen = BTreeSet::new();
        for c in configs {
            c.validate()?;
            if !seen.insert(c.name.clone()) {
                host.shutdown().await;
                return Err(HarnessError::mcp(
                    &c.name,
                    "mcp_invalid_config",
                    "duplicate mcp server name",
                ));
            }
            let timeout = Duration::from_secs(limits.mcp_connect_timeout_secs);
            let r = tokio::select! {
                _ = cancel.cancelled() => Err(HarnessError::mcp(&c.name, "mcp_connect_failed", "cancelled while connecting")),
                r = tokio::time::timeout(timeout, connect_one(c, limits)) => match r {
                    Ok(r) => r,
                    Err(_) => Err(HarnessError::mcp(&c.name, "mcp_connect_failed",
                        format!("no usable handshake and tool list within {}s (limits.mcp_connect_timeout_secs)", timeout.as_secs()))),
                },
            };
            match r {
                Ok(s) => host.servers.push(s),
                Err(e) => {
                    host.shutdown().await;
                    return Err(e);
                }
            }
        }
        Ok(host)
    }

    /// `mcp_server:<name>:<source>@<sha256>` per server: part of the session's
    /// pinned grants identity.
    pub fn identities(&self) -> Vec<String> {
        self.servers.iter().map(|s| s.identity.clone()).collect()
    }

    pub fn reports(&self) -> Vec<McpReport> {
        self.servers.iter().map(|s| s.report.clone()).collect()
    }

    /// True if any server announced `tools/list_changed` (not acted on).
    pub fn tools_changed(&self) -> bool {
        self.servers
            .iter()
            .any(|s| s.tools_changed.load(Ordering::SeqCst))
    }

    /// Add the exposed MCP tools to the registry and the per-tool decisions to
    /// the policy.
    pub fn register_into(&self, registry: &mut ToolRegistry, policy: &mut Policy) {
        for s in &self.servers {
            policy.denied_by_policy.extend(s.denied.iter().cloned());
            for t in &s.tools {
                registry.register(Arc::new(McpTool {
                    full_name: t.full_name.clone(),
                    server_tool: t.server_tool.clone(),
                    description: t.description.clone(),
                    schema: t.schema.clone(),
                    peer: s.peer.clone(),
                    call_timeout: Duration::from_secs(self.limits.mcp_call_timeout_secs),
                    max_result_bytes: self.limits.mcp_max_result_bytes,
                }));
                policy.granted_tools.insert(t.full_name.clone());
                policy.approval.insert(t.full_name.clone(), t.mode);
            }
        }
    }

    /// Close every connection and make sure no child process or descendant in
    /// its process group survives. Idempotent.
    pub async fn shutdown(&self) {
        for s in &self.servers {
            let svc = s.service.lock().await.take();
            if let Some(mut svc) = svc {
                // stdio: close stdin, wait, SIGTERM, kill (rmcp); http: DELETE session.
                let _ = tokio::time::timeout(
                    Duration::from_secs(8),
                    svc.close_with_timeout(Duration::from_secs(7)),
                )
                .await;
            }
            if let Some(g) = &s.group {
                g.kill();
            }
        }
    }
}

type Started = (RunningService<RoleClient, Handler>, Option<ProcGroup>);

/// Start the transport and run the lifecycle handshake. `legacy` forces the
/// `initialize` handshake with 2025-11-25 (used for a server whose
/// `server/discover` answer lists only handshake-era versions). The error's
/// bool says a legacy retry is worthwhile.
async fn start_transport(
    cfg: &McpServerConfig,
    legacy: bool,
    changed: &Arc<AtomicBool>,
) -> Result<Started, (HarnessError, bool)> {
    let name = cfg.name.as_str();
    let mut info = client_info();
    if legacy {
        info.protocol_version = ProtocolVersion::V_2025_11_25;
    }
    let mode = if legacy {
        ClientLifecycleMode::Initialize
    } else {
        lifecycle()
    };
    let handler = Handler {
        info,
        tools_changed: changed.clone(),
    };
    let tail: Arc<Mutex<VecDeque<u8>>> = Arc::default();
    let plain = |e: HarnessError| (e, false);
    let (service, group) = match cfg.transport {
        McpTransport::Stdio => {
            let command = cfg.command.as_deref().unwrap_or_default();
            let mut cmd = tokio::process::Command::new(command);
            cmd.args(&cfg.args).env_clear();
            for var in &cfg.env_pass {
                match std::env::var(var) {
                    Ok(v) => {
                        cmd.env(var, v);
                    }
                    Err(_) => return Err(plain(HarnessError::MissingCredential(var.clone()))),
                }
            }
            for (k, v) in &cfg.env {
                cmd.env(k, v);
            }
            if let Some(cwd) = &cfg.cwd {
                cmd.current_dir(cwd);
            }
            // Own process group so the whole tree can be killed on every exit path.
            cmd.process_group(0);
            let (transport, stderr) = TokioChildProcess::builder(cmd)
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| {
                    plain(HarnessError::mcp(
                        name,
                        "mcp_spawn_failed",
                        format!("cannot start `{command}`: {e}"),
                    ))
                })?;
            let group = transport.id().map(|pid| ProcGroup {
                pgid: pid as i32,
                armed: AtomicBool::new(true),
            });
            if let Some(e) = stderr {
                tokio::spawn(drain_stderr(e, tail.clone()));
            }
            match handler.serve_with_lifecycle(transport, mode).await {
                Ok(s) => (s, group),
                Err(e) => {
                    if let Some(g) = &group {
                        g.kill();
                    }
                    return Err(map_init_error(name, e, &tail_text(&tail)));
                }
            }
        }
        McpTransport::Http => {
            crate::tls::ensure_provider();
            let url = cfg.url.as_deref().unwrap_or_default();
            let mut tcfg =
                rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(url);
            if let Some(var) = &cfg.header_value_env {
                let value = std::env::var(var)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .ok_or_else(|| plain(HarnessError::MissingCredential(var.clone())))?;
                let hname = cfg.header_name.as_deref().unwrap_or("authorization");
                let hn =
                    reqwest::header::HeaderName::from_bytes(hname.as_bytes()).map_err(|_| {
                        plain(HarnessError::mcp(
                            name,
                            "mcp_invalid_config",
                            "invalid header_name",
                        ))
                    })?;
                let mut hv = reqwest::header::HeaderValue::from_str(&value).map_err(|_| {
                    plain(HarnessError::mcp(
                        name,
                        "mcp_invalid_config",
                        format!("the value of `{var}` is not a valid HTTP header value"),
                    ))
                })?;
                hv.set_sensitive(true);
                tcfg = tcfg.custom_headers(std::collections::HashMap::from([(hn, hv)]));
            }
            let transport = match &cfg.ca_file {
                None => StreamableHttpClientTransport::from_config(tcfg),
                Some(ca) => {
                    // Trust ONLY the operator's CA bundle for this server (the
                    // platform roots are not consulted); verification stays on.
                    // Same client shape as rmcp's default (no idle pooling) but
                    // with redirects disabled outright: a redirect could carry
                    // the request to another origin.
                    let bad = |m: String| plain(HarnessError::mcp(name, "mcp_invalid_config", m));
                    let pem = read_ca_file(ca, cfg.require_single_link).map_err(bad)?;
                    let certs = reqwest::Certificate::from_pem_bundle(&pem)
                        .ok()
                        .filter(|c| !c.is_empty())
                        .ok_or_else(|| {
                            bad(format!("ca_file {} holds no PEM certificate", ca.display()))
                        })?;
                    let client = reqwest::Client::builder()
                        .pool_max_idle_per_host(0)
                        .redirect(reqwest::redirect::Policy::none())
                        .tls_certs_only(certs)
                        .build()
                        .map_err(|e| bad(format!("cannot build the TLS client: {e}")))?;
                    StreamableHttpClientTransport::with_client(client, tcfg)
                }
            };
            match handler.serve_with_lifecycle(transport, mode).await {
                Ok(s) => (s, None),
                Err(e) => return Err(map_init_error(name, e, "")),
            }
        }
    };
    Ok((service, group))
}

async fn connect_one(cfg: &McpServerConfig, limits: &Limits) -> Result<Server, HarnessError> {
    let name = cfg.name.as_str();
    let changed = Arc::new(AtomicBool::new(false));
    let (service, group) = match start_transport(cfg, false, &changed).await {
        Ok(s) => s,
        Err((_, true)) => match start_transport(cfg, true, &changed).await {
            Ok(s) => s,
            Err((e, _)) => return Err(e),
        },
        Err((e, _)) => return Err(e),
    };

    // From here any failure must tear the connection down.
    let fail = |svc: RunningService<RoleClient, Handler>, grp: Option<ProcGroup>, e| async move {
        let mut svc = svc;
        let _ = tokio::time::timeout(
            Duration::from_secs(3),
            svc.close_with_timeout(Duration::from_secs(2)),
        )
        .await;
        if let Some(g) = &grp {
            g.kill();
        }
        e
    };

    let peer = service.peer().clone();
    let Some(info) = peer.peer_info() else {
        return Err(fail(
            service,
            group,
            HarnessError::mcp(
                name,
                "mcp_handshake_failed",
                "server provided no negotiated info",
            ),
        )
        .await);
    };
    let negotiated = info.protocol_version.clone();
    if !accepted_versions().contains(&negotiated) {
        return Err(fail(
            service,
            group,
            HarnessError::mcp(
                name,
                "mcp_unsupported_version",
                format!(
                    "server negotiated protocol version `{negotiated}`; this client accepts {:?}",
                    accepted_versions()
                        .iter()
                        .map(|v| v.as_str().to_string())
                        .collect::<Vec<_>>()
                ),
            ),
        )
        .await);
    }
    let lifecycle_name = if negotiated.has_initialize() {
        "initialize"
    } else {
        "discover"
    };
    let server_name = info.server_info.as_ref().map(|i| i.name.clone());
    let server_version = info.server_info.as_ref().map(|i| i.version.clone());

    let listed = match list_all(&peer, limits).await {
        Ok(l) => l,
        Err(e) => {
            return Err(fail(
                service,
                group,
                HarnessError::mcp(name, "mcp_list_failed", e),
            )
            .await)
        }
    };
    let (tools, rejected, listed_count, denied) = build_entries(cfg, limits, listed);
    let configured_unknown: Vec<String> = {
        let offered: BTreeSet<&str> = tools
            .iter()
            .map(|t| t.server_tool.as_str())
            .chain(rejected.iter().map(|r| r.name.as_str()))
            .collect();
        cfg.tools
            .keys()
            .filter(|k| !offered.contains(k.as_str()))
            .cloned()
            .collect()
    };
    let mut h = Sha256::new();
    for t in &tools {
        h.update(t.full_name.as_bytes());
        h.update(t.schema.to_string().as_bytes());
    }
    let tool_set_sha256: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    let report = McpReport {
        server: cfg.name.clone(),
        source: match cfg.source {
            McpSource::Operator => "operator",
            McpSource::AcpClient => "acp_client",
        },
        transport: match cfg.transport {
            McpTransport::Stdio => "stdio",
            McpTransport::Http => "streamable_http",
        },
        protocol_version: negotiated.to_string(),
        lifecycle: lifecycle_name,
        server_name,
        server_version,
        tools_listed: listed_count,
        tools_exposed: tools.iter().map(|t| t.full_name.clone()).collect(),
        tools_rejected: rejected.into_iter().take(20).collect(),
        unknown_configured_tools: configured_unknown,
        tool_set_sha256,
    };
    Ok(Server {
        name: cfg.name.clone(),
        service: tokio::sync::Mutex::new(Some(service)),
        group,
        tools,
        denied,
        report,
        identity: cfg.identity(),
        tools_changed: changed,
        peer,
    })
}

/// Bounded read of a CA bundle (1 MiB), regular files only.
fn read_ca_file(path: &std::path::Path, single_link: bool) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let f = std::fs::File::open(path)
        .map_err(|e| format!("cannot read ca_file {}: {e}", path.display()))?;
    let md = f
        .metadata()
        .map_err(|e| format!("cannot read ca_file {}: {e}", path.display()))?;
    if !md.is_file() {
        return Err(format!("ca_file {} is not a regular file", path.display()));
    }
    if single_link {
        crate::config::require_single_link(&md, &format!("ca_file {}", path.display()))?;
    }
    let mut buf = Vec::new();
    f.take(1 << 20)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read ca_file {}: {e}", path.display()))?;
    Ok(buf)
}

fn map_init_error(
    name: &str,
    e: rmcp::service::ClientInitializeError,
    stderr: &str,
) -> (HarnessError, bool) {
    use rmcp::service::ClientInitializeError as E;
    if e.is_authorization_required() {
        return (HarnessError::mcp(
            name,
            "mcp_auth_unsupported",
            "the server requires authorization (HTTP 401/403); OAuth/authorization flows are not supported by this client. A static header from an env var is the only credential mechanism",
        ), false);
    }
    match &e {
        E::NoCompatibleProtocolVersion {
            server_supported, ..
        } => {
            // A server that answers `server/discover` but lists only
            // handshake-era versions: retry once with the `initialize` handshake
            // at 2025-11-25 if it lists that version.
            let retry = server_supported.contains(&ProtocolVersion::V_2025_11_25);
            (
                HarnessError::mcp(name, "mcp_unsupported_version", format!("{e}{stderr}")),
                retry,
            )
        }
        _ => (
            HarnessError::mcp(name, "mcp_handshake_failed", format!("{e}{stderr}")),
            false,
        ),
    }
}

async fn list_all(
    peer: &Peer<RoleClient>,
    limits: &Limits,
) -> Result<Vec<rmcp::model::Tool>, String> {
    let mut out = vec![];
    let mut cursor: Option<String> = None;
    for _ in 0..limits.mcp_max_list_pages {
        let page = peer
            .list_tools(Some(
                PaginatedRequestParams::default().with_cursor(cursor.take()),
            ))
            .await
            .map_err(|e| format!("tools/list failed: {e}"))?;
        out.extend(page.tools);
        match page.next_cursor {
            Some(c) if out.len() <= limits.mcp_max_tools_per_server => cursor = Some(c),
            Some(_) => return Ok(out), // already over the cap: stop paging
            None => return Ok(out),
        }
    }
    if cursor.is_some() {
        return Err(format!(
            "tools/list still paginating after {} pages (limits.mcp_max_list_pages)",
            limits.mcp_max_list_pages
        ));
    }
    Ok(out)
}

fn build_entries(
    cfg: &McpServerConfig,
    limits: &Limits,
    listed: Vec<rmcp::model::Tool>,
) -> (Vec<ToolEntry>, Vec<Rejected>, usize, DeniedNames) {
    let total = listed.len();
    let mut denied: DeniedNames = vec![];
    let mut count: BTreeMap<String, usize> = BTreeMap::new();
    for t in &listed {
        *count.entry(t.name.to_string()).or_default() += 1;
    }
    let mut entries = vec![];
    let mut rejected = vec![];
    for t in listed {
        let tname = t.name.to_string();
        let reject = |why: &str, rejected: &mut Vec<Rejected>| {
            rejected.push(Rejected {
                name: tname.chars().take(80).collect(),
                reason: why.into(),
            })
        };
        if count[&tname] > 1 {
            reject("duplicate tool name from this server", &mut rejected);
            continue;
        }
        if !validate_name(&tname) {
            reject(
                "tool name must be 1-64 chars of [A-Za-z0-9_-]",
                &mut rejected,
            );
            continue;
        }
        let full = format!("{NAME_PREFIX}{}__{tname}", cfg.name);
        if full.len() > MAX_FULL_NAME {
            reject(
                &format!("namespaced name exceeds {MAX_FULL_NAME} chars"),
                &mut rejected,
            );
            continue;
        }
        let mode = mode_for(cfg, &tname);
        // A `deny` tool (explicit or by default) is never offered to the model.
        // A call to it by name is still refused at call time ("not granted"),
        // as defence in depth.
        if mode == ApprovalMode::Deny {
            let why = if cfg.tools.contains_key(&tname) {
                "denied by `tools` policy (not shown to the model)"
            } else {
                "not configured and default_approval is deny (not shown to the model)"
            };
            reject(why, &mut rejected);
            denied.push(full);
            continue;
        }
        if entries.len() >= limits.mcp_max_tools_per_server {
            reject(
                "too many tools (limits.mcp_max_tools_per_server)",
                &mut rejected,
            );
            continue;
        }
        let schema = Value::Object((*t.input_schema).clone());
        if schema.get("type").and_then(Value::as_str) != Some("object") {
            reject(
                "inputSchema must be a JSON-Schema object with type=object",
                &mut rejected,
            );
            continue;
        }
        if schema.to_string().len() > limits.mcp_max_schema_bytes {
            reject(
                "inputSchema exceeds limits.mcp_max_schema_bytes",
                &mut rejected,
            );
            continue;
        }
        let desc_raw = t.description.as_deref().unwrap_or("");
        let (mut desc, cut) = truncate_utf8(desc_raw, limits.mcp_max_description_bytes);
        if cut {
            desc.push_str(" [description truncated]");
        }
        entries.push(ToolEntry {
            full_name: full,
            server_tool: tname,
            description: format!("[MCP server `{}`, untrusted description] {desc}", cfg.name),
            schema,
            mode,
        });
    }
    (entries, rejected, total, denied)
}

/// Map an MCP result to text for the model. Non-text content is represented by
/// an explicit placeholder, never silently dropped. Returns (is_error, text).
pub fn map_result(result: &Value, max_bytes: usize) -> (bool, String) {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut parts: Vec<String> = vec![];
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for c in items {
            let ty = c.get("type").and_then(Value::as_str).unwrap_or("?");
            parts.push(match ty {
                "text" => c.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
                "image" | "audio" => {
                    let mime = c.get("mimeType").and_then(Value::as_str).unwrap_or("unknown");
                    let n = c.get("data").and_then(Value::as_str).map_or(0, str::len);
                    format!("[{ty} content omitted: {mime}, {n} base64 chars; this client does not pass media to the model]")
                }
                "resource_link" => format!(
                    "[resource link: {} <{}>; not fetched]",
                    c.get("name").and_then(Value::as_str).unwrap_or(""),
                    c.get("uri").and_then(Value::as_str).unwrap_or("")
                ),
                "resource" => {
                    let r = c.get("resource").cloned().unwrap_or(Value::Null);
                    let uri = r.get("uri").and_then(Value::as_str).unwrap_or("");
                    match r.get("text").and_then(Value::as_str) {
                        Some(t) => format!("[embedded resource <{uri}>]\n{t}"),
                        None => format!("[embedded binary resource <{uri}> omitted]"),
                    }
                }
                other => format!("[unsupported content type `{}` omitted]", other.chars().take(40).collect::<String>()),
            });
        }
    }
    if let Some(sc) = result.get("structuredContent") {
        if !sc.is_null() {
            parts.push(format!("[structuredContent] {sc}"));
        }
    }
    let joined = parts.join("\n");
    let (mut text, cut) = truncate_utf8(&joined, max_bytes);
    if cut {
        text.push_str(&format!("\n[mcp result truncated at {max_bytes} bytes]"));
    }
    (is_error, text)
}

struct McpTool {
    full_name: String,
    server_tool: String,
    description: String,
    schema: Value,
    peer: Peer<RoleClient>,
    call_timeout: Duration,
    max_result_bytes: usize,
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.full_name
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters(&self) -> Value {
        self.schema.clone()
    }
    fn effect(&self) -> Effect {
        Effect::Unknown
    }
    async fn call(
        &self,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let Value::Object(map) = args else {
            return Err(ToolError::Failed("arguments must be a JSON object".into()));
        };
        let mut params = CallToolRequestParams::new(self.server_tool.clone());
        params.arguments = Some(map.clone());
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(ToolError::Interrupted("cancelled while the MCP call was in flight".into()))
            }
            r = tokio::time::timeout(self.call_timeout, self.peer.call_tool_once(params)) => r,
        };
        let resp = match resp {
            Err(_) => {
                return Err(ToolError::Interrupted(format!(
                    "MCP call exceeded {}s (limits.mcp_call_timeout_secs); the server may still be executing it",
                    self.call_timeout.as_secs()
                )))
            }
            Ok(r) => r,
        };
        match resp {
            Ok(CallToolResponse::Complete(res)) => {
                let v = serde_json::to_value(&res).unwrap_or(Value::Null);
                let (is_error, text) = map_result(&v, self.max_result_bytes);
                if is_error {
                    Err(ToolError::Failed(format!("[mcp tool error (isError=true)] {text}")))
                } else {
                    Ok(ToolOutput { text })
                }
            }
            Ok(CallToolResponse::InputRequired(_)) => Err(ToolError::Failed(
                "[mcp] the server asked for more input (input_required/elicitation), which this client does not support".into(),
            )),
            Ok(_) => Err(ToolError::Failed(
                "[mcp] the server returned an unsupported response type (e.g. a task); not supported".into(),
            )),
            Err(ServiceError::McpError(e)) => Err(ToolError::Failed(format!(
                "[mcp protocol error {}] {}",
                e.code.0, e.message
            ))),
            Err(ServiceError::UnexpectedResponse) => {
                Err(ToolError::Failed("[mcp] unexpected response type".into()))
            }
            Err(e) => Err(ToolError::Interrupted(format!(
                "MCP connection failed while the call was in flight ({e})"
            ))),
        }
    }
}

/// Summary for `capabilities` and docs: what this client implements.
pub fn client_matrix() -> Value {
    json!({
        "role": "client_only",
        "server": false,
        "transports": {"stdio": true, "streamable_http": true, "legacy_http_sse": false},
        "protocol_versions_accepted": accepted_versions().iter().map(|v| v.as_str().to_string()).collect::<Vec<_>>(),
        "features": {"tools": true, "tools_pagination": true, "tools_list_changed": "observed, not acted on",
                     "resources": false, "prompts": false, "sampling": false, "elicitation": false,
                     "roots": false, "completions": false, "logging": false, "oauth": false, "tasks": false}
    })
}
