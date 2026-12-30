//! ACP (Agent Client Protocol, agentclientprotocol.com) agent surface over
//! stdio and operator-configured WebSocket connections.
//!
//! This is a thin protocol adapter: every prompt turn runs the same
//! [`Engine::run`](crate::Engine::run) (same policy, journal, limits) as the
//! CLI. ACP updates and the CLI's JSONL are two renderings of the same engine
//! events (`events::Event`). stdout carries protocol frames only; logs go to
//! stderr. Protocol/crate versions and the supported-method matrix are in
//! `docs/PROTOCOLS.md`.

use crate::config::{ClientMcpMode, Loaded, McpServerConfig, McpSource, McpTransport};
use crate::engine::{AcpCancellation, RunOutcome, RunRequest, RunStatus};
use crate::events::{Envelope, Event, EventSink, NullSink};
use crate::goal::view::GoalView;
use crate::journal::{valid_session_id, Record, SessionStore};
use crate::policy::{ApprovalDecision, ApprovalRequest, Approver};
use crate::{build_engine_with, connect_mcp, permitted_workspace, EngineOptions, HarnessError};
use agent_client_protocol as acp;
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema as s;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{Agent, Client};
use async_trait::async_trait;
use futures::{Sink, Stream};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

mod commands;
mod controls;
mod planning;
mod question;
mod skill_picker;
mod steering;
mod websocket;

pub use websocket::serve_websocket;

/// Largest accepted protocol frame (one JSON-RPC line). A longer line closes
/// the connection (the peer is told nothing: the frame cannot be trusted to
/// have a usable id); it is not buffered beyond this bound.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Largest accepted prompt text after content blocks are joined.
pub const MAX_PROMPT_BYTES: usize = 1024 * 1024;
/// Aggregate UTF-8 bytes of inline editor selections, including their framing.
const MAX_SELECTION_BYTES: usize = 64 * 1024;
const SELECTION_START: &str = "[Untrusted text selected in the editor]\n";
const SELECTION_END: &str = "\n[End of editor selection]";
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const INVENTORY_PAGE_SIZE: usize = 50;
const INVENTORY_DIGEST_BYTES: usize = 32;
const INVENTORY_CURSOR_BYTES: usize = INVENTORY_DIGEST_BYTES + 64;

type Conn = ConnectionTo<Client>;

const GOAL_STATUS_CAPABILITY: &str = "soulsteads/goal-status";

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, acp::JsonRpcNotification)]
#[serde(transparent)]
#[notification(method = "_soulsteads/goal-status")]
struct GoalStatusNotification(GoalView);

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, acp::JsonRpcRequest)]
#[request(method = "session/prompt", response = s::PromptResponse)]
#[serde(try_from = "Value")]
struct PromptRequest(s::PromptRequest);

impl TryFrom<Value> for PromptRequest {
    type Error = serde_json::Error;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        // The SDK uses an untagged union and silently accepts both text and
        // blob fields as text. Refuse that shape before the SDK loses it.
        if let Some(blocks) = value.get("prompt").and_then(Value::as_array) {
            for block in blocks {
                if block["type"].as_str() != Some("resource") {
                    continue;
                }
                if block["resource"].get("text").is_some()
                    && block["resource"].get("blob").is_some()
                {
                    return Err(serde::de::Error::custom(
                        "an embedded resource must carry either text or binary data",
                    ));
                }
                // Enforce routing on the raw block as the SDK can discard
                // optional annotations when other fields are malformed.
                if let Some(audience) = block["annotations"]
                    .get("audience")
                    .filter(|audience| !audience.is_null())
                {
                    let Some(roles) = audience.as_array() else {
                        return Err(serde::de::Error::custom("invalid embedded text audience"));
                    };
                    if roles
                        .iter()
                        .any(|role| !matches!(role.as_str(), Some("user" | "assistant")))
                    {
                        return Err(serde::de::Error::custom("invalid embedded text audience"));
                    }
                    if !roles.iter().any(|role| role.as_str() == Some("assistant")) {
                        return Err(serde::de::Error::custom(
                            "embedded text is not addressed to the assistant",
                        ));
                    }
                }
            }
        }
        serde_json::from_value(value).map(Self)
    }
}

struct Session {
    workspace: PathBuf,
    /// These selections apply while this editor attachment is open.
    selection: Mutex<controls::Selection>,
    picker: OnceLock<skill_picker::Picker>,
    /// MCP servers the ACP client supplied for this session (stdio only), when
    /// the operator enabled `acp.client_mcp_servers`. Every tool asks.
    client_mcp: Vec<McpServerConfig>,
    active: Mutex<Option<ActiveTurn>>,
    closing: AtomicBool,
    settled: tokio::sync::Notify,
    fresh_goal: Option<crate::engine::FreshGoalSession>,
}

impl Session {
    fn new(
        workspace: PathBuf,
        client_mcp: Vec<McpServerConfig>,
        fresh_goal: Option<crate::engine::FreshGoalSession>,
        planning_mode: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            workspace,
            selection: Mutex::new(controls::Selection::attachment(planning_mode)),
            picker: OnceLock::new(),
            client_mcp,
            active: Mutex::new(None),
            closing: AtomicBool::new(false),
            settled: tokio::sync::Notify::new(),
            fresh_goal,
        })
    }
}

struct PromptTurn {
    session: Arc<Session>,
    sid: String,
    input: PromptInput,
    selection: controls::Selection,
    cancel: CancellationToken,
    acp_cancellation: Option<AcpCancellation>,
}

struct ActiveTurn {
    cancel: CancellationToken,
    /// Published by this connection's event sink after inbox activation.
    run_id: Option<String>,
}

enum PromptInput {
    Task(String, Vec<crate::image::ImageRef>),
    LocalSkill { task: String, name: String },
    SessionCommand(commands::Command),
    Retry,
}

struct Shared {
    loaded: Arc<Loaded>,
    home: PathBuf,
    initialized: AtomicBool,
    goal_status: OnceLock<bool>,
    operator_questions: OnceLock<bool>,
    stdio_config_options: OnceLock<bool>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    pending_load: Mutex<Option<String>>,
    runs: Mutex<tokio::task::JoinSet<()>>,
    corrections: Mutex<steering::Corrections>,
    remote: Option<RemoteAttachment>,
}

/// A listener has one workspace and principal. Leases guard the handoff
/// between its connections; the engine's journal lock still protects writes
/// against other processes.
struct RemoteScope {
    workspace: PathBuf,
    attachments: Mutex<HashMap<String, uuid::Uuid>>,
}

struct RemoteAttachment {
    scope: Arc<RemoteScope>,
    id: uuid::Uuid,
    wire: Arc<websocket::Wire>,
}

impl Drop for RemoteAttachment {
    fn drop(&mut self) {
        self.scope
            .attachments
            .lock()
            .unwrap()
            .retain(|_, owner| *owner != self.id);
    }
}

/// Reserve one in-flight WebSocket load without making it a prompt owner.
struct LoadReservation {
    shared: Arc<Shared>,
    sid: String,
    new_attachment: bool,
}

impl LoadReservation {
    fn attach(mut self, session: Arc<Session>) {
        self.shared
            .sessions
            .lock()
            .unwrap()
            .insert(self.sid.clone(), session);
        self.new_attachment = false;
    }
}

impl Drop for LoadReservation {
    fn drop(&mut self) {
        if self.new_attachment {
            if let Some(remote) = &self.shared.remote {
                let mut attachments = remote.scope.attachments.lock().unwrap();
                if attachments.get(&self.sid) == Some(&remote.id) {
                    attachments.remove(&self.sid);
                }
            }
        }
        self.shared.pending_load.lock().unwrap().take();
    }
}

fn rpc(mut e: acp::Error, msg: impl Into<String>, data: Value) -> acp::Error {
    e.message = msg.into();
    e.data = Some(data);
    e
}

/// `-32002` resource not found (ACP: unknown / inactive session).
fn not_found() -> acp::Error {
    acp::Error::from(acp::ErrorCode::RESOURCE_NOT_FOUND)
}

fn invalid_params(msg: impl Into<String>) -> acp::Error {
    rpc(acp::Error::invalid_params(), msg, json!({}))
}

fn inventory_scope(home: &Path, agent: &str, cwd: Option<&Path>) -> Sha256 {
    let mut scope = Sha256::new();
    scope.update(b"soulsteads/acp/session-list/v1");
    let cwd = cwd.map_or(&[][..], |p| p.as_os_str().as_encoded_bytes());
    for field in [home.as_os_str().as_encoded_bytes(), agent.as_bytes(), cwd] {
        scope.update((field.len() as u64).to_be_bytes());
        scope.update(field);
    }
    scope
}

fn inventory_digest(scope: &Sha256, anchor: &str) -> [u8; INVENTORY_DIGEST_BYTES] {
    let mut digest = scope.clone();
    digest.update(anchor.as_bytes());
    digest.finalize().into()
}

/// Surface an engine/journal refusal as a protocol error. Refusals that mean
/// "the operator must act" (interrupted effect, pinned provider/model/
/// instructions/grants changed, locked, corrupt) are never auto-resolved.
pub fn map_harness(e: &HarnessError) -> acp::Error {
    if let HarnessError::GrantsChanged { session, config } = e {
        if planning::describes_planning(session, config) {
            let message = "Planning permissions or inputs changed. Restore the original profile, \
                           workspace and skills, or review the changes and start a new session.";
            return rpc(
                acp::Error::invalid_request(),
                message,
                json!({"code": e.code(), "detail": message}),
            );
        }
    }
    let data = json!({"code": e.code(), "detail": e.to_string()});
    match e {
        HarnessError::SessionInvalid(reason)
            if matches!(
                reason.as_str(),
                crate::engine::ACP_RETRY_REQUIRED | crate::goal::team::NO_RETRY
            ) =>
        {
            rpc(acp::Error::invalid_request(), reason.clone(), data)
        }
        HarnessError::SessionNotFound(_)
        | HarnessError::SessionAgentMismatch
        | HarnessError::SessionInvalid(_) => rpc(not_found(), "session not found", data),
        HarnessError::Config(_)
        | HarnessError::Unsupported(_)
        | HarnessError::UnsupportedMedia(_)
        | HarnessError::InvalidImage(_) => rpc(acp::Error::invalid_params(), e.to_string(), data),
        HarnessError::InterruptedEffect(_)
        | HarnessError::ProviderMismatch { .. }
        | HarnessError::ModelMismatch { .. }
        | HarnessError::InstructionsChanged { .. }
        | HarnessError::GrantsChanged { .. }
        | HarnessError::SessionLocked(_)
        | HarnessError::UnknownAck(_) => rpc(acp::Error::invalid_request(), e.to_string(), data),
        _ => rpc(acp::Error::internal_error(), e.to_string(), data),
    }
}

fn text_block(t: impl Into<String>) -> s::ContentBlock {
    s::ContentBlock::Text(s::TextContent::new(t))
}

fn tool_kind(name: &str) -> s::ToolKind {
    match name {
        "read_file" | "list_dir" | "skill_activate" | "skill_read" => s::ToolKind::Read,
        "write_file" | "edit_file" | crate::workspace_edit::TOOL => s::ToolKind::Edit,
        "search_files" => s::ToolKind::Search,
        "run_command" => s::ToolKind::Execute,
        _ => s::ToolKind::Other,
    }
}

fn tool_title(name: &str, args: &Value) -> String {
    match name {
        "run_command" | "search_files" | crate::workspace_edit::TOOL => {
            format!("{name} {}", crate::interactive::args_summary(name, args))
        }
        _ => match args.get("path").and_then(Value::as_str) {
            Some(p) => format!("{name} {p}"),
            None => name.to_string(),
        },
    }
}

fn status_for(result_status: &str) -> s::ToolCallStatus {
    if result_status == "ok" {
        s::ToolCallStatus::Completed
    } else {
        s::ToolCallStatus::Failed
    }
}

fn tool_call_update(id: &str, fields: s::ToolCallUpdateFields) -> s::SessionUpdate {
    s::SessionUpdate::ToolCallUpdate(s::ToolCallUpdate::new(id.to_string(), fields))
}

/// One tool result as the ACP projector sees it: identical whether it comes
/// from a live engine event or from the journal on `session/load`.
pub struct ResultView<'a> {
    pub attempt_id: &'a str,
    pub call_id: &'a str,
    pub tool: &'a str,
    pub status: &'a str,
    pub output: &'a str,
    pub truncated: bool,
}

/// THE result projector (live and replay). `status`/`content`/`rawOutput`
/// keep their existing shape; the harness identity of the result is added
/// under the ACP-reserved `_meta` extension key `soulsteads` (no new ACP
/// field or method).
pub fn result_update(r: &ResultView) -> s::SessionUpdate {
    let mut meta = serde_json::Map::new();
    meta.insert(
        "soulsteads".into(),
        json!({"attempt_id": r.attempt_id, "call_id": r.call_id, "tool": r.tool,
               "status": r.status, "truncated": r.truncated}),
    );
    s::SessionUpdate::ToolCallUpdate(
        s::ToolCallUpdate::new(
            r.attempt_id.to_string(),
            s::ToolCallUpdateFields::new()
                .status(status_for(r.status))
                .content(vec![s::ToolCallContent::from(text_block(r.output))])
                .raw_output(json!({"status": r.status, "output": r.output})),
        )
        .meta(meta),
    )
}

/// Render one engine event as ACP session updates (possibly none). The same
/// events the CLI prints as JSONL.
pub fn updates_for(event: &Event) -> Vec<s::SessionUpdate> {
    match event {
        Event::GroupProgress { parent_attempt, group_id, status } => vec![tool_call_update(parent_attempt,
            s::ToolCallUpdateFields::new().status(s::ToolCallStatus::InProgress)
                .raw_output(json!({"group_id":group_id,"group_status":status,"joined_result_pending":true})))],
        Event::ChildProgress { parent_attempt, task_id, child_session, status, group_id, role } => vec![tool_call_update(parent_attempt,
            s::ToolCallUpdateFields::new().status(s::ToolCallStatus::InProgress)
                .raw_output(json!({"group_id":group_id,"role":role,"task_id":task_id,"child_session":child_session,"child_status":status,"joined_result_pending":true})))],
        // Streaming provider (`provider.stream = true`): each real fragment
        // is one chunk (the sink then skips the complete message). Otherwise
        // the whole message arrives at once and is sent as ONE chunk. No fake
        // token streaming.
        Event::AssistantDelta { text } if !text.is_empty() => {
            vec![s::SessionUpdate::AgentMessageChunk(s::ContentChunk::new(
                text_block(text.clone()),
            ))]
        }
        Event::AssistantMessage {
            content: Some(text),
        } if !text.is_empty() => vec![s::SessionUpdate::AgentMessageChunk(s::ContentChunk::new(
            text_block(text.clone()),
        ))],
        Event::ToolProposed {
            attempt_id,
            name,
            arguments,
            ..
        } => vec![s::SessionUpdate::ToolCall(
            s::ToolCall::new(attempt_id.clone(), tool_title(name, arguments))
                .name(name.clone())
                .kind(tool_kind(name))
                .status(s::ToolCallStatus::Pending)
                .raw_input(arguments.clone()),
        )],
        Event::ToolAttempt { attempt_id, .. } => vec![tool_call_update(
            attempt_id,
            s::ToolCallUpdateFields::new().status(s::ToolCallStatus::InProgress),
        )],
        Event::ToolResult {
            attempt_id,
            call_id,
            name,
            status,
            output,
            truncated,
        } => vec![result_update(&ResultView {
            attempt_id,
            call_id,
            tool: name,
            status,
            output,
            truncated: *truncated,
        })],
        Event::ToolInterrupted {
            attempt_id,
            call_id,
            name,
            reason,
        } => vec![result_update(&ResultView {
            attempt_id,
            call_id,
            tool: name,
            status: "interrupted",
            output: &format!("interrupted ({reason}) while running: effect unknown, not replayed"),
            truncated: false,
        })],
        _ => vec![],
    }
}

/// Renders engine events as `session/update` notifications on the connection
/// they belong to. Notifications and permission requests share one ordered
/// outgoing queue, so a tool call is always announced before it is approved.
struct AcpSink {
    cx: Conn,
    session_id: String,
    /// Text of the current model response was already sent as streamed chunks.
    streamed: std::sync::atomic::AtomicBool,
    steering: Option<Arc<Session>>,
    terminal_goal_view: Option<Mutex<Option<GoalView>>>,
    wire: Option<Arc<websocket::Wire>>,
}

impl EventSink for AcpSink {
    fn wants_goal_view(&self) -> bool {
        self.terminal_goal_view.is_some()
    }

    fn goal_view(&self, view: GoalView) {
        let Some(terminal) = &self.terminal_goal_view else {
            return;
        };
        if view.terminal {
            *terminal.lock().unwrap() = Some(view.clone());
        }
        let _ = notify(&self.cx, self.wire.as_deref(), GoalStatusNotification(view));
    }

    fn emit(&self, env: &Envelope) {
        use std::sync::atomic::Ordering;
        match &env.event {
            Event::RunStarted { .. } | Event::RunFinished { .. } => {
                if let Some(session) = &self.steering {
                    if let Some(turn) = session.active.lock().unwrap().as_mut() {
                        turn.run_id = match env.event {
                            Event::RunStarted { .. } => env.run_id.clone(),
                            _ => None,
                        };
                    }
                }
            }
            Event::ModelRequest { .. } => self.streamed.store(false, Ordering::SeqCst),
            Event::AssistantDelta { .. } => self.streamed.store(true, Ordering::SeqCst),
            Event::AssistantMessage { .. } if self.streamed.load(Ordering::SeqCst) => return,
            _ => {}
        }
        for u in updates_for(&env.event) {
            let _ = notify(
                &self.cx,
                self.wire.as_deref(),
                s::SessionNotification::new(self.session_id.clone(), u),
            );
        }
    }
}

fn notify<N: acp::JsonRpcNotification>(
    cx: &Conn,
    wire: Option<&websocket::Wire>,
    notification: N,
) -> Result<(), acp::Error> {
    match wire {
        Some(wire) => wire.notify(cx, notification),
        None => cx.send_notification(notification),
    }
}

/// Asks the ACP client (`session/request_permission`). Only `allow_once` and
/// `reject_once` are offered: the harness persists no "always" grants. Anything
/// that is not an explicit allow (reject, unknown option, client error,
/// cancelled) is a real denial / cancellation.
struct AcpApprover {
    cx: Conn,
    explicit_cancel: Option<CancellationToken>,
}

#[async_trait]
impl Approver for AcpApprover {
    async fn approve(&self, req: &ApprovalRequest, cancel: &CancellationToken) -> ApprovalDecision {
        let mut fields = s::ToolCallUpdateFields::new()
            .title(tool_title(&req.tool, &req.arguments))
            .kind(tool_kind(&req.tool))
            .status(s::ToolCallStatus::Pending)
            .raw_input(req.arguments.clone());
        if req.tool == crate::workspace_edit::TOOL {
            // ACP Diff denotes whole-file contents. These are exact fragments,
            // so present the same numbered text as the terminal instead.
            let details = match crate::interactive::approval_details(req) {
                Ok(details) => details,
                Err(reason) => {
                    return ApprovalDecision::Deny {
                        source: "acp_client".into(),
                        reason,
                    }
                }
            };
            fields = fields.content(vec![s::ToolCallContent::from(text_block(details))]);
        }
        let options = vec![
            s::PermissionOption::new(
                "allow",
                format!("Allow {}", req.tool),
                s::PermissionOptionKind::AllowOnce,
            ),
            s::PermissionOption::new(
                "reject",
                format!("Reject {}", req.tool),
                s::PermissionOptionKind::RejectOnce,
            ),
        ];
        let sent = self.cx.send_request(s::RequestPermissionRequest::new(
            req.session_id.clone(),
            s::ToolCallUpdate::new(req.attempt_id.clone(), fields),
            options,
        ));
        let source = "acp_client".to_string();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => ApprovalDecision::Cancelled { source },
            r = sent.block_task() => match r {
                // The SDK can report EOF here before serve() cancels active
                // runs. End the turn before it can drain the correction inbox.
                Err(e) if acp::is_incoming_transport_closed(&e) => {
                    ApprovalDecision::Cancelled { source }
                }
                Err(e) => ApprovalDecision::Deny {
                    source,
                    reason: format!("permission request failed: {}", e.message),
                },
                Ok(resp) => match resp.outcome {
                    s::RequestPermissionOutcome::Cancelled => {
                        if let Some(explicit) = &self.explicit_cancel {
                            explicit.cancel();
                        }
                        ApprovalDecision::Cancelled { source }
                    },
                    s::RequestPermissionOutcome::Selected(sel) if &*sel.option_id.0 == "allow" => {
                        ApprovalDecision::Allow { source }
                    }
                    s::RequestPermissionOutcome::Selected(sel) => ApprovalDecision::Deny {
                        source,
                        reason: format!("client selected `{}`", sel.option_id.0),
                    },
                    _ => ApprovalDecision::Deny {
                        source,
                        reason: "unrecognised permission outcome".into(),
                    },
                },
            },
        }
    }
}

/// Turn prompt blocks into task text, including inline editor selections.
/// Resource links stay references. Images require [`prompt_content`] with
/// vision enabled. Audio and embedded binary resources are refused.
pub fn prompt_text(blocks: &[s::ContentBlock]) -> Result<String, acp::Error> {
    prompt_content(blocks, None).map(|(t, _)| t)
}

/// [`prompt_text`] plus images: with `images = Some(limits)` (the agent declares
/// `provider.vision`), `image` blocks carrying base64 `data` become validated
/// attachments of the turn's one user message, after its text. The `uri` of an
/// image block is never fetched; a block without data is refused. Without
/// `images` every image block is refused.
pub fn prompt_content(
    blocks: &[s::ContentBlock],
    images: Option<&crate::config::Limits>,
) -> Result<(String, Vec<crate::image::ImageRef>), acp::Error> {
    if blocks.is_empty() {
        return Err(invalid_params("prompt has no content blocks"));
    }
    let mut text = String::new();
    let mut has_text_block = false;
    let mut selection_bytes = 0usize;
    let mut attached: Vec<crate::image::ImageRef> = vec![];
    for b in blocks {
        let pieces: &[&str] = match b {
            s::ContentBlock::Text(t) => &[&t.text],
            s::ContentBlock::ResourceLink(l) => {
                &["[referenced resource: ", &l.name, " <", &l.uri, ">]"]
            }
            s::ContentBlock::Resource(resource) => {
                let s::EmbeddedResourceResource::TextResourceContents(selection) =
                    &resource.resource
                else {
                    return Err(invalid_params(
                        "embedded resources must contain inline text",
                    ));
                };
                if selection.text.is_empty() || selection.uri.is_empty() {
                    return Err(invalid_params(
                        "an embedded text resource needs non-empty text and a URI",
                    ));
                }
                if resource
                    .annotations
                    .as_ref()
                    .and_then(|a| a.audience.as_ref())
                    .is_some_and(|audience| !audience.contains(&s::Role::Assistant))
                {
                    return Err(invalid_params(
                        "embedded text is not addressed to the assistant",
                    ));
                }
                let framing =
                    SELECTION_START.len() + SELECTION_END.len() + usize::from(has_text_block);
                selection_bytes += framing + selection.text.len();
                if selection_bytes > MAX_SELECTION_BYTES {
                    return Err(invalid_params(format!(
                        "embedded text exceeds {MAX_SELECTION_BYTES} bytes including framing"
                    )));
                }
                // The URI and MIME type describe client metadata. Neither is
                // used or copied, and the selection body stays byte-for-byte.
                &[SELECTION_START, &selection.text, SELECTION_END]
            }
            s::ContentBlock::Image(img) => {
                let Some(lim) = images else {
                    return Err(invalid_params(
                        "image content is not supported (promptCapabilities.image=false)",
                    ));
                };
                if attached.len() >= lim.max_images_per_message {
                    return Err(invalid_params(format!(
                        "more than limits.max_images_per_message={} images in one prompt",
                        lim.max_images_per_message
                    )));
                }
                if img.data.is_empty() {
                    return Err(invalid_params(
                        "an image block must carry base64 `data`; a `uri` is never fetched",
                    ));
                }
                let bytes = crate::image::base64_decode(&img.data, lim.max_image_bytes)
                    .map_err(|e| invalid_params(e.to_string()))?;
                attached.push(
                    crate::image::ImageRef::from_bytes(
                        bytes,
                        Some(&img.mime_type),
                        lim.max_image_bytes,
                    )
                    .map_err(|e| invalid_params(e.to_string()))?,
                );
                continue;
            }
            s::ContentBlock::Audio(_) => {
                return Err(invalid_params(
                    "audio content is not supported (promptCapabilities.audio=false)",
                ))
            }
            _ => return Err(invalid_params("unsupported content block type")),
        };
        let bytes = pieces.iter().map(|piece| piece.len()).sum::<usize>();
        if text.len() + usize::from(has_text_block) + bytes > MAX_PROMPT_BYTES {
            return Err(invalid_params(format!(
                "prompt exceeds {MAX_PROMPT_BYTES} bytes"
            )));
        }
        if has_text_block {
            text.push('\n');
        }
        for piece in pieces {
            text.push_str(piece);
        }
        has_text_block = true;
    }
    Ok((text, attached))
}

/// Map an engine outcome to the prompt turn's result. Statuses without an ACP
/// stop reason (`timed_out`, `failed`, `uncertain`) are protocol errors, not
/// relabelled as a stop reason. The engine status is always in `_meta`.
pub fn map_outcome(o: &RunOutcome) -> Result<s::PromptResponse, acp::Error> {
    let meta = |extra: &str| {
        let mut m = serde_json::Map::new();
        m.insert(
            "soulsteads".into(),
            json!({"status": o.status.as_str(), "reason": o.reason, "detail": extra,
                   "turns": o.turns, "tool_calls": o.tool_calls, "run_id": o.run_id}),
        );
        m
    };
    let reason = o.reason.clone().unwrap_or_default();
    let stop = match o.status {
        RunStatus::Completed if reason.contains("finish_reason=length") => s::StopReason::MaxTokens,
        RunStatus::Failed
            if reason.contains("finish_reason=content_filter")
                || reason.contains("response_refusal") =>
        {
            s::StopReason::Refusal
        }
        RunStatus::Completed if reason.contains("finish_reason=content_filter") => {
            s::StopReason::Refusal
        }
        RunStatus::Completed => s::StopReason::EndTurn,
        RunStatus::Cancelled => s::StopReason::Cancelled,
        // Refused before any model request: not a turn-request limit. The
        // typed `context_limit` (numbers, remedy) is in the error data.
        // A permanent session token ceiling is likewise not a retryable turn limit.
        RunStatus::LimitExceeded
            if matches!(
                o.reason.as_deref(),
                Some(
                    "max_context_bytes" | "max_session_tokens" | "session_token_usage_unverifiable"
                )
            ) =>
        {
            return Err(rpc(
                acp::Error::internal_error(),
                format!(
                    "run limit_exceeded: {}",
                    o.error
                        .as_ref()
                        .and_then(|e| e["message"].as_str())
                        .unwrap_or("limit refused before the next model request")
                ),
                json!({"status": o.status.as_str(), "reason": o.reason, "error": o.error,
                       "run_id": o.run_id}),
            ))
        }
        RunStatus::LimitExceeded if o.reason.as_deref() == Some("max_tokens") => {
            s::StopReason::MaxTokens
        }
        RunStatus::LimitExceeded => s::StopReason::MaxTurnRequests,
        RunStatus::TimedOut | RunStatus::Failed | RunStatus::Uncertain | RunStatus::Blocked => {
            return Err(rpc(
                acp::Error::internal_error(),
                format!("run {}: {reason}", o.status.as_str()),
                json!({"status": o.status.as_str(), "reason": o.reason, "error": o.error,
                       "run_id": o.run_id}),
            ))
        }
    };
    Ok(s::PromptResponse::new(stop).meta(meta("")))
}

/// Replay a journal as the updates `session/load` requires (history is sent
/// before the response). `dangling` attempts are shown as failed/interrupted.
pub fn replay_updates(records: &[Record], dangling: &[String]) -> Vec<s::SessionUpdate> {
    let mut out = vec![];
    // attempt id -> (provider call id, tool name), from the assistant messages.
    let mut calls: std::collections::HashMap<&str, (&str, &str)> = Default::default();
    for r in records {
        if let Record::AssistantMessage {
            tool_calls,
            attempt_ids,
            ..
        } = r
        {
            for (c, aid) in tool_calls.iter().zip(attempt_ids) {
                calls.insert(aid, (&c.id, &c.name));
            }
        }
    }
    let ident = |aid: &str| calls.get(aid).copied().unwrap_or(("", ""));
    for r in records {
        match r {
            Record::ForkContext { message } => {
                // Show inherited conversation without presenting historical
                // tool calls as newly pending or replayed operations.
                let history = match message {
                    crate::provider::Message::User { content } => Some((true, content.clone())),
                    crate::provider::Message::UserImages { content, images } => Some((
                        true,
                        crate::image::with_placeholders(content.clone(), images),
                    )),
                    crate::provider::Message::Assistant { content, .. } => content
                        .as_ref()
                        .filter(|t| !t.is_empty())
                        .map(|text| (false, text.clone())),
                    _ => None,
                };
                if let Some((user, text)) = history {
                    let chunk = s::ContentChunk::new(text_block(text));
                    out.push(if user {
                        s::SessionUpdate::UserMessageChunk(chunk)
                    } else {
                        s::SessionUpdate::AgentMessageChunk(chunk)
                    });
                }
            }
            Record::HandoffImported { handoff } => out.push(s::SessionUpdate::UserMessageChunk(
                s::ContentChunk::new(text_block(handoff.context())),
            )),
            Record::UserMessage {
                content, images, ..
            } => out.push(s::SessionUpdate::UserMessageChunk(s::ContentChunk::new(
                text_block(crate::image::with_placeholders(content.clone(), images)),
            ))),
            Record::AssistantMessage {
                content,
                tool_calls,
                attempt_ids,
                ..
            } => {
                if let Some(t) = content.as_ref().filter(|t| !t.is_empty()) {
                    out.push(s::SessionUpdate::AgentMessageChunk(s::ContentChunk::new(
                        text_block(t.clone()),
                    )));
                }
                for (c, aid) in tool_calls.iter().zip(attempt_ids) {
                    let args: Value = serde_json::from_str(&c.arguments)
                        .unwrap_or(Value::String(c.arguments.clone()));
                    out.push(s::SessionUpdate::ToolCall(
                        s::ToolCall::new(aid.clone(), tool_title(&c.name, &args))
                            .name(c.name.clone())
                            .kind(tool_kind(&c.name))
                            .status(s::ToolCallStatus::Pending)
                            .raw_input(args),
                    ));
                }
            }
            Record::ToolAttempt { attempt_id, .. } => out.push(tool_call_update(
                attempt_id,
                s::ToolCallUpdateFields::new().status(s::ToolCallStatus::InProgress),
            )),
            Record::ToolResult {
                attempt_id,
                call_id,
                status,
                content,
                truncated,
                ..
            } => out.push(result_update(&ResultView {
                attempt_id,
                call_id,
                tool: ident(attempt_id).1,
                status,
                output: content,
                truncated: *truncated,
            })),
            _ => {}
        }
    }
    for aid in dangling {
        let (call_id, tool) = ident(aid);
        out.push(result_update(&ResultView {
            attempt_id: aid,
            call_id,
            tool,
            status: "interrupted",
            output: "interrupted before a result was recorded: effect unknown, not replayed",
            truncated: false,
        }));
    }
    out
}

impl Shared {
    fn require_init(&self) -> Result<(), acp::Error> {
        if self.initialized.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(rpc(
                acp::Error::invalid_request(),
                "initialize must be called first",
                json!({}),
            ))
        }
    }

    /// Convert the ACP `mcpServers` of a session request. Empty is always fine.
    /// Otherwise the operator must have set `acp.client_mcp_servers = "allow"`;
    /// only stdio (the transport ACP v1 requires of all agents) is accepted and
    /// every tool of these servers is forced to `ask`.
    fn client_mcp(&self, servers: &[s::McpServer]) -> Result<Vec<McpServerConfig>, acp::Error> {
        if servers.is_empty() {
            return Ok(vec![]);
        }
        if self.remote.is_some() {
            return Err(invalid_params(
                "client-supplied MCP servers are unavailable over WebSocket",
            ));
        }
        if self.loaded.config.acp.client_mcp_servers != ClientMcpMode::Allow {
            return Err(invalid_params(
                "client-supplied MCP servers are disabled by the operator (acp.client_mcp_servers = \"deny\"). ACP v1 says all agents MUST support stdio MCP servers; this agent supports them only when the operator sets acp.client_mcp_servers = \"allow\" because a client-supplied server is an arbitrary command run with the operator's privileges. Retry with an empty mcpServers",
            ));
        }
        if servers.len() > 8 {
            return Err(invalid_params(
                "at most 8 client-supplied MCP servers per session",
            ));
        }
        let mut out: Vec<McpServerConfig> = vec![];
        for srv in servers {
            let s::McpServer::Stdio(st) = srv else {
                return Err(invalid_params(
                    "only stdio MCP servers are supported (mcpCapabilities.http=false, sse=false)",
                ));
            };
            if !st.command.is_absolute() {
                return Err(invalid_params(
                    "MCP stdio command must be an absolute path (ACP v1)",
                ));
            }
            let cfg = McpServerConfig {
                name: st.name.clone(),
                transport: McpTransport::Stdio,
                command: Some(st.command.to_string_lossy().into_owned()),
                args: st.args.clone(),
                env_pass: vec![],
                env: st
                    .env
                    .iter()
                    .map(|e| (e.name.clone(), e.value.clone()))
                    .collect(),
                cwd: None,
                url: None,
                header_name: None,
                header_value_env: None,
                ca_file: None,
                oauth_slot: None,
                default_approval: crate::policy::ApprovalMode::Ask,
                tools: Default::default(),
                // ACP servers can supply arbitrary commands; remote skill
                // and foreground Tasks are limited to operator-configured servers.
                skills: false,
                refresh_before_call: false,
                defer_tools: None,
                tasks: false,
                inline_files: None,
                source: McpSource::AcpClient,
                require_single_link: false, // set by effective_mcp_configs
            };
            cfg.validate().map_err(|e| invalid_params(e.to_string()))?;
            if self
                .loaded
                .config
                .mcp_servers
                .iter()
                .chain(out.iter())
                .any(|m| m.name == cfg.name)
            {
                return Err(invalid_params(format!(
                    "MCP server name `{}` collides with another configured server",
                    cfg.name
                )));
            }
            out.push(cfg);
        }
        Ok(out)
    }

    fn check_session_params(
        &self,
        cwd: &std::path::Path,
        additional: &[PathBuf],
        mcp: &[s::McpServer],
        system_prompt: bool,
    ) -> Result<(PathBuf, Vec<McpServerConfig>), acp::Error> {
        self.check_planning_profile(mcp)?;
        if !additional.is_empty() {
            return Err(invalid_params(
                "additionalDirectories is not supported; the workspace is bound to cwd within the operator's config",
            ));
        }
        let client = self.client_mcp(mcp)?;
        if system_prompt {
            return Err(invalid_params(
                "systemPrompt is not supported; instructions come from the operator's config",
            ));
        }
        let ws = self.workspace(cwd)?;
        Ok((ws, client))
    }

    fn workspace(&self, cwd: &Path) -> Result<PathBuf, acp::Error> {
        if let Some(remote) = &self.remote {
            let workspace = &remote.scope.workspace;
            if cwd != workspace || cwd.canonicalize().ok().as_ref() != Some(workspace) {
                return Err(invalid_params("cwd must be the configured ACP workspace"));
            }
            return Ok(workspace.clone());
        }
        permitted_workspace(&self.loaded, cwd).map_err(|e| map_harness(&e))
    }

    /// Reserve a slot in ONE critical section: check the cap and insert. A
    /// session this connection already holds is not new (returns false). The
    /// caller must `release` the key if the rest of setup fails.
    fn reserve(&self, key: &str, session: Arc<Session>) -> Result<bool, acp::Error> {
        let max = self.loaded.config.limits.max_acp_sessions;
        let mut sessions = self.sessions.lock().unwrap();
        let loading = self.pending_load.lock().unwrap();
        if loading.as_deref() == Some(key) {
            return Err(invalid_params("session history is still loading"));
        }
        if let Some(attached) = sessions.get(key) {
            if attached.closing.load(Ordering::Acquire) {
                return Err(invalid_params("session is closing"));
            }
            return Ok(false);
        }
        let reserved = usize::from(
            loading
                .as_ref()
                .is_some_and(|sid| !sessions.contains_key(sid)),
        );
        if sessions.len() + reserved >= max {
            return Err(rpc(
                acp::Error::invalid_request(),
                format!("session limit reached: this connection already holds {max} sessions (limits.max_acp_sessions); close an attached session to free a slot"),
                json!({"limit": max}),
            ));
        }
        sessions.insert(key.to_string(), session);
        Ok(true)
    }

    fn release(&self, key: &str) {
        self.sessions.lock().unwrap().remove(key);
    }

    /// ACP defines deletion as removal from session/list. Reuse the local
    /// archive operation and retain the journal for explicit operator recovery.
    /// A failed archive leaves the attachment and its slot intact.
    fn delete_session(
        &self,
        req: &s::DeleteSessionRequest,
    ) -> Result<s::DeleteSessionResponse, acp::Error> {
        self.require_init()?;
        let sid: &str = &req.session_id.0;
        let mut sessions = self.sessions.lock().unwrap();
        let session = sessions
            .get(sid)
            .cloned()
            .ok_or_else(|| invalid_params("attach the session on this connection first"))?;
        if self.pending_load.lock().unwrap().as_deref() == Some(sid) {
            return Err(invalid_params("session history is still loading"));
        }
        let active = session.active.lock().unwrap();
        if active.is_some() || session.closing.load(Ordering::Acquire) {
            return Err(invalid_params(
                "finish or cancel the active turn before removing this session",
            ));
        }
        // Recheck a potentially replaced workspace before taking the store
        // lock. change_session verifies the project again under that lock.
        if self.workspace(&session.workspace)? != session.workspace {
            return Err(invalid_params("the session workspace has changed"));
        }
        SessionStore::new(&self.home, &self.loaded.config.agent.id)
            .change_session(
                sid,
                Some(&session.workspace),
                crate::journal::catalog::Change::Archive,
            )
            .map_err(|e| map_harness(&e))?;
        session.closing.store(true, Ordering::Release);
        sessions.remove(sid);
        Ok(s::DeleteSessionResponse::new())
    }

    fn begin_close(&self, sid: &str) -> Result<Option<Arc<Session>>, acp::Error> {
        self.require_init()?;
        let sessions = self.sessions.lock().unwrap();
        if self.pending_load.lock().unwrap().as_deref() == Some(sid) {
            return Err(invalid_params("session history is still loading"));
        }
        let Some(session) = sessions.get(sid) else {
            return Ok(None);
        };
        let active = session.active.lock().unwrap();
        if session.closing.swap(true, Ordering::AcqRel) {
            return Err(invalid_params("session is already closing"));
        }
        if let Some(turn) = active.as_ref() {
            if let Some(remote) = &self.remote {
                remote.wire.cancel_explicitly(sid);
            }
            turn.cancel.cancel();
        }
        Ok(Some(session.clone()))
    }

    async fn finish_close(&self, sid: &str, session: &Arc<Session>) {
        // Only the request which marked this attachment as closing waits here.
        // Keep cancellation and the prompt's journal/transport cleanup ahead
        // of detaching ownership and handing the slot back to the connection.
        while session.active.lock().unwrap().is_some() {
            session.settled.notified().await;
        }
        let mut owners = self
            .remote
            .as_ref()
            .map(|remote| (remote, remote.scope.attachments.lock().unwrap()));
        let mut sessions = self.sessions.lock().unwrap();
        if sessions
            .get(sid)
            .is_some_and(|current| Arc::ptr_eq(current, session))
        {
            sessions.remove(sid);
            if let Some((remote, owners)) = &mut owners {
                if owners.get(sid) == Some(&remote.id) {
                    owners.remove(sid);
                }
            }
        }
    }

    fn engine_for(
        &self,
        workspace: &std::path::Path,
        client_mcp: &[McpServerConfig],
        sink: Arc<dyn EventSink>,
        approver: Option<Arc<dyn Approver>>,
        mcp: Option<Arc<crate::mcp::McpHost>>,
    ) -> Result<crate::Engine, acp::Error> {
        let mut engine = build_engine_with(
            &self.loaded,
            &self.home,
            sink,
            EngineOptions {
                workspace: Some(workspace.to_path_buf()),
                approver,
                client_mcp: client_mcp.to_vec(),
                mcp,
            },
        )
        .map_err(|e| map_harness(&e))?;
        if self.loaded.config.acp.planning_mode {
            planning::pin(&mut engine, &self.loaded.config.acp);
        }
        Ok(engine)
    }

    fn new_session(&self, req: &s::NewSessionRequest) -> Result<s::NewSessionResponse, acp::Error> {
        self.require_init()?;
        let (ws, client) = self.check_session_params(
            &req.cwd,
            &req.additional_directories,
            &req.mcp_servers,
            req.system_prompt.is_some(),
        )?;
        // Reserve the slot (check + insert in one critical section) under a
        // placeholder key, then swap in the real id.
        let placeholder = format!("pending-{}", uuid::Uuid::new_v4());
        self.reserve(
            &placeholder,
            Session::new(
                ws.clone(),
                client.clone(),
                None,
                self.loaded.config.acp.planning_mode,
            ),
        )?;
        // Serialize creation and claiming so a second connection cannot
        // attach the just-published journal before its creator claims it.
        let mut attachments = self
            .remote
            .as_ref()
            .map(|remote| (remote, remote.scope.attachments.lock().unwrap()));
        let created = self
            .engine_for(&ws, &client, Arc::new(NullSink), None, None)
            .and_then(|engine| {
                let (id, goal) = engine
                    .create_acp_session(&ws)
                    .map_err(|e| map_harness(&e))?;
                let session = Session::new(ws, client, goal, self.loaded.config.acp.planning_mode);
                self.attach_picker(&session, &engine);
                Ok((id, session))
            });
        let mut sessions = self.sessions.lock().unwrap();
        sessions.remove(&placeholder);
        let (id, session) = created?;
        if let Some((remote, attachments)) = &mut attachments {
            attachments.insert(id.clone(), remote.id);
        }
        let mut response = s::NewSessionResponse::new(id.clone());
        response.config_options = self.session_options(&session);
        response.modes = self.session_modes(&session);
        sessions.insert(id, session);
        Ok(response)
    }

    /// Read-only inventory of this agent's journals, never session admission.
    /// A listing is advisory: load/prompt still enforce grants, pins and effects.
    fn list_sessions(
        &self,
        req: &s::ListSessionsRequest,
    ) -> Result<s::ListSessionsResponse, acp::Error> {
        self.require_init()?;
        let bad_cursor = || invalid_params("invalid session/list cursor");
        let cursor = req
            .cursor
            .as_deref()
            .map(|cursor| {
                if cursor.len() > INVENTORY_CURSOR_BYTES.div_ceil(3) * 4 {
                    return Err(bad_cursor());
                }
                crate::image::base64_decode(cursor, INVENTORY_CURSOR_BYTES)
                    .map_err(|_| bad_cursor())
            })
            .transpose()?;
        let filter = req
            .cwd
            .as_deref()
            .map(|cwd| self.workspace(cwd))
            .transpose()?
            .or_else(|| {
                self.remote
                    .as_ref()
                    .map(|remote| remote.scope.workspace.clone())
            });
        // Resolve the operator's home once and use the same path for both
        // cursor scope and store access, including when --home is an alias.
        let home = match self.home.canonicalize() {
            Ok(home) => home,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return if cursor.is_some() {
                    Err(bad_cursor())
                } else {
                    Ok(s::ListSessionsResponse::new(vec![]))
                };
            }
            Err(e) => return Err(map_harness(&e.into())),
        };
        let agent = &self.loaded.config.agent.id;
        let scope = inventory_scope(&home, agent, filter.as_deref());
        // A cursor supplies a sort boundary only. Do not look up its anchor
        // or use it as a path: every returned row passes the existing checks.
        let anchor = cursor
            .as_deref()
            .map(|cursor| {
                let (digest, anchor) = cursor
                    .split_at_checked(INVENTORY_DIGEST_BYTES)
                    .ok_or_else(bad_cursor)?;
                let anchor = std::str::from_utf8(anchor)
                    .ok()
                    .filter(|id| valid_session_id(id))
                    .ok_or_else(bad_cursor)?;
                if digest != inventory_digest(&scope, anchor) {
                    return Err(bad_cursor());
                }
                Ok(anchor)
            })
            .transpose()?;
        let store = SessionStore::new(&home, agent);
        let names = store.list().map_err(|e| map_harness(&e))?;
        let start = anchor.map_or(0, |anchor| {
            names.partition_point(|sid| sid.as_str() <= anchor)
        });
        let mut sessions: Vec<s::SessionInfo> = Vec::with_capacity(INVENTORY_PAGE_SIZE);
        for sid in &names[start..] {
            // No exclusive lock, repair, engine construction or MCP connection.
            // Unreadable/corrupt/foreign entries cannot become SessionInfo.
            let state = match store.inspect(sid) {
                Ok(state) => state,
                Err(e) => {
                    eprintln!("acp: session/list skipped journal: {}", e.code());
                    continue;
                }
            };
            if !state.grants_recorded
                || state.torn_tail.is_some()
                || !matches!(store.archived(sid), Ok(false))
            {
                continue;
            }
            let Some(recorded) = state.acp_workspace() else {
                continue; // No recorded cwd: never invent one from the config.
            };
            let Ok(cwd) = permitted_workspace(&self.loaded, Path::new(recorded)) else {
                continue;
            };
            // A changed symlink must not retarget a recorded workspace.
            if cwd != Path::new(recorded) || filter.as_ref().is_some_and(|wanted| wanted != &cwd) {
                continue;
            }
            match store.writer_live(sid) {
                Ok(false) => {}
                Ok(true) => continue,
                Err(e) => {
                    eprintln!("acp: session/list skipped lock: {}", e.code());
                    continue;
                }
            }
            // Only emit a cursor after finding one more eligible row.
            if sessions.len() == INVENTORY_PAGE_SIZE {
                let last = sessions.last().expect("full inventory page");
                let anchor = &*last.session_id.0;
                let mut cursor = inventory_digest(&scope, anchor).to_vec();
                cursor.extend_from_slice(anchor.as_bytes());
                let cursor = crate::image::base64_encode(&cursor);
                return Ok(s::ListSessionsResponse::new(sessions).next_cursor(cursor));
            }
            let title = store.title(sid).ok().flatten();
            sessions.push(s::SessionInfo::new(state.session_id, cwd).title(title));
        }
        Ok(s::ListSessionsResponse::new(sessions))
    }

    fn fork_session(
        &self,
        req: &s::ForkSessionRequest,
    ) -> Result<s::ForkSessionResponse, acp::Error> {
        self.require_init()?;
        let (workspace, client) = self.check_session_params(
            &req.cwd,
            &req.additional_directories,
            &req.mcp_servers,
            req.system_prompt.is_some(),
        )?;
        let sid: &str = &req.session_id.0;
        let mut attachments = self
            .remote
            .as_ref()
            .map(|remote| (remote, remote.scope.attachments.lock().unwrap()));
        if let Some((remote, owners)) = &attachments {
            if owners.get(sid) != Some(&remote.id) || remote.wire.cancel.is_cancelled() {
                return Err(invalid_params(
                    "attach the source session on this connection before forking",
                ));
            }
        }
        if self.pending_load.lock().unwrap().as_deref() == Some(sid) {
            return Err(invalid_params("session history is still loading"));
        }
        let parent = self.sessions.lock().unwrap().get(sid).cloned();
        let engine = self.engine_for(&workspace, &client, Arc::new(NullSink), None, None)?;
        let child = Session::new(
            workspace,
            client,
            None,
            self.loaded.config.acp.planning_mode,
        );
        let placeholder = format!("pending-{}", uuid::Uuid::new_v4());
        self.reserve(&placeholder, child.clone())?;
        let fork = (|| {
            let active = parent
                .as_ref()
                .map(|session| session.active.lock().unwrap());
            if parent
                .as_ref()
                .is_some_and(|session| session.closing.load(Ordering::Acquire))
                || active.as_ref().is_some_and(|turn| turn.is_some())
            {
                return Err(invalid_params(
                    "cannot fork a closing session or one with work in flight",
                ));
            }
            if !self.loaded.config.acp.planning_mode {
                if let Some(parent) = &parent {
                    *child.selection.lock().unwrap() = parent.selection.lock().unwrap().clone();
                }
            }
            engine
                .fork_acp_session(sid, &child.workspace)
                .map_err(|e| map_harness(&e))
        })();
        let mut sessions = self.sessions.lock().unwrap();
        sessions.remove(&placeholder);
        let (id, _) = fork?;
        if let Some((remote, owners)) = &mut attachments {
            owners.insert(id.clone(), remote.id);
        }
        self.attach_picker(&child, &engine);
        let mut response =
            s::ForkSessionResponse::new(id.clone()).config_options(self.session_options(&child));
        response.modes = self.session_modes(&child);
        sessions.insert(id, child);
        Ok(response)
    }

    fn set_session_title(
        &self,
        req: &s::SetSessionTitleRequest,
    ) -> Result<s::SetSessionTitleResponse, acp::Error> {
        self.require_init()?;
        let sid: &str = &req.session_id.0;
        let title = req.title.trim();
        crate::journal::validate_title(title).map_err(|error| invalid_params(error.to_string()))?;
        let session = self
            .sessions
            .lock()
            .unwrap()
            .get(sid)
            .cloned()
            .ok_or_else(|| invalid_params("attach the session on this connection first"))?;
        if self.pending_load.lock().unwrap().as_deref() == Some(sid) {
            return Err(invalid_params("session history is still loading"));
        }
        let active = session.active.lock().unwrap();
        if active.is_some() || session.closing.load(Ordering::Acquire) {
            return Err(invalid_params(
                "cannot retitle a closing session or one with work in flight",
            ));
        }
        let store = SessionStore::new(&self.home, &self.loaded.config.agent.id);
        store
            .set_title(sid, &session.workspace, title)
            .map_err(|e| map_harness(&e))?;
        Ok(s::SetSessionTitleResponse::new(title))
    }

    /// Admit a journal-backed session with its recorded grants. Only load
    /// supplies a connection for projecting history back to the client.
    fn restore_session(
        &self,
        session_id: &s::SessionId,
        cwd: &Path,
        additional: &[PathBuf],
        mcp: &[s::McpServer],
        system_prompt: bool,
        replay: Option<&Conn>,
    ) -> Result<Arc<Session>, acp::Error> {
        self.require_init()?;
        let (workspace, client_mcp) =
            self.check_session_params(cwd, additional, mcp, system_prompt)?;
        let sid: &str = &session_id.0;
        let mut attachments = self
            .remote
            .as_ref()
            .map(|remote| (remote, remote.scope.attachments.lock().unwrap()));
        if let Some((remote, attachments)) = &attachments {
            if attachments
                .get(sid)
                .is_some_and(|owner| *owner != remote.id)
            {
                return Err(invalid_params(
                    "session is attached to another ACP connection",
                ));
            }
        }
        let session = Session::new(
            workspace,
            client_mcp,
            None,
            self.loaded.config.acp.planning_mode,
        );
        let reserved = self.reserve(sid, session.clone())?;
        if !reserved && !self.loaded.config.acp.planning_mode {
            if let Some(attached) = self.sessions.lock().unwrap().get(sid) {
                *session.selection.lock().unwrap() = attached.selection.lock().unwrap().clone();
            }
        }
        let r = self
            .restore_updates(sid, &session, replay.is_some())
            .and_then(|updates| {
                if let Some(cx) = replay {
                    for update in updates {
                        notify(
                            cx,
                            None,
                            s::SessionNotification::new(sid.to_string(), update),
                        )?;
                    }
                }
                Ok(())
            });
        match &r {
            Ok(()) => {
                if let Some((remote, attachments)) = &mut attachments {
                    attachments.insert(sid.to_owned(), remote.id);
                }
                self.sessions
                    .lock()
                    .unwrap()
                    .insert(sid.to_string(), session.clone());
            }
            Err(_) if reserved => self.release(sid),
            Err(_) => {}
        }
        r.map(|()| session)
    }

    fn reserve_remote_load(
        self: &Arc<Self>,
        req: &s::LoadSessionRequest,
    ) -> Result<(LoadReservation, Arc<Session>), acp::Error> {
        self.require_init()?;
        let (workspace, client_mcp) = self.check_session_params(
            &req.cwd,
            &req.additional_directories,
            &req.mcp_servers,
            req.system_prompt.is_some(),
        )?;
        let sid = req.session_id.0.to_string();
        let remote = self.remote.as_ref().expect("WebSocket load");
        let mut owners = remote.scope.attachments.lock().unwrap();
        if remote.wire.cancel.is_cancelled() {
            return Err(invalid_params("ACP WebSocket connection is closing"));
        }
        if owners.get(&sid).is_some_and(|owner| *owner != remote.id) {
            return Err(invalid_params(
                "session is attached to another ACP connection",
            ));
        }
        let sessions = self.sessions.lock().unwrap();
        let mut pending = self.pending_load.lock().unwrap();
        if pending.is_some() {
            return Err(invalid_params(
                "a session history is already loading on this connection",
            ));
        }
        match sessions.get(&sid) {
            Some(found) if found.closing.load(Ordering::Acquire) => {
                return Err(invalid_params("session is closing"));
            }
            Some(found) if found.active.lock().unwrap().is_some() => {
                return Err(invalid_params("session has a prompt turn in flight"));
            }
            None if sessions.len() >= self.loaded.config.limits.max_acp_sessions => {
                return Err(invalid_params(
                    "session limit reached while loading history",
                ));
            }
            _ => {}
        }
        let new_attachment = owners.insert(sid.clone(), remote.id).is_none();
        *pending = Some(sid.clone());
        let session = Session::new(
            workspace,
            client_mcp,
            None,
            self.loaded.config.acp.planning_mode,
        );
        if !self.loaded.config.acp.planning_mode {
            if let Some(attached) = sessions.get(&sid) {
                *session.selection.lock().unwrap() = attached.selection.lock().unwrap().clone();
            }
        }
        Ok((
            LoadReservation {
                shared: self.clone(),
                sid,
                new_attachment,
            },
            session,
        ))
    }

    fn restore_updates(
        &self,
        sid: &str,
        session: &Session,
        replay: bool,
    ) -> Result<Vec<s::SessionUpdate>, acp::Error> {
        if self
            .sessions
            .lock()
            .unwrap()
            .get(sid)
            .is_some_and(|s| s.active.lock().unwrap().is_some())
        {
            return Err(rpc(
                acp::Error::invalid_request(),
                "session has a prompt turn in flight",
                json!({}),
            ));
        }
        let engine = self.engine_for(
            &session.workspace,
            &session.client_mcp,
            Arc::new(NullSink),
            None,
            None,
        )?;
        if self.remote.is_some() && engine.store.writer_live(sid).map_err(|e| map_harness(&e))? {
            return Err(invalid_params("session has a journal writer in flight"));
        }
        let state = engine.store.inspect(sid).map_err(|e| map_harness(&e))?;
        state
            .check_acp_cwd(&session.workspace)
            .map_err(|e| map_harness(&e))?;
        // Both methods require the recorded grant, including client MCP pins.
        if !state.grants_recorded
            || state.grants_workspace != engine.grants.workspace
            || state.grants_tools != engine.grants.tools
        {
            return Err(map_harness(&HarnessError::GrantsChanged {
                session: format!(
                    "workspace={:?} tools={:?}",
                    state.grants_workspace, state.grants_tools
                ),
                config: format!(
                    "workspace={:?} tools={:?}",
                    engine.grants.workspace, engine.grants.tools
                ),
            }));
        }
        engine
            .check_history_images(sid, &state.messages)
            .map_err(|e| map_harness(&e))?;
        self.attach_picker(session, &engine);
        if replay {
            let records = engine.store.records(sid).map_err(|e| map_harness(&e))?;
            let dangling: Vec<String> = state
                .dangling
                .iter()
                .map(|d| d.attempt_id.clone())
                .collect();
            return Ok(replay_updates(&records, &dangling));
        }
        Ok(Vec::new())
    }

    fn supports_retry(&self) -> bool {
        self.loaded
            .config
            .goal
            .as_ref()
            .and_then(crate::goal::GoalConfig::workboard)
            .is_some_and(|goal| goal.wait_for_review && !goal.delegate_group)
    }

    fn prompt_input(
        &self,
        req: &s::PromptRequest,
        selected: Option<String>,
    ) -> Result<PromptInput, acp::Error> {
        if let Some(s::ContentBlock::Text(text)) = req.prompt.first() {
            if let Some(command) = commands::Command::parse(&text.text)? {
                if selected.is_some() {
                    return Err(invalid_params(
                        "Local skill selection cleared. Resend the session command without a selected skill.",
                    ));
                }
                if req.prompt.len() != 1 {
                    return Err(invalid_params(
                        "Send a session command as one text block without attachments.",
                    ));
                }
                return Ok(PromptInput::SessionCommand(command));
            }
        }
        if let Some(name) = selected {
            if !matches!(req.prompt.as_slice(), [s::ContentBlock::Text(t)]
                if !t.text.trim().is_empty() && t.text.split_whitespace().next() != Some("/retry"))
            {
                return Err(invalid_params(
                    "Local skill selection cleared. Send one non-empty text block without /retry",
                ));
            }
            let (task, _) = prompt_content(&req.prompt, None)?;
            return Ok(PromptInput::LocalSkill { task, name });
        }
        let vision = self.loaded.config.provider.vision.unwrap_or(false);
        Ok(match req.prompt.as_slice() {
            [s::ContentBlock::Text(text)] if text.text == "/retry" => {
                if self
                    .loaded
                    .config
                    .goal
                    .as_ref()
                    .and_then(crate::goal::GoalConfig::workboard)
                    .is_some_and(|goal| goal.delegate_group)
                {
                    return Err(map_harness(&HarnessError::SessionInvalid(
                        crate::goal::team::NO_RETRY.into(),
                    )));
                }
                if !self.supports_retry() {
                    return Err(invalid_params(
                        "/retry requires a receipt-backed Workboard goal with [goal] wait_for_review = true. Inspect the interrupted turn and its effects before giving a new instruction.",
                    ));
                }
                PromptInput::Retry
            }
            [s::ContentBlock::Text(text)]
                if self.supports_retry()
                    && text.text.split_whitespace().next() == Some("/retry") =>
            {
                return Err(invalid_params(
                    "send exactly /retry in the original session",
                ));
            }
            _ => {
                let (task, images) =
                    prompt_content(&req.prompt, vision.then_some(&self.loaded.config.limits))?;
                PromptInput::Task(task, images)
            }
        })
    }

    /// Admit a prompt turn: validate, mark the session busy, return its cancel token.
    fn begin_prompt(&self, req: &s::PromptRequest, cx: &Conn) -> Result<PromptTurn, acp::Error> {
        self.require_init()?;
        let sid = req.session_id.0.to_string();
        if self.pending_load.lock().unwrap().as_deref() == Some(&sid) {
            return Err(invalid_params("session history is still loading"));
        }
        let session = self
            .sessions
            .lock()
            .unwrap()
            .get(&sid)
            .cloned()
            .ok_or_else(|| {
                rpc(
                    not_found(),
                    "unknown session (use session/new, session/load or session/resume on this connection)",
                    json!({"sessionId": sid}),
                )
            })?;
        let cancel = self
            .remote
            .as_ref()
            .map_or_else(CancellationToken::new, |remote| {
                remote.wire.cancel.child_token()
            });
        let acp_cancellation;
        let input;
        let selection;
        {
            let mut active = session.active.lock().unwrap();
            if session.closing.load(Ordering::Acquire) {
                return Err(invalid_params("session is closing"));
            }
            if active.is_some() {
                return Err(rpc(
                    acp::Error::invalid_request(),
                    "a prompt turn is already in flight for this session",
                    json!({}),
                ));
            }
            if cancel.is_cancelled() {
                return Err(invalid_params("ACP WebSocket connection is closing"));
            }
            let selected = self.take_skill(&session, &sid, cx)?;
            input = self.prompt_input(req, selected)?;
            selection = session.selection.lock().unwrap().clone();
            if selection.protected_plan() && !matches!(&input, PromptInput::Task(..)) {
                return Err(invalid_params(
                    "Only ordinary prompts are available in Plan",
                ));
            }
            acp_cancellation = self.remote.as_ref().map(|remote| AcpCancellation {
                disconnected: remote.wire.cancel.clone(),
                explicit: remote.wire.start_turn(&sid),
            });
            *active = Some(ActiveTurn {
                cancel: cancel.clone(),
                run_id: None,
            });
        }
        Ok(PromptTurn {
            session,
            sid,
            input,
            selection,
            cancel,
            acp_cancellation,
        })
    }

    async fn run_prompt(
        &self,
        turn: PromptTurn,
        cx: Conn,
    ) -> Result<s::PromptResponse, acp::Error> {
        let PromptTurn {
            session,
            sid,
            input,
            selection,
            cancel,
            acp_cancellation,
        } = turn;
        if self.remote.is_some() {
            self.workspace(&session.workspace)?;
        }
        if let PromptInput::SessionCommand(command) = input {
            return self
                .session_command(command, &sid, &session, &selection, cancel, &cx)
                .await;
        }
        if self
            .loaded
            .config
            .goal
            .as_ref()
            .and_then(crate::goal::GoalConfig::workboard)
            .is_some_and(|goal| goal.delegate_group)
        {
            let store = SessionStore::new(&self.home, &self.loaded.config.agent.id);
            let fresh = session.fresh_goal.is_some()
                && matches!(&input, PromptInput::Task(_, images) if images.is_empty())
                && store.inspect(&sid).is_ok_and(|state| state.records == 1);
            if !fresh {
                return Err(map_harness(&HarnessError::SessionInvalid(
                    crate::goal::team::NO_RETRY.into(),
                )));
            }
        }
        let sink = Arc::new(AcpSink {
            cx: cx.clone(),
            session_id: sid.clone(),
            streamed: Default::default(),
            steering: self.loaded.config.acp.steering.then(|| session.clone()),
            terminal_goal_view: (self.goal_status.get() == Some(&true)).then(|| Mutex::new(None)),
            wire: self.remote.as_ref().map(|remote| remote.wire.clone()),
        });
        // MCP servers (operator-configured and client-supplied) are started for
        // this turn and ALWAYS shut down when it ends (completed, failed,
        // cancelled, deadline, or client disconnect, which cancels the turn).
        let host = if self.loaded.config.mcp_servers.is_empty() && session.client_mcp.is_empty() {
            None
        } else {
            match connect_mcp(
                &self.loaded,
                &session.client_mcp,
                Some(&session.workspace),
                &cancel,
            )
            .await
            {
                Ok(host) => Some(Arc::new(host)),
                Err(HarnessError::Mcp {
                    code: "mcp_connect_failed",
                    ..
                }) if cancel.is_cancelled() => {
                    return map_outcome(&crate::engine::cancelled_before_run());
                }
                Err(error) => return Err(map_harness(&error)),
            }
        };
        let result = async {
            let mut engine = self.engine_for(
                &session.workspace,
                &session.client_mcp,
                sink.clone(),
                Some(Arc::new(AcpApprover {
                    cx: cx.clone(),
                    explicit_cancel: acp_cancellation.as_ref().map(|c| c.explicit.clone()),
                })),
                host.clone(),
            )?;
            if self.operator_questions.get() == Some(&true)
                && crate::operator_question::workspace_is_separate(
                    &session.workspace,
                    &self.home,
                    &self.loaded.config_file,
                )
            {
                engine.registry.register(Arc::new(question::Question::new(cx)));
            }
            self.apply_selection(&selection, &mut engine)?;
            let request = |task| RunRequest {
                task,
                session_id: Some(sid.clone()),
                ack_interrupted: vec![],
                allow_instruction_change: false,
                allow_grants_change: false,
            };
            let out = match input {
                PromptInput::SessionCommand(_) => unreachable!("handled before integration startup"),
                PromptInput::LocalSkill { task, name } => {
                    // Detect a catalog change even if another process has since
                    // accepted new grants on the journal. run_with_skill also
                    // enforces the current policy, reader digest and resume pins.
                    if !session
                        .picker
                        .get()
                        .is_some_and(|picker| picker.matches(&engine))
                    {
                        let message = "Local skills or grants changed. Selection cleared. Restore the original files or start a new session and select again.";
                        return Err(rpc(
                            acp::Error::invalid_request(),
                            message,
                            json!({"code": "grants_changed", "detail": message}),
                        ));
                    }
                    engine
                        .run_with_skill(request(task), &name, cancel)
                        .await
                        .map_err(|e| map_harness(&e))
                }
                PromptInput::Task(task, images) => engine
                    .run_with_acp_images(
                        request(task),
                        images,
                        cancel,
                        session.fresh_goal.clone(),
                        acp_cancellation,
                    )
                    .await
                    .map_err(|e| map_harness(&e)),
                PromptInput::Retry => engine
                    .retry_goal_review_acp(sid, cancel, acp_cancellation)
                    .await
                    .map_err(|e| {
                        if let HarnessError::SessionInvalid(reason) = &e {
                            rpc(
                                acp::Error::invalid_request(),
                                reason.clone(),
                                json!({"code": e.code(), "detail": e.to_string()}),
                            )
                        } else {
                            map_harness(&e)
                        }
                    }),
            }?;
            let mut response = map_outcome(&out);
            let terminal = sink
                .terminal_goal_view
                .as_ref()
                .and_then(|terminal| terminal.lock().unwrap().take());
            if let Some(view) = terminal.and_then(|view| serde_json::to_value(view).ok()) {
                match &mut response {
                    Ok(response) => {
                        response
                            .meta
                            .get_or_insert_with(Default::default)
                            .insert(GOAL_STATUS_CAPABILITY.into(), view);
                    }
                    Err(error) => {
                        if let Some(data) = error.data.as_mut().and_then(Value::as_object_mut) {
                            data.insert(GOAL_STATUS_CAPABILITY.into(), view);
                        }
                    }
                }
            }
            response
        }
        .await;
        if let Some(h) = &host {
            h.shutdown().await;
        }
        result
    }

    fn cancel(&self, sid: &str, cx: &Conn) -> Result<(), acp::Error> {
        if let Some(remote) = &self.remote {
            remote.wire.cancel_explicitly(sid);
        }
        let session = self.sessions.lock().unwrap().get(sid).cloned();
        if let Some(session) = session {
            let active = session.active.lock().unwrap();
            if let Some(turn) = active.as_ref() {
                turn.cancel.cancel();
            } else {
                self.take_skill(&session, sid, cx)?;
            }
        }
        Ok(())
    }

    fn cancel_all(&self) {
        for s in self.sessions.lock().unwrap().values() {
            if let Some(t) = s.active.lock().unwrap().as_ref() {
                t.cancel.cancel();
            }
        }
    }
}

/// Spawn a prompt task, first reaping every task that has already finished so
/// the tracked set is bounded by the prompts and closes actually running
/// rather than growing per prompt. Returns
/// the number of tasks tracked after the spawn.
fn spawn_reaping<F>(runs: &Mutex<tokio::task::JoinSet<()>>, fut: F) -> usize
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let mut runs = runs.lock().unwrap();
    while runs.try_join_next().is_some() {}
    runs.spawn(fut);
    runs.len()
}

fn initialize_response(
    vision: bool,
    steering: bool,
    goal_status: bool,
    operator_questions: bool,
    session_delete: bool,
) -> s::InitializeResponse {
    // Version negotiation: the SDK pins this connection to protocol v1 and
    // answers with the version this agent supports (v1); a client that cannot
    // speak it must disconnect, per the spec.
    let capabilities = s::AgentCapabilities::new()
        .load_session(true)
        .session_capabilities(
            s::SessionCapabilities::new()
                .list(s::SessionListCapabilities::new())
                .resume(s::SessionResumeCapabilities::new())
                .fork(s::SessionForkCapabilities::new())
                .title(s::SessionTitleCapabilities::new())
                .delete(session_delete.then(s::SessionDeleteCapabilities::new))
                .close(s::SessionCloseCapabilities::new()),
        )
        .prompt_capabilities(
            s::PromptCapabilities::new()
                .image(vision)
                .embedded_context(true),
        )
        .mcp_capabilities(s::McpCapabilities::new());
    let mut meta = if steering {
        steering::capability()
    } else {
        s::Meta::default()
    };
    if goal_status {
        meta.insert(GOAL_STATUS_CAPABILITY.into(), json!({"version": 1}));
    }
    if operator_questions {
        meta.insert(question::CAPABILITY.into(), json!({"version": 1}));
    }
    let capabilities = if meta.is_empty() {
        capabilities
    } else {
        capabilities.meta(meta)
    };
    s::InitializeResponse::new(ProtocolVersion::V1)
        .agent_capabilities(capabilities)
        // No authentication is required for a local stdio agent: no methods
        // are advertised and `authenticate` is rejected.
        .auth_methods(vec![])
        .agent_info(s::Implementation::new(
            "soulsteads-harness",
            env!("CARGO_PKG_VERSION"),
        ))
}

/// Bounded newline-delimited reader: a line over `max` bytes is an error
/// instead of unbounded buffering.
fn bounded_lines<R>(reader: R, max: usize) -> impl Stream<Item = std::io::Result<String>> + Send
where
    R: tokio::io::AsyncBufRead + Unpin + Send + 'static,
{
    futures::stream::unfold((reader, false), move |(mut r, done)| async move {
        if done {
            return None;
        }
        let mut buf: Vec<u8> = Vec::new();
        loop {
            let avail = match r.fill_buf().await {
                Ok(a) => a,
                Err(e) => return Some((Err(e), (r, true))),
            };
            if avail.is_empty() {
                if buf.is_empty() {
                    return None;
                }
                break;
            }
            match avail.iter().position(|b| *b == b'\n') {
                Some(i) => {
                    if buf.len() + i > max {
                        return Some((Err(oversize(max)), (r, true)));
                    }
                    buf.extend_from_slice(&avail[..i]);
                    r.consume(i + 1);
                    break;
                }
                None => {
                    let n = avail.len();
                    if buf.len() + n > max {
                        return Some((Err(oversize(max)), (r, true)));
                    }
                    buf.extend_from_slice(avail);
                    r.consume(n);
                }
            }
        }
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        Some((Ok(String::from_utf8_lossy(&buf).into_owned()), (r, false)))
    })
}

fn oversize(max: usize) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("protocol frame exceeds {max} bytes; closing the connection"),
    )
}

fn line_sink<W>(w: W) -> Pin<Box<dyn Sink<String, Error = std::io::Error> + Send>>
where
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    Box::pin(futures::sink::unfold(w, |mut w, line: String| async move {
        w.write_all(line.as_bytes()).await?;
        w.write_all(b"\n").await?;
        w.flush().await?;
        Ok::<_, std::io::Error>(w)
    }))
}

/// Serve ACP v1 on stdin/stdout until the client disconnects. Fails fast (before
/// reading any frame) if the engine cannot be built from the config.
pub async fn serve_stdio(loaded: Loaded, home: PathBuf) -> Result<(), HarnessError> {
    build_engine_with(&loaded, &home, Arc::new(NullSink), EngineOptions::default())?;
    crate::skill_sync::on_start(&loaded, &CancellationToken::new()).await?;
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let incoming = bounded_lines(stdin, MAX_FRAME_BYTES);
    let outgoing = line_sink(tokio::io::stdout());
    serve_connection(
        Arc::new(loaded),
        home,
        acp::Lines::new(outgoing, Box::pin(incoming)),
        Surface::Stdio,
    )
    .await
}

/// Serve ACP on any SDK transport. The local skill picker requires stdio.
pub async fn serve(
    loaded: Loaded,
    home: PathBuf,
    transport: impl acp::ConnectTo<Agent>,
) -> Result<(), HarnessError> {
    serve_connection(Arc::new(loaded), home, transport, Surface::Custom).await
}

enum Surface {
    Stdio,
    Custom,
    WebSocket(RemoteAttachment),
}

async fn serve_connection(
    loaded: Arc<Loaded>,
    home: PathBuf,
    transport: impl acp::ConnectTo<Agent>,
    surface: Surface,
) -> Result<(), HarnessError> {
    let stdio = matches!(surface, Surface::Stdio);
    let operator_questions = stdio && question::enabled(&loaded);
    // A remote, custom or goal connection never receives archive authority.
    let session_delete = stdio && loaded.config.goal.is_none();
    let remote = match surface {
        Surface::WebSocket(attachment) => Some(attachment),
        _ => None,
    };
    let shared = Arc::new(Shared {
        loaded,
        home,
        initialized: AtomicBool::new(false),
        goal_status: OnceLock::new(),
        operator_questions: OnceLock::new(),
        stdio_config_options: OnceLock::new(),
        sessions: Mutex::new(HashMap::new()),
        pending_load: Mutex::new(None),
        runs: Mutex::new(tokio::task::JoinSet::new()),
        corrections: Mutex::new(Default::default()),
        remote,
    });
    let (steer, steer_status) = (shared.clone(), shared.clone());
    let network = shared.remote.is_some();
    let (s1, s2, s3, s4, s5, s6, s7, s8) = (
        shared.clone(),
        shared.clone(),
        shared.clone(),
        shared.clone(),
        shared.clone(),
        shared.clone(),
        shared.clone(),
        shared.clone(),
    );
    let config_control = shared.clone();
    let mode_control = shared.clone();
    let close_control = shared.clone();
    let delete_control = shared.clone();
    let fork_control = shared.clone();
    let title_control = shared.clone();
    let result = Agent
        .v1()
        .on_receive_request(
            async move |req: s::SetSessionConfigOptionRequest, responder, cx| {
                responder.respond_with_result(config_control.set_config_option(&req, &cx))
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: s::SetSessionModeRequest, responder, cx| {
                responder.respond_with_result(mode_control.set_session_mode(&req, &cx))
            },
            acp::on_receive_request!(),
        )
        .name("soulsteads-harness")
        .on_receive_request(
            async move |req: s::InitializeRequest, responder, _cx| {
                s1.stdio_config_options.get_or_init(|| {
                    stdio
                        && req.protocol_version == ProtocolVersion::V1
                        && req
                            .client_capabilities
                            .session
                            .as_ref()
                            .and_then(|s| s.config_options.as_ref())
                            .is_some()
                });
                let requested = req.protocol_version == ProtocolVersion::V1
                    && req
                        .client_capabilities
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.get(GOAL_STATUS_CAPABILITY))
                        == Some(&json!({"version": 1}));
                let goal_status = *s1.goal_status.get_or_init(|| requested);
                let forms = operator_questions
                    && req.protocol_version == ProtocolVersion::V1
                    && req
                        .client_capabilities
                        .elicitation
                        .as_ref()
                        .is_some_and(s::ElicitationCapabilities::supports_form);
                let operator_questions = *s1.operator_questions.get_or_init(|| forms);
                s1.initialized.store(true, Ordering::SeqCst);
                responder.respond(initialize_response(
                    s1.loaded.config.provider.vision.unwrap_or(false),
                    s1.loaded.config.acp.steering,
                    goal_status && requested,
                    operator_questions && forms,
                    session_delete,
                ))
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: s::AuthenticateRequest, responder, _cx| {
                let _ = s2.require_init();
                responder.respond_with_error(rpc(
                    acp::Error::invalid_params(),
                    if network {
                        "authentication is completed by the WebSocket upgrade"
                    } else {
                        "no authentication is required or offered by this local agent"
                    },
                    json!({"methodId": req.method_id.0.to_string()}),
                ))
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: s::NewSessionRequest, responder, cx| match s3.new_session(&req) {
                Ok(response) => {
                    let sid = response.session_id.clone();
                    responder.respond(response)?;
                    s3.advertise_commands(&cx, sid)
                }
                Err(e) => responder.respond_with_error(e),
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: s::ListSessionsRequest, responder, _cx| {
                responder.respond_with_result(s7.list_sessions(&req))
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: s::ForkSessionRequest, responder, cx| match fork_control
                .fork_session(&req)
            {
                Ok(response) => {
                    let sid = response.session_id.clone();
                    responder.respond(response)?;
                    fork_control.advertise_commands(&cx, sid)
                }
                Err(e) => responder.respond_with_error(e),
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: s::SetSessionTitleRequest, responder, _cx| {
                responder.respond_with_result(title_control.set_session_title(&req))
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: s::LoadSessionRequest, responder, cx| {
                if let Some(remote) = &s4.remote {
                    let (reservation, session) = match s4.reserve_remote_load(&req) {
                        Ok(value) => value,
                        Err(error) => return responder.respond_with_error(error),
                    };
                    let wire = remote.wire.clone();
                    let sh = s4.clone();
                    spawn_reaping(&s4.runs, async move {
                        let result = async {
                            let sid = reservation.sid.clone();
                            let updates = sh.restore_updates(&sid, &session, true)?;
                            for update in updates {
                                wire.notify_replay(
                                    &cx,
                                    s::SessionNotification::new(sid.clone(), update),
                                )
                                .await?;
                            }
                            wire.notify_replay(
                                &cx,
                                s::SessionNotification::new(sid, sh.command_update()),
                            )
                            .await?;
                            if wire.cancel.is_cancelled() {
                                return Err(invalid_params("ACP WebSocket connection is closing"));
                            }
                            let mut response = s::LoadSessionResponse::new();
                            response.config_options = sh.session_options(&session);
                            response.modes = sh.session_modes(&session);
                            reservation.attach(session);
                            Ok(response)
                        }
                        .await;
                        let _ = responder.respond_with_result(result);
                    });
                    return Ok(());
                }
                match s4.restore_session(
                    &req.session_id,
                    &req.cwd,
                    &req.additional_directories,
                    &req.mcp_servers,
                    req.system_prompt.is_some(),
                    Some(&cx),
                ) {
                    Ok(session) => {
                        let mut response = s::LoadSessionResponse::new();
                        response.config_options = s4.session_options(&session);
                        response.modes = s4.session_modes(&session);
                        responder.respond(response)?;
                        s4.advertise_commands(&cx, req.session_id)
                    }
                    Err(e) => responder.respond_with_error(e),
                }
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: s::ResumeSessionRequest, responder, cx| match s8.restore_session(
                &req.session_id,
                &req.cwd,
                &req.additional_directories,
                &req.mcp_servers,
                req.system_prompt.is_some(),
                None,
            ) {
                Ok(session) => {
                    let mut response = s::ResumeSessionResponse::new();
                    response.config_options = s8.session_options(&session);
                    response.modes = s8.session_modes(&session);
                    responder.respond(response)?;
                    s8.advertise_commands(&cx, req.session_id)
                }
                Err(e) => responder.respond_with_error(e),
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: s::DeleteSessionRequest, responder, _cx| {
                if !session_delete {
                    return responder.respond_with_error(acp::Error::method_not_found());
                }
                responder.respond_with_result(delete_control.delete_session(&req))
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: s::CloseSessionRequest, responder, _cx| {
                let sid = req.session_id.0.to_string();
                match close_control.begin_close(&sid) {
                    Ok(Some(session)) => {
                        let shared = close_control.clone();
                        spawn_reaping(&close_control.runs, async move {
                            shared.finish_close(&sid, &session).await;
                            let _ = responder.respond(s::CloseSessionResponse::new());
                        });
                        Ok(())
                    }
                    Ok(None) => responder.respond(s::CloseSessionResponse::new()),
                    Err(error) => responder.respond_with_error(error),
                }
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: PromptRequest, responder, cx| match s5.begin_prompt(&req.0, &cx) {
                Err(e) => responder.respond_with_error(e),
                Ok(turn) => {
                    let sh = s5.clone();
                    // Runs on our own task (not inside the dispatch loop) so
                    // cancel/permission traffic keeps flowing.
                    spawn_reaping(&s5.runs, async move {
                        let session = turn.session.clone();
                        let sid = turn.sid.clone();
                        let result = sh.run_prompt(turn, cx).await;
                        // Free the session BEFORE answering so the client's
                        // next prompt is not refused as "in flight".
                        let mut active = session.active.lock().unwrap();
                        if let Some(remote) = &sh.remote {
                            remote.wire.finish_turn(&sid);
                        }
                        *active = None;
                        let _ = responder.respond_with_result(result);
                        session.settled.notify_one();
                    });
                    Ok(())
                }
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: steering::SteerRequest, responder, _cx| {
                responder.respond_with_result(steer.steer_request(req))
            },
            acp::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: steering::StatusRequest, responder, _cx| {
                responder.respond_with_result(steer_status.status_request(req))
            },
            acp::on_receive_request!(),
        )
        .on_receive_notification(
            async move |n: s::CancelNotification, cx| s6.cancel(&n.session_id.0, &cx),
            acp::on_receive_notification!(),
        )
        .connect_to(transport)
        .await;

    // Client gone (or transport error): stop every in-flight run and let each
    // write its terminal journal record, so state stays honest.
    shared.cancel_all();
    let mut runs = std::mem::take(&mut *shared.runs.lock().unwrap());
    let drain = async { while runs.join_next().await.is_some() {} };
    if tokio::time::timeout(SHUTDOWN_GRACE, drain).await.is_err() {
        if network {
            eprintln!("acp websocket: cancelling stalled turn tasks");
            runs.abort_all();
            // Keep the attachment until aborted futures and their resource
            // guards are dropped. The next connection must not race cleanup.
            while runs.join_next().await.is_some() {}
        } else {
            eprintln!("acp: in-flight runs did not stop within {SHUTDOWN_GRACE:?}; exiting");
        }
    }
    result.map_err(|e| {
        if network {
            HarnessError::Io("ACP WebSocket protocol connection ended".into())
        } else {
            HarnessError::Io(format!("acp transport: {} {:?}", e.message, e.data))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn finished_prompt_tasks_are_reaped_not_accumulated() {
        let runs = Mutex::new(tokio::task::JoinSet::new());
        let mut max_tracked = 0;
        for _ in 0..200 {
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            max_tracked = max_tracked.max(spawn_reaping(&runs, async move {
                let _ = tx.send(());
            }));
            rx.await.unwrap();
            // let the finished task be marked complete before the next admission
            tokio::task::yield_now().await;
        }
        assert!(max_tracked <= 2, "tracked set grew to {max_tracked}");
        assert!(runs.lock().unwrap().len() <= 1);
    }
}
