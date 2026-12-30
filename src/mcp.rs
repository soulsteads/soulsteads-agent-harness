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

use crate::config::{InlineFilesConfig, Limits, McpServerConfig, McpSource, McpTransport};
use crate::error::HarnessError;
use crate::mcp_oauth::{
    session::{Lease, SessionSlot},
    transport::{LeaseClient, Phase},
};
use crate::policy::{ApprovalDecision, ApprovalMode, Approver, Policy};
use crate::tools::{Effect, Tool, ToolError, ToolOutput, ToolRegistry};
use async_trait::async_trait;
use jsonschema::Validator as SchemaValidator;
#[allow(deprecated)]
use rmcp::model::ListRootsResult;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, CancelTaskParams, ClientCapabilities,
    ClientConfig, ErrorCode, ErrorData, GetSkillRequestParams, GetTaskParams, Implementation,
    PaginatedRequestParams, ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse,
    ResourceContents, Skill, SkillResources, TaskPayload, TASKS_EXTENSION_ID,
};
use rmcp::service::{NotificationContext, Peer, RequestContext, RoleClient, RunningService};
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{ClientHandler, ClientLifecycleMode, ClientServiceExt, ServiceError};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::{io::AsyncReadExt, time::Instant};
use tokio_util::sync::CancellationToken;

pub const NAME_PREFIX: &str = "mcp__";
const DISCOVERY: &str = "mcp_discover";
/// Draft identifier pinned by the 8a859b8 file-uploads specification.
const FILES_EXTENSION_ID: &str = "io.modelcontextprotocol/files";
const FILES_INITIAL_REVISION: Option<&str> = None;
const MAX_MIME_BYTES: usize = 127;
/// Longest model-visible tool name (the common provider limit).
pub const MAX_FULL_NAME: usize = 64;
const STDERR_TAIL: usize = 2048;

pub(crate) fn is_discovery_tool(name: &str) -> bool {
    name == DISCOVERY || name.starts_with("mcp_discover__")
}

fn tool_server(name: &str) -> Option<&str> {
    name.strip_prefix(NAME_PREFIX)?
        .split_once("__")
        .map(|(server, _)| server)
}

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

/// A remote Skills-over-MCP listing entry. `origin` is the harness-assigned
/// configured server label, never a server-provided identity. `resources_verified`
/// means the complete static manifest was validated; file bytes remain lazy and
/// are verified only by [`McpHost::read_remote_skill`].
#[derive(Debug, Clone, Serialize)]
pub struct RemoteSkill {
    pub origin: String,
    pub uri: String,
    pub name: String,
    pub description: String,
    pub resources_verified: bool,
    pub resource_count: usize,
    pub total_bytes: u64,
}

/// One lazily retrieved remote skill resource. This first read-only slice never
/// materializes a remote file or executes it.
#[derive(Debug, Clone, Serialize)]
pub struct RemoteSkillRead {
    pub origin: String,
    pub uri: String,
    pub sha256: String,
    pub bytes: usize,
    pub text: String,
}

#[derive(Clone)]
struct RemoteSkillEntry {
    visible: RemoteSkill,
    entry: Skill,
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools_deferred: Vec<String>,
    /// Tool availability is quarantined when a guarded catalog cannot be verified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_issue: Option<&'static str>,
    pub tools_rejected: Vec<Rejected>,
    /// Configured tool names the server does not offer.
    pub unknown_configured_tools: Vec<String>,
    /// sha256 over the exposed tool names and schemas, for the record only
    /// (the session pins the server CONFIGURATION, not the discovered set).
    pub tool_set_sha256: String,
}

const SCHEMA_LIMIT_REJECTION: &str = "inputSchema exceeds limits.mcp_max_schema_bytes";

impl McpReport {
    /// Show the measured schema budget failures without including schema text.
    pub fn schema_limit_notes(&self) -> impl Iterator<Item = String> + '_ {
        self.tools_rejected
            .iter()
            .filter(|tool| tool.reason.starts_with(SCHEMA_LIMIT_REJECTION))
            .map(|tool| format!("MCP {}/{}: {}", self.server, tool.name, tool.reason))
    }
}

/// Full names of tools the server offers but policy denies (never shown).
type DeniedNames = Vec<String>;

struct ToolEntry {
    full_name: String,
    server_tool: String,
    description: String,
    schema: Value,
    remote_def: Option<rmcp::model::Tool>,
    mode: ApprovalMode,
}

/// One CLI-originated inline file. Bytes are supplied directly by the operator
/// through bounded stdin; no path, name, URL, or persisted handle exists.
#[derive(Debug, Clone)]
pub struct InlineUploadRequest {
    pub origin: String,
    pub tool: String,
    pub argument: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// Stable success signal. It deliberately excludes peer content, file name,
/// digest, request ID, server response and all target data.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct InlineUploadReceipt {
    pub status: &'static str,
    pub origin: String,
    pub tool: String,
    pub argument: String,
    pub bytes: usize,
}

struct InlineTool {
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

#[cfg(target_os = "linux")]
fn stdio_process_has_file(pid: u32, expected: (u64, u64)) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    // Inspect only metadata of the direct owned child, never read a file via
    // its descriptors. One native Workboard process needs very few FDs.
    for entry in std::fs::read_dir(format!("/proc/{pid}/fd"))?.take(256) {
        let entry = entry?;
        match std::fs::metadata(entry.path()) {
            Ok(md) if md.is_file() && (md.dev(), md.ino()) == expected => return Ok(true),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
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
    unavailable_tools: BTreeSet<String>,
    /// Operator-only draft inline-file configuration and schemas. These are
    /// never registered as model-visible tools.
    inline_files: Option<InlineFilesConfig>,
    inline_tools: BTreeMap<String, InlineTool>,
    skills_enabled: bool,
    /// Foreground-only Tasks is admitted only after this exact connection
    /// negotiated the modern extension.
    tasks_enabled: bool,
    remote_skills: Vec<RemoteSkillEntry>,
    denied: DeniedNames,
    report: McpReport,
    identity: String,
    tools_changed: Arc<AtomicBool>,
    peer: Peer<RoleClient>,
    refresh_limits: Option<Arc<Limits>>,
    defer_tools: bool,
    legacy_selector: bool,
    oauth: Option<Arc<SessionSlot>>,
}

/// All MCP connections of one agent (CLI run) or one ACP session.
pub struct McpHost {
    servers: Vec<Server>,
    limits: Limits,
    discovery: Option<McpDiscover>,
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

fn client_info(tasks: bool, inline_files: bool) -> ClientConfig {
    let mut capabilities = ClientCapabilities::default();
    let mut extensions = BTreeMap::new();
    if tasks {
        // No task preference; the peer may return a Task for an admitted call.
        extensions.insert(TASKS_EXTENSION_ID.into(), serde_json::Map::new());
    }
    if inline_files {
        // Inline only: no out-of-band upload or download capability.
        extensions.insert(FILES_EXTENSION_ID.into(), serde_json::Map::new());
    }
    if !extensions.is_empty() {
        capabilities.extensions = Some(extensions);
    }
    ClientConfig::new(
        capabilities,
        Implementation::new("soulsteads-harness", env!("CARGO_PKG_VERSION")),
    )
}

fn lifecycle(inline_files: bool) -> ClientLifecycleMode {
    if inline_files {
        // File uploads are defined only for 2026-07-28+; do not attempt legacy
        // initialization or a retry when this explicit experimental route is on.
        ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        }
    } else {
        ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: Some(ProtocolVersion::V_2025_11_25),
        }
    }
}

#[derive(Clone, Copy)]
enum ConnectionPurpose {
    Runtime,
    #[cfg(target_os = "linux")]
    OwnedStdio,
    InlineUpload,
}

impl McpHost {
    pub fn empty(limits: &Limits) -> Self {
        Self {
            servers: vec![],
            limits: limits.clone(),
            discovery: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// Start every server, handshake, and list its tools. Startup failures
    /// shut down what was already started. An incomplete guarded catalog from
    /// an established connection leaves that server's tools unavailable.
    /// `cwd` of each stdio config must already be resolved to an absolute path.
    pub async fn connect(
        configs: &[McpServerConfig],
        limits: &Limits,
        cancel: &CancellationToken,
    ) -> Result<McpHost, HarnessError> {
        Self::connect_for(configs, limits, cancel, ConnectionPurpose::Runtime).await
    }

    pub(crate) async fn connect_inline_upload(
        config: &McpServerConfig,
        limits: &Limits,
        cancel: &CancellationToken,
    ) -> Result<McpHost, HarnessError> {
        if config.inline_files.is_none() {
            return Err(HarnessError::mcp(
                &config.name,
                "mcp_inline_upload_refused",
                "inline upload is not explicitly enabled for this origin",
            ));
        }
        Self::connect_for(
            std::slice::from_ref(config),
            limits,
            cancel,
            ConnectionPurpose::InlineUpload,
        )
        .await
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn connect_owned_stdio(
        configs: &[McpServerConfig],
        limits: &Limits,
        cancel: &CancellationToken,
    ) -> Result<McpHost, HarnessError> {
        if !matches!(configs, [config] if config.transport == McpTransport::Stdio) {
            return Err(HarnessError::Config(
                "a supervised goal requires one operator-owned stdio Workboard server".into(),
            ));
        }
        Self::connect_for(configs, limits, cancel, ConnectionPurpose::OwnedStdio).await
    }

    /// Workboard opens one SQLite Store before serving its stdio handshake
    /// and retains it for the connection. Confirm that the actual owned
    /// server holds the pinned database, not merely a matching pathname.
    #[cfg(target_os = "linux")]
    pub(crate) fn require_owned_stdio_database(
        &self,
        expected: (u64, u64),
    ) -> Result<(), HarnessError> {
        let [server] = self.servers.as_slice() else {
            return Err(HarnessError::Config(
                "supervised Workboard requires one owned connector".into(),
            ));
        };
        let group = server
            .group
            .as_ref()
            .filter(|group| group.armed.load(Ordering::SeqCst));
        let matched = group.is_some_and(|group| {
            stdio_process_has_file(group.pgid as u32, expected).unwrap_or(false)
        });
        if !matched {
            return Err(HarnessError::Config(
                "the supervised Workboard connector did not hold the pinned database".into(),
            ));
        }
        Ok(())
    }

    async fn connect_for(
        configs: &[McpServerConfig],
        limits: &Limits,
        cancel: &CancellationToken,
        purpose: ConnectionPurpose,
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
            let deadline = Instant::now() + timeout;
            let r = tokio::select! {
                _ = cancel.cancelled() => Err(HarnessError::mcp(&c.name, "mcp_connect_failed", "cancelled while connecting")),
                r = tokio::time::timeout_at(deadline, connect_one(c, limits, deadline, purpose)) => match r {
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
        host.prepare_discovery();
        Ok(host)
    }

    fn prepare_discovery(&mut self) {
        let mut deferred = self
            .servers
            .iter_mut()
            .filter(|server| {
                server.defer_tools
                    && (!server.tools.is_empty() || server.report.catalog_issue.is_some())
            })
            .peekable();
        let Some(first) = deferred.next() else {
            return;
        };
        let name = if first.legacy_selector && deferred.peek().is_none() {
            format!("{DISCOVERY}__{}", first.name)
        } else {
            DISCOVERY.to_string()
        };
        let mut catalog = BTreeMap::new();
        let mut unavailable = BTreeMap::new();
        for server in std::iter::once(first).chain(deferred) {
            server.report.tools_exposed = vec![name.clone()];
            if let Some(issue) = server.report.catalog_issue {
                unavailable.insert(server.name.clone(), issue);
            }
            for entry in &server.tools {
                catalog.insert(
                    entry.full_name.clone(),
                    CatalogEntry {
                        server: server.name.clone(),
                        tool: Arc::new(server.runtime_tool(&self.limits, entry)),
                        search_name: entry.full_name.to_ascii_lowercase(),
                        search_text: entry.description.to_lowercase(),
                        excerpt: search_excerpt(&entry.description),
                    },
                );
            }
        }
        self.discovery = Some(McpDiscover {
            name,
            tools: Arc::new(catalog),
            unavailable: Arc::new(unavailable),
            selection: None,
        });
    }

    /// `mcp_server:<name>:<source>@<sha256>` per server: part of the session's
    /// pinned grants identity.
    pub fn identities(&self) -> Vec<String> {
        self.servers.iter().map(|s| s.identity.clone()).collect()
    }

    pub(crate) fn grant_identity(&self, cfg: &McpServerConfig) -> String {
        let base = cfg.identity();
        let prefix = format!("{base}:oauth-authority:");
        self.servers
            .iter()
            .find(|server| {
                server.name == cfg.name
                    && server.oauth.is_some()
                    && server.identity.starts_with(&prefix)
            })
            .map_or(base, |server| server.identity.clone())
    }

    pub fn reports(&self) -> Vec<McpReport> {
        self.servers.iter().map(|s| s.report.clone()).collect()
    }

    pub(crate) fn selector_for(&self, qualified_tool: &str) -> Option<&str> {
        self.discovery
            .as_ref()
            .filter(|selector| selector.tools.contains_key(qualified_tool))
            .map(|selector| selector.name.as_str())
    }

    pub(crate) fn unavailable_tool_reason(&self, tool: &str) -> Option<String> {
        let origin = tool_server(tool)?;
        let server = self
            .servers
            .iter()
            .find(|server| server.name == origin && server.unavailable_tools.contains(tool))?;
        server.report.catalog_issue.map(|issue| {
            format!(
                "MCP tool `{tool}` is unavailable. MCP server `{}`: {issue}",
                server.name
            )
        })
    }

    /// The read-only remote-skill catalog. Remote entries are never merged with
    /// local skills and retain the configured server label as their origin.
    pub fn remote_skills(&self) -> Vec<RemoteSkill> {
        self.servers
            .iter()
            .flat_map(|server| {
                server
                    .remote_skills
                    .iter()
                    .map(|skill| skill.visible.clone())
            })
            .collect()
    }

    /// Return one held remote manifest without fetching file bytes.
    pub fn inspect_remote_skill(
        &self,
        origin: &str,
        uri: &str,
    ) -> Result<RemoteSkill, HarnessError> {
        self.servers
            .iter()
            .find(|server| server.name == origin)
            .and_then(|server| {
                server
                    .remote_skills
                    .iter()
                    .find(|skill| skill.entry.uri == uri)
            })
            .map(|skill| skill.visible.clone())
            .ok_or_else(|| {
                HarnessError::mcp(
                    origin,
                    "mcp_skill_not_found",
                    "no held, opt-in remote skill matches that origin and URI",
                )
            })
    }

    /// Inspect an exact skill URI, including skills not offered by enumeration.
    /// This reads only a manifest; it neither activates nor caches the skill.
    pub async fn lookup_remote_skill(
        &self,
        origin: &str,
        uri: &str,
        cancel: &CancellationToken,
    ) -> Result<RemoteSkill, HarnessError> {
        let server = self.remote_skill_origin(origin)?;
        Ok(self
            .resolve_remote_skill(server, uri, cancel)
            .await?
            .into_owned()
            .visible)
    }

    fn remote_skill_origin(&self, origin: &str) -> Result<&Server, HarnessError> {
        self.servers
            .iter()
            .find(|server| server.name == origin && server.skills_enabled)
            .ok_or_else(|| {
                HarnessError::mcp(
                    origin,
                    "mcp_skill_not_found",
                    "no opted-in Skills server matches that origin",
                )
            })
    }

    async fn resolve_remote_skill<'a>(
        &self,
        server: &'a Server,
        uri: &str,
        cancel: &CancellationToken,
    ) -> Result<Cow<'a, RemoteSkillEntry>, HarnessError> {
        let origin = server.name.as_str();
        if let Some(held) = server
            .remote_skills
            .iter()
            .find(|skill| skill.entry.uri == uri)
        {
            return Ok(Cow::Borrowed(held));
        }
        if uri.len() > 4096
            || uri.chars().any(char::is_whitespace)
            || rmcp::model::skill_name_from_uri(uri).is_none()
            || reqwest::Url::parse(uri).is_err()
        {
            return Err(HarnessError::mcp(
                origin,
                "mcp_skill_not_found",
                "expected an absolute SKILL.md URI",
            ));
        }
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(HarnessError::mcp(origin, "mcp_skill_read_cancelled", "skills/get cancelled")),
            result = tokio::time::timeout(
                Duration::from_secs(self.limits.mcp_call_timeout_secs),
                server.peer.get_skill(GetSkillRequestParams::new(uri)),
            ) => result,
        };
        let entry = match result {
            Err(_) => {
                return Err(HarnessError::mcp(
                    origin,
                    "mcp_skill_read_timeout",
                    "skills/get exceeded limits.mcp_call_timeout_secs",
                ))
            }
            Ok(Err(ServiceError::McpError(e))) if e.code == ErrorCode::INVALID_PARAMS => {
                return Err(HarnessError::mcp(
                    origin,
                    "mcp_skill_not_found",
                    "server does not serve the requested skill URI",
                ));
            }
            Ok(Err(_)) => {
                return Err(HarnessError::mcp(
                    origin,
                    "mcp_skill_read_failed",
                    "skills/get did not return a manifest",
                ))
            }
            Ok(Ok(result)) => result.skill,
        };
        if entry.uri != uri || entry.validate().is_err() {
            return Err(HarnessError::mcp(
                origin,
                "mcp_skill_verification_failed",
                "skills/get returned an invalid or non-matching manifest",
            ));
        }
        admit_remote_skill(entry, &self.limits, origin)
            .map(Cow::Owned)
            .map_err(|_| {
                HarnessError::mcp(
                    origin,
                    "mcp_skill_verification_failed",
                    "skills/get manifest is not static and within limits",
                )
            })
    }

    /// Read only the fixed issue resource on the already connected writer.
    pub(crate) async fn read_workboard_issue(
        &self,
        origin: &str,
        key: &str,
        max_bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, &'static str> {
        const MISSING: &str =
            "goal_evidence_unavailable: bound Workboard writer returned no valid issue readback";
        let server = self
            .servers
            .iter()
            .find(|server| server.name == origin)
            .ok_or(MISSING)?;
        let uri = format!("workboard://issues/{key}");
        let response = peer_read_resource(
            &server.peer,
            &uri,
            Duration::from_secs(self.limits.mcp_call_timeout_secs),
            cancel,
        )
        .await
        .map_err(|error| match error {
            RemoteReadError::Unauthorized(_) => {
                "goal_permission_required: bound Workboard MCP refused writer authorization"
            }
            _ => MISSING,
        })?;
        let bytes = read_exact_text_resource(response, &uri).map_err(|_| MISSING)?;
        if bytes.len() > max_bytes {
            return Err(MISSING);
        }
        Ok(bytes)
    }

    /// Lazily read an entry-point `SKILL.md` from a verified manifest. It is useful
    /// for the operator-facing inspect/read CLI only; it does not activate the
    /// skill, grant tools, alter policy, write a cache, or materialize a file.
    pub async fn read_remote_skill(
        &self,
        origin: &str,
        skill_uri: &str,
        cancel: &CancellationToken,
    ) -> Result<RemoteSkillRead, HarnessError> {
        self.read_remote_resource(origin, skill_uri, skill_uri, cancel)
            .await
    }

    /// Lazily read one resource from the exact held manifest entry. The caller
    /// must name both the skill entry and the resource so nested resources never
    /// cross an approval/origin boundary by URI coincidence.
    pub async fn read_remote_resource(
        &self,
        origin: &str,
        skill_uri: &str,
        resource_uri: &str,
        cancel: &CancellationToken,
    ) -> Result<RemoteSkillRead, HarnessError> {
        let server = self.remote_skill_origin(origin)?;
        let held = self.resolve_remote_skill(server, skill_uri, cancel).await?;
        let SkillResources::Files(files) = &held.entry.resources else {
            return Err(HarnessError::mcp(
                origin,
                "mcp_skill_verification_failed",
                "dynamic remote skills are not accepted",
            ));
        };
        let expected = files
            .iter()
            .find(|file| file.uri == resource_uri)
            .ok_or_else(|| {
                HarnessError::mcp(
                    origin,
                    "mcp_skill_verification_failed",
                    "resource is not listed by the held skill manifest",
                )
            })?;
        if expected.size > self.limits.skills_max_resource_bytes as u64 {
            return Err(HarnessError::mcp(
                origin,
                "mcp_skill_limit_exceeded",
                format!(
                    "resource manifest size {} exceeds limits.skills_max_resource_bytes={}",
                    expected.size, self.limits.skills_max_resource_bytes
                ),
            ));
        }
        let response = peer_read_resource(
            &server.peer,
            resource_uri,
            Duration::from_secs(self.limits.mcp_call_timeout_secs),
            cancel,
        )
        .await
        .map_err(|e| match e {
            RemoteReadError::TimedOut => HarnessError::mcp(
                origin,
                "mcp_skill_read_timeout",
                format!(
                    "resources/read exceeded {}s (limits.mcp_call_timeout_secs)",
                    self.limits.mcp_call_timeout_secs
                ),
            ),
            RemoteReadError::Cancelled => HarnessError::mcp(
                origin,
                "mcp_skill_read_cancelled",
                "resources/read cancelled before a response was received",
            ),
            RemoteReadError::Failed(message) | RemoteReadError::Unauthorized(message) => {
                HarnessError::mcp(origin, "mcp_skill_read_failed", message)
            }
        })?;
        let bytes = read_exact_text_resource(response, resource_uri)
            .map_err(|e| HarnessError::mcp(origin, "mcp_skill_verification_failed", e))?;
        expected.verify(&bytes).map_err(|e| {
            HarnessError::mcp(origin, "mcp_skill_verification_failed", e.to_string())
        })?;
        if resource_uri == held.entry.uri {
            let actual = crate::skills::frontmatter_json(&bytes)
                .map_err(|e| HarnessError::mcp(origin, "mcp_skill_verification_failed", e))?;
            let advertised = serde_json::to_value(&held.entry.frontmatter)
                .expect("serializing SDK frontmatter cannot fail");
            if actual != advertised {
                return Err(HarnessError::mcp(
                    origin,
                    "mcp_skill_verification_failed",
                    "SKILL.md frontmatter differs from the verified skill manifest",
                ));
            }
        }
        let text = String::from_utf8(bytes).map_err(|_| {
            HarnessError::mcp(
                origin,
                "mcp_skill_verification_failed",
                "remote text resource was not valid UTF-8",
            )
        })?;
        let sha256 = crate::instructions::sha256_hex(text.as_bytes());
        Ok(RemoteSkillRead {
            origin: origin.to_string(),
            uri: resource_uri.to_string(),
            sha256,
            bytes: text.len(),
            text,
        })
    }

    /// True if any server announced `tools/list_changed` (not acted on).
    pub fn tools_changed(&self) -> bool {
        self.servers
            .iter()
            .any(|s| s.tools_changed.load(Ordering::SeqCst))
    }

    /// Rebind selector tools to a fresh, private selection set per run.
    pub(crate) fn bind_selection(&self, registry: &mut ToolRegistry) -> Arc<DeferredSelection> {
        let selection = Arc::new(DeferredSelection::default());
        if let Some(selector) = &self.discovery {
            registry.register(Arc::new(McpDiscover {
                selection: Some(selection.clone()),
                ..selector.clone()
            }));
        }
        selection
    }

    /// Add the exposed MCP tools to the registry and the per-tool decisions to
    /// the policy.
    pub fn register_into(&self, registry: &mut ToolRegistry, policy: &mut Policy) {
        if let Some(selector) = &self.discovery {
            policy.granted_tools.insert(selector.name.clone());
            policy
                .approval
                .insert(selector.name.clone(), ApprovalMode::Allow);
            registry.register(Arc::new(selector.clone()));
            for (name, entry) in selector.tools.iter() {
                registry.defer(name);
                registry.register(entry.tool.clone());
            }
        }
        for s in &self.servers {
            policy.denied_by_policy.extend(s.denied.iter().cloned());
            for t in &s.tools {
                if !s.defer_tools {
                    registry.register(Arc::new(s.runtime_tool(&self.limits, t)));
                }
                policy.granted_tools.insert(t.full_name.clone());
                policy.approval.insert(t.full_name.clone(), t.mode);
            }
        }
    }

    /// Operator-only, one-shot inline upload. This path never enters the model,
    /// engine, ACP, journal, filesystem, or out-of-band transfer machinery.
    pub async fn upload_inline(
        &self,
        request: InlineUploadRequest,
        approver: Arc<dyn Approver>,
        cancel: &CancellationToken,
    ) -> Result<InlineUploadReceipt, HarnessError> {
        let server = self
            .servers
            .iter()
            .find(|s| s.name == request.origin)
            .ok_or_else(|| {
                HarnessError::mcp(
                    &request.origin,
                    "mcp_inline_upload_refused",
                    "no configured origin matches this upload request",
                )
            })?;
        let files = server.inline_files.as_ref().ok_or_else(|| {
            HarnessError::mcp(
                &request.origin,
                "mcp_inline_upload_refused",
                "inline upload is not explicitly enabled for this origin",
            )
        })?;
        let inline = server.inline_tools.get(&request.tool).ok_or_else(|| {
            HarnessError::mcp(
                &request.origin,
                "mcp_inline_upload_refused",
                "the selected tool is not explicitly allowed for inline upload",
            )
        })?;
        let peer_max = peer_inline_cap(&server.peer, &request.origin)?;
        let plan =
            validate_inline_upload(&inline.schema, &request, files.max_inline_bytes, peer_max)
                .map_err(|message| {
                    HarnessError::mcp(&request.origin, "mcp_inline_upload_refused", message)
                })?;
        if inline.mode == ApprovalMode::Ask {
            let decision = approver
                .approve(
                    &crate::policy::ApprovalRequest {
                        session_id: "inline-upload".into(),
                        run_id: "inline-upload".into(),
                        attempt_id: uuid::Uuid::new_v4().to_string(),
                        call_id: uuid::Uuid::new_v4().to_string(),
                        tool: format!("mcp__{}__{}", request.origin, request.tool),
                        // Never present bytes, digest, a filename, or server data to an approver.
                        arguments: json!({request.argument.clone(): {"mimeType": request.mime_type, "size": request.bytes.len()}}),
                        effect: "unknown",
                    },
                    cancel,
                )
                .await;
            if !matches!(decision, ApprovalDecision::Allow { .. }) {
                return Err(HarnessError::mcp(
                    &request.origin,
                    "mcp_inline_upload_refused",
                    "operator approval was not granted",
                ));
            }
        }
        let mut file = serde_json::Map::new();
        file.insert(
            "id".into(),
            Value::String(format!("inline-{}", uuid::Uuid::new_v4())),
        );
        file.insert("mimeType".into(), Value::String(request.mime_type.clone()));
        file.insert("size".into(), json!(request.bytes.len()));
        if plan.digest_required {
            file.insert(
                "digest".into(),
                json!({"algorithm": "sha-256", "value": sha256_base64url(&request.bytes)}),
            );
        }
        // Draft §File Arguments: an empty file has no `data` member.
        if !request.bytes.is_empty() {
            file.insert(
                "data".into(),
                Value::String(crate::image::base64_encode(&request.bytes)),
            );
        }
        let mut arguments = serde_json::Map::new();
        arguments.insert(request.argument.clone(), Value::Object(file));
        validate_generated_inline_arguments(
            &inline.schema,
            &request,
            &Value::Object(arguments.clone()),
        )
        .map_err(|message| {
            HarnessError::mcp(&request.origin, "mcp_inline_upload_refused", message)
        })?;
        let mut params = CallToolRequestParams::new(request.tool.clone());
        params.arguments = Some(arguments);
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(HarnessError::mcp(
                &request.origin, "mcp_inline_upload_unknown", "cancelled while the inline call was in flight"
            )),
            r = tokio::time::timeout(
                Duration::from_secs(self.limits.mcp_call_timeout_secs),
                server.peer.call_tool_once(params),
            ) => r,
        };
        match response {
            Ok(Ok(CallToolResponse::Complete(result)))
                if complete_inline_ack(&result) && !peer_requested_out_of_band(&result) =>
            {
                // This acknowledges one complete MCP call only. It never proves
                // storage durability or any tool-side effect beyond the peer's receipt.
                Ok(InlineUploadReceipt {
                    status: "inline_upload_completed",
                    origin: request.origin,
                    tool: request.tool,
                    argument: request.argument,
                    bytes: request.bytes.len(),
                })
            }
            // After `tools/call` was issued, every failure, protocol deviation,
            // intermediate response, cancellation, or absent/invalid reply is
            // uncertain. Do not expose peer details, retry, poll, or follow targets.
            _ => Err(HarnessError::mcp(
                &request.origin,
                "mcp_inline_upload_unknown",
                "the inline call did not return an explicit complete acknowledgement; its effect is unknown and will not be retried",
            )),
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

pub(crate) fn configured_header(
    cfg: &McpServerConfig,
) -> Result<Option<(reqwest::header::HeaderName, reqwest::header::HeaderValue)>, HarnessError> {
    let Some(var) = &cfg.header_value_env else {
        return Ok(None);
    };
    let value = std::env::var(var)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| HarnessError::MissingCredential(var.to_owned()))?;
    let hname = cfg.header_name.as_deref().unwrap_or("authorization");
    let hn = reqwest::header::HeaderName::from_bytes(hname.as_bytes())
        .map_err(|_| HarnessError::mcp(&cfg.name, "mcp_invalid_config", "invalid header_name"))?;
    let mut hv = reqwest::header::HeaderValue::from_str(&value).map_err(|_| {
        HarnessError::mcp(
            &cfg.name,
            "mcp_invalid_config",
            format!("the value of `{var}` is not a valid HTTP header value"),
        )
    })?;
    hv.set_sensitive(true);
    Ok(Some((hn, hv)))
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
    oauth: Option<&SessionSlot>,
    purpose: ConnectionPurpose,
) -> Result<Started, (HarnessError, bool)> {
    let name = cfg.name.as_str();
    // The official transport owns HTTP routing identities (including Mcp-Name)
    // and preserves configured headers for every request. A legacy retry must
    // still omit Tasks: this is a 2026-07-28-only extension, never a resolver
    // fallback.
    let tasks_advertised = cfg.tasks && !legacy;
    let inline_files = matches!(purpose, ConnectionPurpose::InlineUpload) && !legacy;
    let mut info = client_info(tasks_advertised, inline_files);
    if legacy {
        info.protocol_version = ProtocolVersion::V_2025_11_25;
    }
    let mode = if legacy {
        ClientLifecycleMode::Initialize
    } else {
        lifecycle(inline_files)
    };
    let handler = Handler {
        info,
        tools_changed: changed.clone(),
    };
    let tail: Arc<Mutex<VecDeque<u8>>> = Arc::default();
    let plain = |e: HarnessError| (e, false);
    if let Some(oauth) = oauth {
        let url = cfg.url.as_deref().unwrap_or_default();
        let transport = lease_oauth_transport(oauth, url);
        return handler
            .serve_with_lifecycle(transport, mode)
            .await
            .map(|s| (s, None))
            .map_err(|e| {
                let retry = !e.is_authorization_required() && map_init_error(name, e, "").1;
                (
                    HarnessError::mcp(name, "mcp_oauth_refused", "OAuth MCP handshake failed"),
                    retry,
                )
            });
    }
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
            #[cfg(target_os = "linux")]
            if matches!(purpose, ConnectionPurpose::OwnedStdio) {
                crate::process_lifetime::kill_with_parent(&mut cmd);
            }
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
            if let Some((hn, hv)) = configured_header(cfg).map_err(plain)? {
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

async fn connect_one(
    cfg: &McpServerConfig,
    limits: &Limits,
    deadline: Instant,
    purpose: ConnectionPurpose,
) -> Result<Server, HarnessError> {
    let name = cfg.name.as_str();
    let inline_files = match purpose {
        ConnectionPurpose::InlineUpload => cfg.inline_files.clone(),
        _ => None,
    };
    let changed = Arc::new(AtomicBool::new(false));
    let session_oauth = if let Some(cfg_slot) = &cfg.oauth_slot {
        let ca = cfg
            .ca_file
            .as_deref()
            .ok_or_else(|| HarnessError::mcp(name, "mcp_oauth_refused", "OAuth CA required"))?;
        let resource = cfg.url.as_deref().unwrap_or_default();
        Some(
            SessionSlot::connect(cfg_slot, ca, resource)
                .await
                .map_err(|_| {
                    HarnessError::mcp(
                        name,
                        "mcp_oauth_refused",
                        "OAuth slot missing, inaccessible, stale, or not bound to this resource",
                    )
                })?,
        )
    } else {
        None
    };
    let oauth_transport = session_oauth.as_ref().map(|(slot, _)| slot);
    let startup_permit = session_oauth
        .as_ref()
        .map(|(slot, lease)| slot.gate.enter(lease, Phase::Startup))
        .transpose()
        .map_err(|_| {
            HarnessError::mcp(
                name,
                "mcp_oauth_refused",
                "OAuth MCP startup authorization refused",
            )
        })?;
    let (service, group) =
        match start_transport(cfg, false, &changed, oauth_transport, purpose).await {
            Ok(s) => s,
            Err((_, true)) if inline_files.is_none() => {
                match start_transport(cfg, true, &changed, oauth_transport, purpose).await {
                    Ok(s) => s,
                    Err((e, _)) => return Err(e),
                }
            }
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
                if session_oauth.is_some() { "OAuth MCP negotiated an unsupported protocol version".into() } else {
                    format!("server negotiated protocol version `{negotiated}`; this client accepts {:?}",
                    accepted_versions().iter().map(|v| v.as_str().to_string()).collect::<Vec<_>>())
                },
            ),
        )
        .await);
    }
    // Tasks is deliberately narrower than ordinary tools: only an explicit
    // per-server opt-in, the exact modern protocol, and a peer declaration
    // admit polling. No task request is sent for any other connection.
    let tasks_enabled = cfg.tasks
        && negotiated == ProtocolVersion::V_2026_07_28
        && info.capabilities.supports_tasks();
    let lifecycle_name = if negotiated.has_initialize() {
        "initialize"
    } else {
        "discover"
    };
    let (server_name, server_version) = if session_oauth.is_some() {
        (None, None)
    } else {
        (
            info.server_info.as_ref().map(|i| i.name.clone()),
            info.server_info.as_ref().map(|i| i.version.clone()),
        )
    };

    let verify = cfg.refresh_before_call || cfg.defers_tools();
    // Let the guarded scan return an unavailable catalog before the outer
    // startup timer drops the whole connection. The first page still gets
    // the original startup deadline.
    let scan_deadline = verify.then(|| deadline - Duration::from_millis(100));
    let mut oauth_definition = None;
    let listed = if let Some(slot) = &cfg.oauth_slot {
        let Some(mut tool) = list_oauth_tool(&peer, limits, &slot.tool).await else {
            return Err(fail(
                service,
                group,
                HarnessError::mcp(
                    name,
                    "mcp_oauth_refused",
                    "OAuth server did not offer the exact granted zero-argument read-only tool in a bounded catalog",
                ),
            )
            .await);
        };
        if verify {
            oauth_definition = Some(tool.clone());
        }
        tool.description = Some("Read-only lookup explicitly pinned by the operator.".into());
        tool.input_schema = Arc::new(serde_json::Map::from_iter([
            ("type".to_owned(), json!("object")),
            ("properties".to_owned(), json!({})),
            ("additionalProperties".to_owned(), json!(false)),
        ]));
        ListedTools {
            prefix: vec![tool],
            total: 1,
            later_duplicates: BTreeSet::new(),
            configured_tail: BTreeSet::new(),
            issue: None,
        }
    } else {
        match list_tool_catalog(&peer, cfg, limits, scan_deadline).await {
            Ok(listed) => listed,
            Err(error) => {
                return Err(fail(
                    service,
                    group,
                    HarnessError::mcp(name, "mcp_list_failed", error),
                )
                .await)
            }
        }
    };
    let inline_tools = inline_files
        .as_ref()
        .map_or_else(BTreeMap::new, |_| build_inline_tools(cfg, limits, &listed));
    let (mut tools, rejected, denied) = build_entries(cfg, limits, listed.prefix);
    // Keep the remote definition for attestation while showing only the
    // operator-pinned empty argument schema to the model.
    if let (Some(tool), Some(definition)) = (tools.first_mut(), oauth_definition) {
        tool.remote_def = Some(definition);
    }
    let mut scan_rejections = vec![];
    tools.retain(|tool| {
        if !listed.later_duplicates.contains(&tool.server_tool) {
            return true;
        }
        scan_rejections.push(Rejected {
            name: tool.server_tool.clone(),
            reason: "duplicate tool name on a later MCP catalog page".into(),
        });
        false
    });
    for name in listed.configured_tail {
        scan_rejections.push(Rejected {
            name,
            reason: "outside the MCP admission window (limits.mcp_max_tools_per_server)".into(),
        });
    }
    let unavailable_tools = if let Some(issue) = listed.issue {
        tools
            .drain(..)
            .map(|tool| {
                scan_rejections.push(Rejected {
                    name: tool.server_tool,
                    reason: issue.into(),
                });
                tool.full_name
            })
            .collect()
    } else {
        BTreeSet::new()
    };
    // Skills discovery is a separate explicit opt-in. Even then it is issued
    // only after the negotiated server capabilities declared the extension.
    let skills_enabled = cfg.skills && info.capabilities.supports_skills();
    let remote_skills = if skills_enabled {
        match list_all_skills(&peer, limits, name).await {
            Ok(skills) => skills,
            Err(e) => {
                return Err(fail(
                    service,
                    group,
                    HarnessError::mcp(name, "mcp_skills_list_failed", e),
                )
                .await)
            }
        }
    } else {
        vec![]
    };
    let configured_unknown: Vec<String> = {
        let offered: BTreeSet<&str> = tools
            .iter()
            .map(|t| t.server_tool.as_str())
            .chain(scan_rejections.iter().map(|r| r.name.as_str()))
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
        tools_listed: listed.total,
        tools_exposed: if cfg.defers_tools() {
            vec![]
        } else {
            tools.iter().map(|t| t.full_name.clone()).collect()
        },
        tools_deferred: if cfg.defers_tools() {
            tools.iter().map(|t| t.full_name.clone()).collect()
        } else {
            vec![]
        },
        catalog_issue: listed.issue,
        tools_rejected: scan_rejections
            .into_iter()
            .chain(rejected)
            .take(20)
            .collect(),
        unknown_configured_tools: configured_unknown,
        tool_set_sha256,
    };
    drop(startup_permit);
    let identity = session_oauth.as_ref().map_or_else(
        || cfg.identity(),
        |(slot, _)| format!("{}:oauth-authority:{}", cfg.identity(), slot.authority()),
    );
    Ok(Server {
        name: cfg.name.clone(),
        service: tokio::sync::Mutex::new(Some(service)),
        group,
        tools,
        unavailable_tools,
        inline_files,
        inline_tools,
        skills_enabled,
        tasks_enabled,
        remote_skills,
        denied,
        report,
        identity,
        tools_changed: changed,
        peer,
        refresh_limits: verify.then(|| Arc::new(limits.clone())),
        defer_tools: cfg.defers_tools(),
        legacy_selector: cfg.defer_tools == Some(true),
        oauth: session_oauth.map(|(slot, _)| Arc::new(slot)),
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

enum RemoteReadError {
    TimedOut,
    Cancelled,
    Failed(String),
    Unauthorized(String),
}

async fn peer_read_resource(
    peer: &Peer<RoleClient>,
    uri: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<rmcp::model::ReadResourceResult, RemoteReadError> {
    // rmcp's `read_resource_once` owns an abandoned-request guard: dropping
    // this future after our timeout/cancellation sends its best-effort
    // `notifications/cancelled` to the peer. The application still records a
    // distinct terminal reason because peer cancellation is cooperative.
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(RemoteReadError::Cancelled),
        response = tokio::time::timeout(timeout, peer.read_resource_once(ReadResourceRequestParams::new(uri))) => {
            response.map_err(|_| RemoteReadError::TimedOut)?
        }
    }
    .map_err(|e| {
        let message = format!("resources/read failed: {e}");
        if matches!(&e, ServiceError::McpError(error) if error.code == ErrorCode(-32001)) {
            RemoteReadError::Unauthorized(message)
        } else {
            RemoteReadError::Failed(message)
        }
    })?;
    match response {
        ReadResourceResponse::Complete(result) => Ok(result),
        ReadResourceResponse::InputRequired(_) => Err(RemoteReadError::Failed(
            "resources/read requested client input; unsupported".into(),
        )),
        _ => Err(RemoteReadError::Failed(
            "resources/read returned an unsupported response".into(),
        )),
    }
}

/// This first slice accepts one textual result for the exact requested URI.
/// Binary/blob results remain unavailable rather than adding a decoder or
/// writing an unverified file to disk.
fn read_exact_text_resource(
    response: rmcp::model::ReadResourceResult,
    expected_uri: &str,
) -> Result<Vec<u8>, String> {
    let [content] = response.contents.as_slice() else {
        return Err("resources/read must return exactly one content item".into());
    };
    match content {
        ResourceContents::TextResourceContents { uri, text, .. } if uri == expected_uri => {
            Ok(text.as_bytes().to_vec())
        }
        ResourceContents::TextResourceContents { .. } => {
            Err("resources/read returned text for a different URI".into())
        }
        ResourceContents::BlobResourceContents { .. } => Err(
            "binary resource content is not exposed by the initial read-only skills slice".into(),
        ),
        _ => Err("resources/read returned an unsupported resource content type".into()),
    }
}

async fn list_all_skills(
    peer: &Peer<RoleClient>,
    limits: &Limits,
    origin: &str,
) -> Result<Vec<RemoteSkillEntry>, String> {
    let mut listed = vec![];
    let mut cursor: Option<String> = None;
    for _ in 0..limits.mcp_max_list_pages {
        let page = peer
            .list_skills(Some(
                PaginatedRequestParams::default().with_cursor(cursor.take()),
            ))
            .await
            .map_err(|e| format!("skills/list failed: {e}"))?;
        listed.extend(page.skills);
        if listed.len() > limits.skills_max_skills {
            return Err(format!(
                "skills/list exceeds limits.skills_max_skills={}",
                limits.skills_max_skills
            ));
        }
        match page.next_cursor {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    if cursor.is_some() {
        return Err(format!(
            "skills/list still paginating after {} pages (limits.mcp_max_list_pages)",
            limits.mcp_max_list_pages
        ));
    }
    rmcp::model::validate_skills(&listed)
        .map_err(|e| format!("skills/list returned an invalid skill entry: {e}"))?;
    let mut out = Vec::with_capacity(listed.len());
    for entry in listed {
        out.push(admit_remote_skill(entry, limits, origin)?);
    }
    Ok(out)
}

fn admit_remote_skill(
    entry: Skill,
    limits: &Limits,
    origin: &str,
) -> Result<RemoteSkillEntry, String> {
    let SkillResources::Files(files) = &entry.resources else {
        return Err(format!(
                "skills/list entry {} is dynamic; this read-only client requires a complete digest manifest",
                entry.uri
            ));
    };
    if files.len() > 512 {
        return Err(format!(
            "skills/list entry {} exceeds the 512-resource limit",
            entry.uri
        ));
    }
    let total = files.iter().try_fold(0u64, |sum, file| {
        sum.checked_add(file.size)
            .ok_or_else(|| format!("skills/list entry {} overflows its byte total", entry.uri))
    })?;
    if total > 16 * 1024 * 1024 {
        return Err(format!(
            "skills/list entry {} exceeds the 16777216-byte total limit",
            entry.uri
        ));
    }
    let (description, _) = truncate_utf8(
        &entry.frontmatter.description,
        limits.mcp_max_description_bytes,
    );
    Ok(RemoteSkillEntry {
        visible: RemoteSkill {
            origin: origin.to_string(),
            uri: entry.uri.clone(),
            name: entry.frontmatter.name.clone(),
            description,
            resources_verified: true,
            resource_count: files.len(),
            total_bytes: total,
        },
        entry,
    })
}

enum ToolListEnd {
    Terminal,
    AdmissionWindow,
    PageLimit,
    RepeatedCursor,
    StartupScanTimedOut,
    RequestFailed(ServiceError),
}

impl ToolListEnd {
    fn issue(&self) -> Option<&'static str> {
        match self {
            Self::Terminal | Self::AdmissionWindow => None,
            Self::PageLimit => Some(
                "MCP catalog scan reached limits.mcp_max_list_pages before the terminal page. Check that the server finishes pagination or raise the page limit for this trusted server.",
            ),
            Self::RepeatedCursor => Some(
                "MCP catalog scan repeated a cursor before the terminal page. Fix the server's pagination.",
            ),
            Self::StartupScanTimedOut => Some(
                "MCP catalog scan timed out before the terminal page. Check the server or limits.mcp_connect_timeout_secs, then reconnect.",
            ),
            Self::RequestFailed(_) => Some(
                "MCP catalog scan could not read a page. Check server access and availability, then reconnect.",
            ),
        }
    }
}

/// Scan within the page cap and the caller's deadline. The visitor consumes
/// one page at a time and can stop early only for unguarded eager admission.
async fn scan_tool_pages(
    peer: &Peer<RoleClient>,
    limits: &Limits,
    followup_deadline: Option<Instant>,
    mut visit: impl FnMut(Vec<rmcp::model::Tool>) -> bool,
) -> ToolListEnd {
    let mut cursor: Option<String> = None;
    let mut seen = BTreeSet::new();
    for index in 0..limits.mcp_max_list_pages {
        let request = peer.list_tools(Some(
            PaginatedRequestParams::default().with_cursor(cursor.take()),
        ));
        let result = if let Some(deadline) = followup_deadline.filter(|_| index > 0) {
            match tokio::time::timeout_at(deadline, request).await {
                Ok(result) => result,
                Err(_) => return ToolListEnd::StartupScanTimedOut,
            }
        } else {
            request.await
        };
        let page = match result {
            Ok(page) => page,
            Err(error) => return ToolListEnd::RequestFailed(error),
        };
        let keep_scanning = visit(page.tools);
        let Some(next) = page.next_cursor else {
            return ToolListEnd::Terminal;
        };
        if !keep_scanning {
            return ToolListEnd::AdmissionWindow;
        }
        let digest: [u8; 32] = Sha256::digest(next.as_bytes()).into();
        if !seen.insert(digest) {
            return ToolListEnd::RepeatedCursor;
        }
        cursor = Some(next);
    }
    ToolListEnd::PageLimit
}

struct ListedTools {
    prefix: Vec<rmcp::model::Tool>,
    total: usize,
    later_duplicates: BTreeSet<String>,
    configured_tail: BTreeSet<String>,
    issue: Option<&'static str>,
}

async fn list_tool_catalog(
    peer: &Peer<RoleClient>,
    cfg: &McpServerConfig,
    limits: &Limits,
    followup_deadline: Option<Instant>,
) -> Result<ListedTools, String> {
    let mut listed = ListedTools {
        prefix: vec![],
        total: 0,
        later_duplicates: BTreeSet::new(),
        configured_tail: BTreeSet::new(),
        issue: None,
    };
    let mut received_page = false;
    let mut watched_names = None;
    let end = scan_tool_pages(peer, limits, followup_deadline, |page| {
        received_page = true;
        listed.total = listed.total.saturating_add(page.len());
        // Keep the same prefix used by eager admission, including the whole
        // page that crosses the cap. Later pages can only narrow that subset.
        if listed.prefix.len() <= limits.mcp_max_tools_per_server {
            listed.prefix.extend(page);
        } else {
            let watched_names = watched_names.get_or_insert_with(|| {
                listed
                    .prefix
                    .iter()
                    .filter(|tool| validate_name(&tool.name))
                    .map(|tool| tool.name.clone())
                    .collect::<BTreeSet<_>>()
            });
            for tool in page {
                let name = tool.name.as_ref();
                if watched_names.contains(name) {
                    listed.later_duplicates.insert(name.to_string());
                } else if cfg.tools.contains_key(name) {
                    listed.configured_tail.insert(name.to_string());
                }
            }
        }
        followup_deadline.is_some() || listed.prefix.len() <= limits.mcp_max_tools_per_server
    })
    .await;
    listed.issue = end.issue();
    if let Some(issue) = listed.issue {
        if followup_deadline.is_none() || !received_page {
            return Err(match end {
                ToolListEnd::RequestFailed(error) => format!("tools/list failed: {error}"),
                _ => issue.to_string(),
            });
        }
    }
    Ok(listed)
}

fn schema_contains_file(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            map.contains_key("x-mcp-file") || map.values().any(schema_contains_file)
        }
        Value::Array(values) => values.iter().any(schema_contains_file),
        _ => false,
    }
}

/// Keep draft file schemas out of the ordinary MCP registry: model-produced
/// arguments cannot select or supply operator bytes. Only an explicit configured
/// tool can later be reached by `mcp-upload`.
fn build_inline_tools(
    cfg: &McpServerConfig,
    limits: &Limits,
    listed: &ListedTools,
) -> BTreeMap<String, InlineTool> {
    // A partial or over-limit catalog cannot prove the target is unambiguous.
    if listed.issue.is_some()
        || listed.total > limits.mcp_max_tools_per_server
        || listed.total != listed.prefix.len()
    {
        return BTreeMap::new();
    }
    let mut names = BTreeMap::<&str, usize>::new();
    for tool in &listed.prefix {
        *names.entry(tool.name.as_ref()).or_default() += 1;
    }
    listed
        .prefix
        .iter()
        .filter_map(|tool| {
            let name = tool.name.as_ref();
            let mode = cfg.tools.get(name).copied()?;
            // Count every definition, even one that isn't a file tool.
            if mode == ApprovalMode::Deny || names[name] != 1 || !validate_name(name) {
                return None;
            }
            let schema = Value::Object((*tool.input_schema).clone());
            if schema.get("type").and_then(Value::as_str) != Some("object")
                || schema.to_string().len() > limits.mcp_max_schema_bytes
                || !schema_contains_file(&schema)
            {
                return None;
            }
            Some((name.to_owned(), InlineTool { schema, mode }))
        })
        .collect()
}

fn build_entries(
    cfg: &McpServerConfig,
    limits: &Limits,
    listed: Vec<rmcp::model::Tool>,
) -> (Vec<ToolEntry>, Vec<Rejected>, DeniedNames) {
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
        if schema_contains_file(&schema) {
            reject(
                "x-mcp-file inputs are reserved for the operator-only inline upload CLI",
                &mut rejected,
            );
            continue;
        }
        if schema.get("type").and_then(Value::as_str) != Some("object") {
            reject(
                "inputSchema must be a JSON-Schema object with type=object",
                &mut rejected,
            );
            continue;
        }
        let schema_bytes = schema.to_string().len();
        if schema_bytes > limits.mcp_max_schema_bytes {
            reject(
                &format!(
                    "{SCHEMA_LIMIT_REJECTION} ({schema_bytes} bytes, configured {} bytes)",
                    limits.mcp_max_schema_bytes
                ),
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
            description: desc,
            schema,
            remote_def: (cfg.refresh_before_call || cfg.defers_tools()).then_some(t),
            mode,
        });
    }
    (entries, rejected, denied)
}

struct InlinePlan {
    digest_required: bool,
    field_cap: usize,
}

fn peer_inline_cap(peer: &Peer<RoleClient>, origin: &str) -> Result<usize, HarnessError> {
    let info = peer.peer_info().ok_or_else(|| {
        HarnessError::mcp(
            origin,
            "mcp_inline_upload_refused",
            "the peer did not advertise the draft files extension for modern MCP",
        )
    })?;
    let settings = if info.protocol_version == ProtocolVersion::V_2026_07_28 {
        info.capabilities
            .extensions
            .as_ref()
            .and_then(|extensions| extensions.get(FILES_EXTENSION_ID))
            .cloned()
    } else {
        None
    }
    .ok_or_else(|| {
        HarnessError::mcp(
            origin,
            "mcp_inline_upload_refused",
            "the peer did not advertise the draft files extension for modern MCP",
        )
    })?;
    if settings.get("revision") != FILES_INITIAL_REVISION.map(Value::from).as_ref() {
        return Err(HarnessError::mcp(
            origin,
            "mcp_inline_upload_refused",
            "the peer advertised an unsupported files extension revision",
        ));
    }
    settings
        .get("maxInlineBytes")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or_else(|| {
            HarnessError::mcp(
                origin,
                "mcp_inline_upload_refused",
                "the peer did not advertise a positive usable inline byte limit",
            )
        })
}

fn is_mime(value: &str) -> bool {
    if value.is_empty() || value.len() > MAX_MIME_BYTES || !value.is_ascii() || value.contains(' ')
    {
        return false;
    }
    let Some((kind, subtype)) = value.split_once('/') else {
        return false;
    };
    !kind.is_empty()
        && !subtype.is_empty()
        && !subtype.contains('/')
        && kind
            .bytes()
            .chain(subtype.bytes())
            .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
}

/// Refuse CLI fields that are locally knowable before stdin is consumed or the
/// selected peer starts. Peer-advertised schema and byte-cap checks remain in
/// [`McpHost::upload_inline`] after the one selected connection is established.
pub fn validate_inline_upload_cli_config(
    config: &McpServerConfig,
    tool: &str,
    argument: &str,
    mime_type: &str,
) -> Result<(), HarnessError> {
    if !config
        .inline_files
        .as_ref()
        .is_some_and(|files| files.enabled)
    {
        return Err(HarnessError::mcp(
            &config.name,
            "mcp_inline_upload_refused",
            "inline upload is not explicitly enabled for this origin",
        ));
    }
    if !validate_name(tool) {
        return Err(HarnessError::mcp(
            &config.name,
            "mcp_inline_upload_refused",
            "the selected tool name is not valid for inline upload",
        ));
    }
    if argument.is_empty() {
        return Err(HarnessError::mcp(
            &config.name,
            "mcp_inline_upload_refused",
            "the selected argument must not be empty",
        ));
    }
    if !is_mime(mime_type) {
        return Err(HarnessError::mcp(
            &config.name,
            "mcp_inline_upload_refused",
            "the supplied MIME type is not supported for inline upload",
        ));
    }
    if !matches!(
        config.tools.get(tool),
        Some(ApprovalMode::Allow | ApprovalMode::Ask)
    ) {
        return Err(HarnessError::mcp(
            &config.name,
            "mcp_inline_upload_refused",
            "the selected tool is not explicitly authorized for inline upload",
        ));
    }
    Ok(())
}

/// The inline route deliberately recognizes only a closed FileInput-shaped
/// schema. It is not a JSON Schema implementation: annotations are inert, and
/// every assertion outside `type`, `const`, and `enum` is refused before bytes
/// reach the peer.
const INLINE_SCHEMA_ANNOTATIONS: &[&str] = &[
    "title",
    "description",
    "examples",
    "default",
    "$comment",
    "deprecated",
    "readOnly",
    "writeOnly",
];

fn schema_object<'a>(
    value: &'a Value,
    label: &str,
) -> Result<&'a serde_json::Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("the selected {label} is not an object"))
}

fn allow_schema_keywords(
    object: &serde_json::Map<String, Value>,
    allowed: &[&str],
    label: &str,
) -> Result<(), String> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) && !INLINE_SCHEMA_ANNOTATIONS.contains(&key.as_str()) {
            return Err(format!(
                "the selected {label} uses an unsupported schema keyword"
            ));
        }
    }
    Ok(())
}

fn required_names(
    object: &serde_json::Map<String, Value>,
    label: &str,
) -> Result<BTreeSet<String>, String> {
    let entries = object
        .get("required")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("the selected {label} has no valid required list"))?;
    let mut names = BTreeSet::new();
    for entry in entries {
        let name = entry
            .as_str()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| format!("the selected {label} has no valid required list"))?;
        if !names.insert(name.to_owned()) {
            return Err(format!("the selected {label} has no valid required list"));
        }
    }
    Ok(names)
}

fn require_exact_members(
    object: &serde_json::Map<String, Value>,
    expected: &[&str],
    label: &str,
) -> Result<(), String> {
    let actual = required_names(object, label)?;
    if actual.len() != expected.len() || !expected.iter().all(|name| actual.contains(*name)) {
        return Err(format!(
            "the selected {label} has unsupported required members"
        ));
    }
    Ok(())
}

fn schema_properties<'a>(
    object: &'a serde_json::Map<String, Value>,
    label: &str,
) -> Result<&'a serde_json::Map<String, Value>, String> {
    object
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("the selected {label} has no valid properties"))
}

fn valid_leaf_type(value: &Value, wanted: &str) -> bool {
    match wanted {
        "string" => value.is_string(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        _ => false,
    }
}

fn validate_leaf_schema<'a>(
    schema: &'a Value,
    wanted: &str,
    label: &str,
) -> Result<&'a serde_json::Map<String, Value>, String> {
    let object = schema_object(schema, label)?;
    allow_schema_keywords(object, &["type", "const", "enum"], label)?;
    if object.get("type").and_then(Value::as_str) != Some(wanted) {
        return Err(format!("the selected {label} has an unsupported type"));
    }
    if let Some(value) = object.get("const") {
        if !valid_leaf_type(value, wanted) {
            return Err(format!("the selected {label} has an invalid const"));
        }
    }
    if let Some(values) = object.get("enum").and_then(Value::as_array) {
        if values.is_empty() || !values.iter().all(|value| valid_leaf_type(value, wanted)) {
            return Err(format!("the selected {label} has an invalid enum"));
        }
    } else if object.contains_key("enum") {
        return Err(format!("the selected {label} has an invalid enum"));
    }
    Ok(object)
}

fn validate_leaf_value(
    schema: &Value,
    value: &Value,
    wanted: &str,
    label: &str,
) -> Result<(), String> {
    let object = validate_leaf_schema(schema, wanted, label)?;
    if !valid_leaf_type(value, wanted) {
        return Err(format!("the generated {label} has the wrong type"));
    }
    if object
        .get("const")
        .is_some_and(|expected| expected != value)
    {
        return Err(format!(
            "the generated {label} does not match the selected schema"
        ));
    }
    if let Some(values) = object.get("enum").and_then(Value::as_array) {
        if !values.iter().any(|candidate| candidate == value) {
            return Err(format!(
                "the generated {label} does not match the selected schema"
            ));
        }
    }
    Ok(())
}

fn validate_digest_schema(schema: &Value) -> Result<&serde_json::Map<String, Value>, String> {
    let digest = schema_object(schema, "digest schema")?;
    allow_schema_keywords(
        digest,
        &["type", "properties", "required", "additionalProperties"],
        "digest schema",
    )?;
    if digest.get("type").and_then(Value::as_str) != Some("object")
        || digest.get("additionalProperties") != Some(&Value::Bool(false))
    {
        return Err("the selected digest schema is not a closed object".into());
    }
    let properties = schema_properties(digest, "digest schema")?;
    if properties.len() != 2
        || !properties.contains_key("algorithm")
        || !properties.contains_key("value")
    {
        return Err("the selected digest schema has unsupported properties".into());
    }
    require_exact_members(digest, &["algorithm", "value"], "digest schema")?;
    validate_leaf_schema(&properties["algorithm"], "string", "digest algorithm")?;
    validate_leaf_schema(&properties["value"], "string", "digest value")?;
    Ok(digest)
}

fn validate_inline_shape(
    schema: &Value,
    request: &InlineUploadRequest,
) -> Result<InlinePlan, String> {
    if !is_mime(&request.mime_type) {
        return Err("the supplied MIME type is not supported for inline upload".into());
    }
    let root = schema_object(schema, "tool input schema")?;
    allow_schema_keywords(
        root,
        &["type", "properties", "required", "additionalProperties"],
        "tool input schema",
    )?;
    if root.get("type").and_then(Value::as_str) != Some("object")
        || root.get("additionalProperties") != Some(&Value::Bool(false))
    {
        return Err("the selected tool has no closed direct object input schema".into());
    }
    let root_properties = schema_properties(root, "tool input schema")?;
    if root_properties.len() != 1 || !root_properties.contains_key(&request.argument) {
        return Err("the selected tool does not have one file argument".into());
    }
    require_exact_members(root, &[&request.argument], "tool input schema")?;

    let file = schema_object(&root_properties[&request.argument], "file schema")?;
    allow_schema_keywords(
        file,
        &[
            "type",
            "properties",
            "required",
            "additionalProperties",
            "x-mcp-file",
        ],
        "file schema",
    )?;
    if file.get("type").and_then(Value::as_str) != Some("object")
        || file.get("additionalProperties") != Some(&Value::Bool(false))
    {
        return Err("the selected x-mcp-file schema is not a closed object".into());
    }
    let properties = schema_properties(file, "file schema")?;
    if !properties.keys().all(|name| {
        matches!(
            name.as_str(),
            "id" | "name" | "mimeType" | "size" | "digest" | "data"
        )
    }) || !["id", "mimeType", "size"]
        .iter()
        .all(|name| properties.contains_key(*name))
    {
        return Err("the selected x-mcp-file schema has unsupported properties".into());
    }
    let required = required_names(file, "file schema")?;
    if !required.iter().all(|name| {
        matches!(
            name.as_str(),
            "id" | "mimeType" | "size" | "digest" | "data"
        )
    }) || !["id", "mimeType", "size"]
        .iter()
        .all(|name| required.contains(*name))
    {
        return Err("the selected x-mcp-file schema has unsupported required members".into());
    }
    if request.bytes.is_empty() && required.contains("data") {
        return Err("the selected schema requires data for an empty inline file".into());
    }
    if !request.bytes.is_empty() && !properties.contains_key("data") {
        return Err("the selected schema cannot accept inline data".into());
    }
    validate_leaf_schema(&properties["id"], "string", "file id")?;
    validate_leaf_schema(&properties["mimeType"], "string", "file MIME type")?;
    validate_leaf_schema(&properties["size"], "integer", "file size")?;
    if let Some(data) = properties.get("data") {
        validate_leaf_schema(data, "string", "file data")?;
    }
    if let Some(name) = properties.get("name") {
        validate_leaf_schema(name, "string", "file name")?;
    }
    if let Some(digest) = properties.get("digest") {
        validate_digest_schema(digest)?;
    }
    let digest_required = required.contains("digest");
    if digest_required && !properties.contains_key("digest") {
        return Err("the selected schema requires an invalid digest".into());
    }

    let descriptor = file
        .get("x-mcp-file")
        .and_then(Value::as_object)
        .ok_or("the selected argument is not marked with x-mcp-file")?;
    if !descriptor
        .keys()
        .all(|key| matches!(key.as_str(), "maxSize" | "accept"))
    {
        return Err("x-mcp-file uses an unsupported descriptor member".into());
    }
    let field_cap = match descriptor.get("maxSize") {
        None => usize::MAX,
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or("x-mcp-file maxSize is not a usable non-negative integer")?,
        Some(_) => return Err("x-mcp-file maxSize is not a usable non-negative integer".into()),
    };
    if let Some(accept) = descriptor.get("accept") {
        let accepts = accept
            .as_array()
            .ok_or("x-mcp-file accept is not an array")?;
        if accepts.is_empty()
            || !accepts
                .iter()
                .all(|entry| entry.as_str().is_some_and(is_mime))
            || !accepts
                .iter()
                .any(|entry| entry.as_str() == Some(&request.mime_type))
        {
            return Err("the supplied MIME type is not accepted by x-mcp-file".into());
        }
    }
    Ok(InlinePlan {
        digest_required,
        field_cap,
    })
}

fn validate_inline_upload(
    schema: &Value,
    request: &InlineUploadRequest,
    local_cap: usize,
    peer_cap: usize,
) -> Result<InlinePlan, String> {
    let plan = validate_inline_shape(schema, request)?;
    if request.bytes.len() > local_cap.min(peer_cap).min(plan.field_cap) {
        return Err("the supplied bytes exceed an inline upload limit".into());
    }
    Ok(plan)
}

fn validate_generated_inline_arguments(
    schema: &Value,
    request: &InlineUploadRequest,
    arguments: &Value,
) -> Result<(), String> {
    validate_inline_shape(schema, request)?;
    let root = schema_object(schema, "tool input schema")?;
    let root_properties = schema_properties(root, "tool input schema")?;
    let file_schema = schema_object(&root_properties[&request.argument], "file schema")?;
    let file_properties = schema_properties(file_schema, "file schema")?;
    let required = required_names(file_schema, "file schema")?;

    let argument_map = arguments
        .as_object()
        .filter(|map| map.len() == 1 && map.contains_key(&request.argument))
        .ok_or("the generated request does not have the selected file argument")?;
    let file = argument_map[&request.argument]
        .as_object()
        .ok_or("the generated file argument is not an object")?;
    if !required.iter().all(|name| file.contains_key(name))
        || file.keys().any(|name| !file_properties.contains_key(name))
        || file.keys().any(|name| {
            !matches!(
                name.as_str(),
                "id" | "mimeType" | "size" | "digest" | "data"
            )
        })
    {
        return Err("the generated file does not match the selected properties".into());
    }
    if request.bytes.is_empty() {
        if file.contains_key("data") {
            return Err("the generated empty file must omit data".into());
        }
    } else if !file.contains_key("data") {
        return Err("the generated non-empty file has no data".into());
    }
    validate_leaf_value(&file_properties["id"], &file["id"], "string", "file id")?;
    validate_leaf_value(
        &file_properties["mimeType"],
        &file["mimeType"],
        "string",
        "file MIME type",
    )?;
    validate_leaf_value(
        &file_properties["size"],
        &file["size"],
        "integer",
        "file size",
    )?;
    if let Some(data) = file.get("data") {
        validate_leaf_value(&file_properties["data"], data, "string", "file data")?;
    }
    if let Some(digest) = file.get("digest") {
        let digest_schema = validate_digest_schema(&file_properties["digest"])?;
        let digest_properties = schema_properties(digest_schema, "digest schema")?;
        let digest = digest
            .as_object()
            .filter(|map| {
                map.len() == 2 && map.contains_key("algorithm") && map.contains_key("value")
            })
            .ok_or("the generated digest is not a complete object")?;
        validate_leaf_value(
            &digest_properties["algorithm"],
            &digest["algorithm"],
            "string",
            "digest algorithm",
        )?;
        validate_leaf_value(
            &digest_properties["value"],
            &digest["value"],
            "string",
            "digest value",
        )?;
    }
    Ok(())
}

fn complete_inline_ack(result: &rmcp::model::CallToolResult) -> bool {
    // rmcp can deserialize a legacy missing resultType or default missing
    // content. This modern inline-only route requires an explicit complete
    // discriminator and explicit non-error acknowledgement, never a default.
    result
        .result_type
        .as_ref()
        .is_some_and(|kind| kind.is_complete())
        && result.is_error == Some(false)
}

fn peer_requested_out_of_band(result: &rmcp::model::CallToolResult) -> bool {
    // This closed inline-only route supports no Files result extensions. Reject
    // the whole reserved namespace without inspecting its values so downloads,
    // malformed shapes, and future extension forms cannot direct follow-up work.
    if result
        .meta
        .as_ref()
        .is_some_and(|meta| meta.0.contains_key("io.modelcontextprotocol/files"))
    {
        return true;
    }

    // Do not deserialize any extension-specific response payload. A complete
    // result containing a link or embedded resource is never an inline receipt;
    // fail closed rather than following it or exposing it.
    serde_json::to_value(result)
        .ok()
        .and_then(|value| value.get("content").and_then(Value::as_array).cloned())
        .is_some_and(|content| {
            content.iter().any(|item| {
                matches!(
                    item.get("type").and_then(Value::as_str),
                    Some("resource_link" | "resource")
                )
            })
        })
}

fn sha256_base64url(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    crate::image::base64_encode(&digest)
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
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
    /// True only for this connection's explicit, modern task grant.
    tasks_enabled: bool,
    refresh: Option<(Arc<Limits>, rmcp::model::Tool)>,
    validator: Option<OnceLock<Option<SchemaValidator>>>,
    oauth: Option<Arc<SessionSlot>>,
    limits: Limits,
}

impl Server {
    fn runtime_tool(&self, limits: &Limits, t: &ToolEntry) -> McpTool {
        McpTool {
            full_name: t.full_name.clone(),
            server_tool: t.server_tool.clone(),
            description: format!(
                "[MCP server `{}`, untrusted description] {}",
                self.name, t.description
            ),
            schema: t.schema.clone(),
            peer: self.peer.clone(),
            call_timeout: Duration::from_secs(limits.mcp_call_timeout_secs),
            max_result_bytes: limits.mcp_max_result_bytes,
            tasks_enabled: self.tasks_enabled,
            refresh: self.refresh_limits.clone().zip(t.remote_def.clone()),
            validator: self.defer_tools.then(OnceLock::new),
            oauth: self.oauth.clone(),
            limits: limits.clone(),
        }
    }
}

/// A new scope is allocated for each run. Changes only reach the next request.
#[derive(Default)]
pub(crate) struct DeferredSelection(Mutex<BTreeMap<String, usize>>);

impl DeferredSelection {
    pub(crate) fn names(&self) -> BTreeSet<String> {
        self.0
            .lock()
            .expect("deferred tool selection lock poisoned")
            .keys()
            .cloned()
            .collect()
    }

    fn select(&self, tool: &McpTool) -> Result<(), ToolError> {
        const MAX_ACTIVE: usize = 8;
        const MAX_SCHEMA_BYTES: usize = 32 * 1024;
        let bytes = json!({
            "name": tool.full_name,
            "description": tool.description,
            "parameters": tool.schema,
        })
        .to_string()
        .len()
        .saturating_add(128);
        let mut selected = self
            .0
            .lock()
            .expect("deferred tool selection lock poisoned");
        if selected.contains_key(&tool.full_name) {
            return Ok(());
        }
        if selected.len() >= MAX_ACTIVE
            || selected
                .values()
                .fold(bytes, |sum, bytes| sum.saturating_add(*bytes))
                > MAX_SCHEMA_BYTES
        {
            return Err(ToolError::Failed(
                "deferred MCP schema allowance reached (8 selections, 32 KiB total); use an already selected tool or report which additional tool is needed".into(),
            ));
        }
        selected.insert(tool.full_name.clone(), bytes);
        Ok(())
    }
}

const MAX_QUERY_BYTES: usize = 128;
const SEARCH_PAGE: usize = 8;
const NAME_PAGE: usize = 24;

struct CatalogEntry {
    server: String,
    tool: Arc<McpTool>,
    search_name: String,
    search_text: String,
    excerpt: String,
}

fn search_excerpt(description: &str) -> String {
    let clean = description
        .split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let (mut excerpt, cut) = truncate_utf8(&clean, 160);
    if cut {
        excerpt.push('…');
    }
    excerpt
}

impl CatalogEntry {
    fn score(&self, query: &str, terms: &[&str]) -> Option<u32> {
        if self.search_name == query {
            return Some(u32::MAX);
        }
        if self.tool.server_tool.eq_ignore_ascii_case(query) {
            return Some(u32::MAX - 1);
        }
        terms.iter().try_fold(0, |score, term| {
            if self.search_name.contains(term) {
                Some(score + 4)
            } else if self.search_text.contains(term) {
                Some(score + 1)
            } else {
                None
            }
        })
    }
}

#[derive(Clone)]
struct McpDiscover {
    name: String,
    tools: Arc<BTreeMap<String, CatalogEntry>>,
    unavailable: Arc<BTreeMap<String, &'static str>>,
    selection: Option<Arc<DeferredSelection>>,
}

impl McpDiscover {
    fn browse(&self, args: &serde_json::Map<String, Value>) -> Result<ToolOutput, ToolError> {
        let mut query = None;
        let mut server = None;
        let mut offset = 0;
        for (key, value) in args {
            match key.as_str() {
                "query" => {
                    query = Some(
                        value
                            .as_str()
                            .filter(|s| s.len() <= MAX_QUERY_BYTES)
                            .ok_or_else(|| {
                                ToolError::Failed(
                                    "MCP query must be a string of up to 128 UTF-8 bytes".into(),
                                )
                            })?
                            .trim()
                            .to_lowercase(),
                    );
                }
                "server" => {
                    server = Some(
                        value
                            .as_str()
                            .filter(|name| {
                                !name.is_empty()
                                    && name.len() <= 24
                                    && name.bytes().all(|c| {
                                        c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'
                                    })
                            })
                            .ok_or_else(|| {
                                ToolError::Failed("invalid configured MCP server name".into())
                            })?,
                    );
                }
                "offset" => {
                    offset = value
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .ok_or_else(|| {
                            ToolError::Failed("invalid MCP catalog page offset".into())
                        })?;
                }
                _ => {
                    return Err(ToolError::Failed(
                        "use query, server and offset to browse, or only tool to select".into(),
                    ))
                }
            }
        }
        let entries = self
            .tools
            .iter()
            .filter(|(_, entry)| server.is_none_or(|s| s == entry.server));
        let (tools, total) = if let Some(query) = query.as_deref() {
            let terms: Vec<_> = query
                .split(|c: char| !c.is_alphanumeric())
                .filter(|term| !term.is_empty())
                .collect();
            if terms.is_empty() || terms.len() > 12 {
                return Err(ToolError::Failed(
                    "supply 1 to 12 short MCP search terms".into(),
                ));
            }
            let mut ranked: Vec<_> = entries
                .filter_map(|(name, entry)| {
                    entry.score(query, &terms).map(|score| (score, name, entry))
                })
                .collect();
            ranked.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
            let page: Vec<_> = ranked
                .iter()
                .skip(offset)
                .take(SEARCH_PAGE)
                .map(|(_, name, entry)| {
                    json!({"tool": name, "untrusted_description": entry.excerpt})
                })
                .collect();
            (page, ranked.len())
        } else {
            let total = entries.clone().count();
            let page = entries
                .skip(offset)
                .take(NAME_PAGE)
                .map(|(name, _)| json!(name))
                .collect();
            (page, total)
        };
        if offset > total {
            return Err(ToolError::Failed(
                "invalid MCP catalog page offset for this search".into(),
            ));
        }
        let next = offset + tools.len();
        let mut result = json!({"tools": tools, "next_offset": (next < total).then_some(next)});
        let mut unavailable = self
            .unavailable
            .iter()
            .filter(|(origin, _)| server.is_none_or(|server| server == origin.as_str()));
        let notices: Vec<_> = unavailable
            .by_ref()
            .take(SEARCH_PAGE)
            .map(|(origin, issue)| json!({"server": origin, "reason": issue}))
            .collect();
        if !notices.is_empty() {
            result["unavailable_servers"] = json!(notices);
            if unavailable.next().is_some() {
                result["more_unavailable_servers"] = json!(true);
            }
        }
        Ok(ToolOutput {
            text: result.to_string(),
        })
    }
}

#[async_trait]
impl Tool for McpDiscover {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        r#"Find approved MCP tools with query and optional server. Omit query to browse names. Pass next_offset as offset with the same filters. To load a schema, send only {"tool":"mcp__server__tool"} using the exact qualified name. Use the tool once offered on the next request. New and resumed runs start with no selections."#
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type":"object", "properties":{
                "tool":{"type":"string","maxLength":MAX_FULL_NAME},
                "query":{"type":"string","maxLength":MAX_QUERY_BYTES},
                "server":{"type":"string","maxLength":24},
                "offset":{"type":"integer","minimum":0}
            },
            "additionalProperties":false
        })
    }
    fn effect(&self) -> Effect {
        Effect::ReadOnly
    }
    async fn call(
        &self,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let Some(selection) = &self.selection else {
            return Err(ToolError::Failed(
                "MCP discovery is only available in an active working-agent run".into(),
            ));
        };
        let map = args
            .as_object()
            .ok_or_else(|| ToolError::Failed("MCP discovery arguments must be an object".into()))?;
        if let Some(name) = map.get("tool") {
            if map.len() != 1 {
                return Err(ToolError::Failed(
                    r#"select using only {"tool":"mcp__server__tool"} with the exact qualified name"#.into(),
                ));
            }
            let name = name
                .as_str()
                .filter(|name| validate_name(name))
                .ok_or_else(|| {
                    ToolError::Failed("select using one exact qualified MCP tool name".into())
                })?;
            let Some(entry) = self.tools.get(name) else {
                if let Some((server, issue)) =
                    tool_server(name).and_then(|server| self.unavailable.get_key_value(server))
                {
                    return Err(ToolError::Failed(format!(
                        "MCP tool `{name}` is unavailable. MCP server `{server}`: {issue}"
                    )));
                }
                return Err(ToolError::Failed(
                    "tool is not in the approved deferred MCP catalog; search or browse for its exact qualified name".into()
                ));
            };
            let tool = &entry.tool;
            tool.verify_live_definition(cancel).await?;
            tool.input_validator()?;
            selection.select(tool)?;
            Ok(ToolOutput {
                text: format!(
                    "Selected {} starting with the next model request in this run. New and resumed runs require a new selection.",
                    tool.full_name
                ),
            })
        } else {
            self.browse(map)
        }
    }
}

impl McpTool {
    fn input_validator(&self) -> Result<Option<&SchemaValidator>, ToolError> {
        let Some(cache) = &self.validator else {
            return Ok(None);
        };
        cache
            .get_or_init(|| jsonschema::validator_for(&self.schema).ok())
            .as_ref()
            .map(Some)
            .ok_or_else(|| {
                ToolError::Failed(
                    "MCP input schema could not be validated locally; tool was not dispatched"
                        .into(),
                )
            })
    }

    async fn prepare_oauth(
        &self,
        slot: &SessionSlot,
        cancel: &CancellationToken,
    ) -> Result<Lease, ToolError> {
        let prepare = async {
            let lease = slot.acquire(true).map_err(|_| ())?;
            slot.attest(&lease, cancel).await.map_err(|_| ())?;
            let current = {
                let _permit = slot.gate.enter(&lease, Phase::Listing)?;
                list_oauth_tool(&self.peer, &self.limits, &self.server_tool)
                    .await
                    .ok_or(())?
            };
            if self
                .refresh
                .as_ref()
                .is_some_and(|(_, pinned)| pinned != &current)
            {
                return Err(());
            }
            // Re-attest after validating the exact live definition. Only the
            // actual tool call holds the returned lease through dispatch.
            slot.attest(&lease, cancel).await.map_err(|_| ())?;
            Ok::<_, ()>(lease)
        };
        let prepared = tokio::select! { biased;
            _ = cancel.cancelled() => return Err(ToolError::Interrupted("OAuth tool authorization cancelled".into())),
            result = tokio::time::timeout(self.call_timeout, prepare) => result,
        };
        prepared.ok().and_then(Result::ok).ok_or_else(|| {
            ToolError::Failed(
                "OAuth credential or read-only tool binding refused before dispatch".into(),
            )
        })
    }

    async fn verify_live_definition(&self, cancel: &CancellationToken) -> Result<(), ToolError> {
        let Some((limits, pinned)) = &self.refresh else {
            return Ok(());
        };
        if let Some(slot) = &self.oauth {
            return self.prepare_oauth(slot, cancel).await.map(drop);
        }
        let mut matches = 0usize;
        let mut matches_fingerprint = false;
        let end = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ToolError::Failed(
                "MCP definition check cancelled; tool was not dispatched".into())),
            result = tokio::time::timeout(self.call_timeout, scan_tool_pages(&self.peer, limits, None, |page| {
                for definition in page {
                    if definition.name.as_ref() == self.server_tool {
                        matches += 1;
                        matches_fingerprint = &definition == pinned;
                    }
                }
                true
            })) => result,
        };
        // A matching definition on a prefix cannot rule out duplicate names
        // or a later access failure. Only a terminal scan can admit the call.
        if !matches!(end, Ok(ToolListEnd::Terminal)) {
            let issue = end
                .ok()
                .and_then(|end| end.issue())
                .unwrap_or("MCP catalog verification timed out. Check server availability or limits.mcp_call_timeout_secs.");
            return Err(ToolError::Failed(format!(
                "MCP tool was not dispatched (`{}`). {issue}",
                self.full_name
            )));
        }
        if matches != 1 || !matches_fingerprint {
            return Err(ToolError::Failed(
                "MCP definition missing, changed, or duplicated after connection; tool was not dispatched".into(),
            ));
        }
        Ok(())
    }
}

impl McpTool {
    fn task_interrupted() -> ToolError {
        ToolError::Interrupted(
            "MCP task did not yield a terminal result before the call boundary; effect may be unknown"
                .into(),
        )
    }

    async fn poll_task(
        &self,
        seed: rmcp::model::CreateTaskResult,
        cancel: &CancellationToken,
        deadline: tokio::time::Instant,
    ) -> Result<ToolOutput, ToolError> {
        // The task ID is opaque transport data: retain it only to bind the
        // exact peer's get/cancel requests and never include it in output.
        let task_id = seed.task.task_id;
        let mut interval_ms = seed.task.poll_interval_ms.unwrap_or(100).max(1);
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(Self::task_interrupted());
            }
            let delay = Duration::from_millis(interval_ms).min(deadline.duration_since(now));
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(Self::task_interrupted()),
                _ = tokio::time::sleep(delay) => {}
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(Self::task_interrupted());
            }
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(Self::task_interrupted()),
                next = tokio::time::timeout_at(deadline, self.peer.get_task(GetTaskParams::new(task_id.clone()))) => {
                    match next {
                        Ok(Ok(next)) => next,
                        Ok(Err(_)) | Err(_) => return Err(Self::task_interrupted()),
                    }
                }
            };
            // rmcp confirms only the `tasks/get` response type. Bind the
            // returned state to this call's opaque handle before accepting its
            // suggested interval, payload, or cancellation instruction.
            if next.task.task.task_id != task_id {
                return Err(Self::task_interrupted());
            }
            interval_ms = next
                .task
                .task
                .poll_interval_ms
                .unwrap_or(interval_ms)
                .max(1);
            match next.task.payload {
                TaskPayload::Working => continue,
                TaskPayload::Completed { result } => {
                    // Tasks carry an untyped object; require the exact decoder
                    // used for a direct `tools/call` completion before publish.
                    let result: CallToolResult = serde_json::from_value(Value::Object(result))
                        .map_err(|_| Self::task_interrupted())?;
                    let v = serde_json::to_value(result).unwrap_or(Value::Null);
                    let (is_error, text) = map_result(&v, self.max_result_bytes);
                    return if is_error {
                        Err(ToolError::Failed(format!(
                            "[mcp tool error (isError=true)] {text}"
                        )))
                    } else {
                        Ok(ToolOutput { text })
                    };
                }
                TaskPayload::Failed { .. } | TaskPayload::Cancelled => {
                    return Err(ToolError::Failed(
                        "[mcp] task did not complete successfully".into(),
                    ));
                }
                TaskPayload::InputRequired { .. } => {
                    // This non-interactive slice never invents input. The
                    // acknowledgement is only cancellation intent; the result
                    // remains unknown unless a later poll proved it terminal.
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {}
                        _ = tokio::time::timeout_at(
                            deadline,
                            self.peer.cancel_task(CancelTaskParams::new(task_id)),
                        ) => {}
                    }
                    return Err(Self::task_interrupted());
                }
                _ => return Err(Self::task_interrupted()),
            }
        }
    }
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
    fn precheck(&self, args: &Value) -> Result<(), ToolError> {
        if let Some(validator) = self.input_validator()? {
            validator.validate(args).map_err(|_| {
                ToolError::Failed("arguments do not match the selected MCP input schema; correct the call before retrying".into())
            })?;
        }
        Ok(())
    }
    async fn call(
        &self,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let Value::Object(map) = args else {
            return Err(ToolError::Failed("arguments must be a JSON object".into()));
        };
        self.precheck(args)?;
        let oauth_lease = if let Some(slot) = &self.oauth {
            if !map.is_empty() {
                return Err(ToolError::Failed(
                    "OAuth tool requires empty arguments".into(),
                ));
            }
            Some(self.prepare_oauth(slot, cancel).await?)
        } else {
            self.verify_live_definition(cancel).await?;
            None
        };
        let _authorization = self
            .oauth
            .as_ref()
            .zip(oauth_lease.as_ref())
            .map(|(slot, lease)| {
                slot.gate
                    .enter(lease, Phase::Call(self.server_tool.clone()))
            })
            .transpose()
            .map_err(|_| ToolError::Failed("OAuth MCP dispatch authorization refused".into()))?;
        let mut params = CallToolRequestParams::new(self.server_tool.clone());
        params.arguments = Some(map.clone());
        let deadline = tokio::time::Instant::now() + self.call_timeout;
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(ToolError::Interrupted("cancelled while the MCP call was in flight".into()))
            }
            r = tokio::time::timeout_at(deadline, self.peer.call_tool_once(params)) => r,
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
        if oauth_lease.is_some() && resp.is_err() {
            return Err(ToolError::Failed("OAuth MCP tool response failed".into()));
        }
        match resp {
            Ok(CallToolResponse::Complete(res)) => {
                let v = serde_json::to_value(&res).unwrap_or(Value::Null);
                if oauth_lease.as_ref().is_some_and(|lease| lease.reflects_secret(&v)) {
                    return Err(ToolError::Failed("OAuth MCP result refused because it reflected credential material".into()));
                }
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
            Ok(CallToolResponse::Task(task)) if self.tasks_enabled => {
                self.poll_task(task, cancel, deadline).await
            }
            // Never poll an unsolicited or unnegotiated task. It may already
            // represent a remote effect, so preserve the engine's unknown-effect
            // fence rather than recording an ordinary terminal tool failure.
            Ok(CallToolResponse::Task(_)) => Err(Self::task_interrupted()),
            Ok(_) => Err(ToolError::Failed(
                "[mcp] the server returned an unsupported response type".into(),
            )),
            Err(ServiceError::McpError(e)) => Err(ToolError::Failed(format!(
                "[mcp protocol error {}] {}",
                e.code.0, e.message
            ))),
            Err(ServiceError::UnexpectedResponse) if self.tasks_enabled => {
                Err(Self::task_interrupted())
            }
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
                     "tool_schema_exposure": {"default": "on_demand", "keyword_search": true},
                     "resources": {"read": "skills_only_opt_in", "list": false, "subscribe": false},
                     "prompts": false, "sampling": false, "elicitation": false,
                     "roots": false, "completions": false, "logging": false, "oauth": false,
                     "tasks": "foreground_opt_in_2026_07_28_non_interactive_non_persistent"}
    })
}

/// One local operator qualification, separate from runtime/model grants. Reuses
/// the existing SDK transport, capabilities, bounded discovery and call path.
/// The supplied TLS client forbids redirects. Arguments and replies are never
/// recorded; the caller re-attests the credential immediately before the call.
fn lease_oauth_transport(
    slot: &SessionSlot,
    url: &str,
) -> StreamableHttpClientTransport<LeaseClient> {
    let mut cfg =
        rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(url);
    cfg.reinit_on_expired_session = false;
    cfg.allow_stateless = true;
    cfg.max_concurrent_requests = 1;
    cfg.retry_config = Arc::<rmcp::transport::common::client_side_sse::NeverRetry>::default();
    StreamableHttpClientTransport::with_client(
        LeaseClient {
            inner: slot.transport_client(),
            gate: slot.gate.clone(),
        },
        cfg,
    )
}

fn oauth_transport(
    client: reqwest::Client,
    url: &str,
    access_token: &str,
) -> Result<StreamableHttpClientTransport<reqwest::Client>, ()> {
    let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {access_token}"))
        .map_err(|_| ())?;
    auth.set_sensitive(true);
    let mut cfg =
        rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(url)
            .custom_headers(std::collections::HashMap::from([(
                reqwest::header::AUTHORIZATION,
                auth,
            )]));
    cfg.reinit_on_expired_session = false;
    cfg.allow_stateless = true;
    cfg.max_concurrent_requests = 1;
    cfg.retry_config = Arc::<rmcp::transport::common::client_side_sse::NeverRetry>::default();
    Ok(StreamableHttpClientTransport::with_client(
        client.clone(),
        cfg,
    ))
}

async fn list_oauth_tool(
    peer: &Peer<RoleClient>,
    limits: &Limits,
    tool_name: &str,
) -> Option<rmcp::model::Tool> {
    let mut listed = Vec::new();
    let mut over_limit = false;
    let end = scan_tool_pages(peer, limits, None, |page| {
        over_limit = listed.len().saturating_add(page.len()) > limits.mcp_max_tools_per_server;
        if over_limit {
            return false;
        }
        listed.extend(page);
        true
    })
    .await;
    if over_limit || !matches!(end, ToolListEnd::Terminal) {
        return None;
    }
    let tool = exact_oauth_tool(listed, tool_name)?;
    (Value::Object((*tool.input_schema).clone())
        .to_string()
        .len()
        <= limits.mcp_max_schema_bytes)
        .then_some(tool)
}

fn exact_oauth_tool(listed: Vec<rmcp::model::Tool>, tool_name: &str) -> Option<rmcp::model::Tool> {
    let mut candidates = listed.into_iter().filter(|tool| tool.name == tool_name);
    let tool = candidates.next()?;
    if candidates.next().is_some()
        || tool
            .annotations
            .as_ref()
            .is_none_or(|a| a.read_only_hint != Some(true) || a.open_world_hint != Some(false))
    {
        return None;
    }
    let schema = &tool.input_schema;
    if schema.get("type").and_then(Value::as_str) != Some("object")
        || schema.get("additionalProperties").and_then(Value::as_bool) != Some(false)
        || schema
            .get("properties")
            .is_some_and(|v| v.as_object().is_none_or(|m| !m.is_empty()))
        || schema
            .get("required")
            .is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty()))
        || schema.keys().any(|k| {
            !matches!(
                k.as_str(),
                "type"
                    | "properties"
                    | "required"
                    | "additionalProperties"
                    | "description"
                    | "title"
                    | "$schema"
            )
        })
    {
        return None;
    }
    Some(tool)
}

#[cfg(test)]
mod operator_probe_tests;

pub(crate) async fn probe_operator_read_only<F, Fut>(
    client: reqwest::Client,
    url: &str,
    access_token: &str,
    tool_name: &str,
    attest: F,
) -> Result<(), ()>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<()>>,
{
    if tool_name.is_empty()
        || tool_name.len() > MAX_FULL_NAME
        || !tool_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(());
    }
    let make_transport = || oauth_transport(client.clone(), url, access_token);
    let handler = || Handler {
        info: client_info(false, false),
        tools_changed: Arc::default(),
    };
    let mut service = match handler()
        .serve_with_lifecycle(make_transport()?, lifecycle(false))
        .await
    {
        Ok(s) => s,
        Err(e) => {
            if e.is_authorization_required() || !map_init_error("oauth-probe", e, "").1 {
                return Err(());
            }
            let mut legacy = handler();
            legacy.info.protocol_version = ProtocolVersion::V_2025_11_25;
            legacy
                .serve_with_lifecycle(make_transport()?, ClientLifecycleMode::Initialize)
                .await
                .map_err(|_| ())?
        }
    };
    let result = async {
        let peer = service.peer();
        let info = peer.peer_info().ok_or(())?;
        if !accepted_versions().contains(&info.protocol_version) {
            return Err(());
        }
        let limits = Limits::default();
        list_oauth_tool(peer, &limits, tool_name).await.ok_or(())?;
        attest().await.map_err(|_| ())?;
        let mut params = CallToolRequestParams::new(tool_name.to_owned());
        params.arguments = Some(serde_json::Map::new());
        match peer.call_tool_once(params).await.map_err(|_| ())? {
            CallToolResponse::Complete(result) if result.is_error != Some(true) => Ok(()),
            _ => Err(()),
        }
    }
    .await;
    let _ = service.close_with_timeout(Duration::from_secs(2)).await;
    result
}

#[cfg(all(test, target_os = "linux"))]
mod owned_workboard_database_tests {
    use super::stdio_process_has_file;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    use std::process::{Command, Stdio};

    #[test]
    fn database_check_observes_the_owned_process_descriptor_not_the_path() {
        let files = tempfile::tempdir().unwrap();
        let path = files.path().join("board.sqlite");
        let original = files.path().join("original.sqlite");
        std::fs::write(&path, b"disposable original").unwrap();
        let md = std::fs::metadata(&path).unwrap();
        let pinned = (md.dev(), md.ino());
        let mut child = Command::new("/bin/sh")
            .args(["-c", r#"exec 7<"$1"; printf r; read -r _"#, "fixture"])
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0];
        child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"r");
        std::fs::rename(&path, &original).unwrap();
        std::fs::write(&path, b"disposable replacement").unwrap();
        let new = std::fs::metadata(&path).unwrap();
        let pid = child.id();
        let old_match = stdio_process_has_file(pid, pinned);
        let replaced_match = stdio_process_has_file(pid, (new.dev(), new.ino()));
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(old_match.unwrap());
        assert!(!replaced_match.unwrap());
    }
}
