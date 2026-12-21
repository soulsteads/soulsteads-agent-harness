//! Structured errors. Every error has a stable machine-readable `code`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// A bounded set of exact Model Router error codes safe to record privately.
/// Unknown or upstream-defined codes are intentionally omitted.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RouterErrorCategory {
    AuthCapacity,
    ClassCapacity,
    ClassCapacityExhausted,
    CloudCapacity,
    CloudNotAllowed,
    CodexAuthRejected,
    CodexAuthUnavailable,
    CodexResponse,
    CodexSessionUnavailable,
    CodexTransport,
    ContextLengthExceeded,
    Forbidden,
    InvalidApiKey,
    InvalidJson,
    InvalidModel,
    InvalidRequest,
    InvalidResponseFormat,
    InvalidSession,
    InvalidToolOutput,
    InvalidTools,
    JsonRequired,
    MemoryCapacity,
    MemoryDisabled,
    MemoryNotAllowed,
    ModelNotAllowed,
    ModelNotFound,
    NoServingCapacity,
    RateLimitExceeded,
    RequestIdUnavailable,
    RequestTooLarge,
    RetainNotAllowed,
    RouteNotAllowed,
    RouteUnavailable,
    TimeoutBudget,
    UnsupportedEndpoint,
    UnsupportedMessageField,
    UnsupportedModality,
    UnsupportedParameter,
    UpstreamAuthError,
    UpstreamError,
    UpstreamTransport,
    WrongEndpoint,
}

#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    #[error("invalid configuration: {0}")]
    Config(String),
    #[error("no model configured: set provider.model")]
    MissingModel,
    #[error("no endpoint configured: set provider.base_url or provider.base_url_env")]
    MissingEndpoint,
    #[error("credential environment variable `{0}` is not set or empty")]
    MissingCredential(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// Media the configured provider is not declared to accept (for example an
    /// image while `provider.vision` is not enabled). Refused before any
    /// session write or model request; never dropped or described instead.
    #[error("unsupported media: {0}")]
    UnsupportedMedia(String),
    #[error("the selected remote skill could not be read or verified")]
    RemoteSkillActivation,
    /// An attached image failed validation (size, content type, encoding, count).
    #[error("invalid image: {0}")]
    InvalidImage(String),
    /// A declared confinement (`[commands] sandbox = "landlock"`) cannot be
    /// enforced here. Fail closed: nothing runs unconfined in its place.
    #[error("sandbox unavailable: {0}; refusing to run commands unconfined (choose sandbox = \"none\" only if you trust them with your full OS privileges)")]
    SandboxUnavailable(String),
    #[error(
        "a2a server is not enabled: set [a2a] enabled = true (the listener is off by default)"
    )]
    A2aDisabled,
    #[error("a2a bind address `{0}` refused: only loopback addresses are allowed in this milestone (no TLS termination or public exposure exists)")]
    A2aBindRefused(String),
    #[error("a2a bearer token in environment variable `{var}` is not acceptable: {why} (grammar: {min}+ visible ASCII characters 0x21-0x7E, no whitespace or control characters)", min = crate::a2a::TOKEN_MIN_LEN)]
    A2aTokenInvalid { var: String, why: &'static str },
    #[error("A2A task readback failed: {0}")]
    A2aReadback(&'static str),
    #[error("A2A task wait deadline expired")]
    A2aWaitExpired,
    /// `facts` are TYPED transport facts recorded by the adapter where the
    /// failure happened (stage, HTTP status from the response line, served
    /// model when the server already reported it). They are never parsed back
    /// out of `message`. `None` for errors raised without them.
    #[error("provider error ({kind}): {message}")]
    Provider {
        kind: &'static str,
        message: String,
        facts: Option<Box<ProviderFacts>>,
    },
    #[error("session `{0}` not found for this agent")]
    SessionNotFound(String),
    #[error("session invalid: {0}")]
    SessionInvalid(String),
    #[error("session belongs to a different agent")]
    SessionAgentMismatch,
    #[error("session is locked by another live run (pid {0})")]
    SessionLocked(u32),
    #[error("session was created with model `{session}` but config selects `{config}`; refusing to switch silently")]
    ModelMismatch { session: String, config: String },
    #[error("session was created with {what} `{session}` but config selects `{config}`; refusing to switch silently")]
    ProviderMismatch {
        what: &'static str,
        session: String,
        config: String,
    },
    #[error("session instructions hash is {session} but config now yields {config}; refusing to change instructions silently (pass --allow-instruction-change to record the change and continue)")]
    InstructionsChanged { session: String, config: String },
    #[error("session was created with {session} but the current config grants {config}; refusing to change workspace/tool grants silently (pass --allow-grants-change to record the change and continue)")]
    GrantsChanged { session: String, config: String },
    #[error("interrupted tool attempt(s) with unknown effect (attempt ids): {0:?}; automatic replay refused; acknowledge with --ack-interrupted <attempt_id> after inspecting (`show` lists them)")]
    InterruptedEffect(Vec<String>),
    #[error("unknown attempt id to acknowledge: {0}")]
    UnknownAck(String),
    #[error("journal corrupt at byte {offset}: {detail}; the bytes were preserved unchanged and the session needs operator attention")]
    JournalCorrupt { offset: usize, detail: String },
    #[error("journal error: {0}")]
    Journal(String),
    #[error("io error: {0}")]
    Io(String),
    /// The session lock file exists but could not be opened to test for a live
    /// writer (`show` cannot tell whether a run is in progress).
    #[error(
        "cannot establish whether a run is live: the session lock file could not be opened: {0}"
    )]
    LockUnreadable(String),
    /// MCP client failure for one configured server. `code` is stable and
    /// machine-readable (`mcp_spawn_failed`, `mcp_connect_failed`,
    /// `mcp_handshake_failed`, `mcp_unsupported_version`, `mcp_list_failed`,
    /// `mcp_auth_unsupported`, `mcp_invalid_config`, `mcp_insecure_url`).
    #[error("mcp server `{server}` ({code}): {message}")]
    Mcp {
        server: String,
        code: &'static str,
        message: String,
    },
}

pub(crate) const ROUTER_ADMISSION_RATE_LIMIT: &str = "router_admission_rate_limit";

impl HarnessError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Config(_) => "config_invalid",
            Self::MissingModel => "missing_model",
            Self::MissingEndpoint => "missing_endpoint",
            Self::MissingCredential(_) => "missing_credential",
            Self::Unsupported(_) => "unsupported",
            Self::UnsupportedMedia(_) => "unsupported_media",
            Self::RemoteSkillActivation => "remote_skill_activation_failed",
            Self::InvalidImage(_) => "invalid_image",
            Self::SandboxUnavailable(_) => "sandbox_unavailable",
            Self::A2aDisabled => "a2a_disabled",
            Self::A2aBindRefused(_) => "a2a_bind_refused",
            Self::A2aTokenInvalid { .. } => "a2a_token_invalid",
            Self::A2aReadback(_) => "a2a_readback_failed",
            Self::A2aWaitExpired => "a2a_wait_expired",
            Self::Provider { .. } => "provider_error",
            Self::SessionNotFound(_) => "session_not_found",
            Self::SessionInvalid(_) => "session_invalid",
            Self::SessionAgentMismatch => "session_agent_mismatch",
            Self::SessionLocked(_) => "session_locked",
            Self::ModelMismatch { .. } => "model_mismatch",
            Self::ProviderMismatch { .. } => "provider_mismatch",
            Self::InstructionsChanged { .. } => "instructions_changed",
            Self::GrantsChanged { .. } => "grants_changed",
            Self::InterruptedEffect(_) => "interrupted_effect",
            Self::UnknownAck(_) => "unknown_ack",
            Self::JournalCorrupt { .. } => "journal_corrupt",
            Self::Journal(_) => "journal_error",
            Self::Io(_) => "io_error",
            Self::LockUnreadable(_) => "lock_unreadable",
            Self::Mcp { code, .. } => code,
        }
    }

    pub fn mcp(server: &str, code: &'static str, message: impl Into<String>) -> Self {
        Self::Mcp {
            server: server.to_string(),
            code,
            message: message.into(),
        }
    }

    pub fn to_json(&self) -> Value {
        if matches!(
            self,
            Self::Provider {
                kind: ROUTER_ADMISSION_RATE_LIMIT,
                ..
            }
        ) {
            return json!({"type": "error", "code": "provider_rate_limited", "message": "The model router rate limit was reached. Please try again shortly."});
        }
        json!({"type": "error", "code": self.code(), "message": self.to_string()})
    }

    pub fn provider(kind: &'static str, message: impl Into<String>) -> Self {
        Self::Provider {
            kind,
            message: message.into(),
            facts: None,
        }
    }

    /// A provider error with the failure `stage` known to the adapter.
    pub fn provider_at(
        stage: &'static str,
        kind: &'static str,
        message: impl Into<String>,
    ) -> Self {
        Self::Provider {
            kind,
            message: message.into(),
            facts: Some(Box::new(ProviderFacts {
                stage,
                ..Default::default()
            })),
        }
    }

    /// Set the failure stage unless the error already carries one.
    pub fn with_stage(mut self, stage: &'static str) -> Self {
        if let Self::Provider { facts, .. } = &mut self {
            let f = facts.get_or_insert_with(Default::default);
            if f.stage.is_empty() {
                f.stage = stage;
            }
        }
        self
    }

    /// Attach the HTTP status read from the response line (typed, never from prose).
    pub fn with_http_status(mut self, status: u16) -> Self {
        if let Self::Provider { facts, .. } = &mut self {
            facts.get_or_insert_with(Default::default).http_status = Some(status);
        }
        self
    }

    /// Attach validated, bounded metadata returned by the configured router.
    pub(crate) fn with_router_diagnostics(
        mut self,
        request_id: Option<String>,
        category: Option<RouterErrorCategory>,
    ) -> Self {
        if let Self::Provider { facts, .. } = &mut self {
            let facts = facts.get_or_insert_with(Default::default);
            if request_id.is_some() {
                facts.router_request_id = request_id;
            }
            if category.is_some() {
                facts.router_error_category = category;
            }
        }
        self
    }

    /// Do not let a replay endpoint turn diagnostic headers into a secret channel.
    pub(crate) fn without_router_request_id(mut self) -> Self {
        if let Self::Provider {
            facts: Some(facts), ..
        } = &mut self
        {
            facts.router_request_id = None;
        }
        self
    }

    /// Attach the model id the server reported serving before the failure.
    pub fn with_served_model(mut self, model: Option<String>) -> Self {
        if let Self::Provider { facts, .. } = &mut self {
            if model.is_some() {
                facts.get_or_insert_with(Default::default).served_model = model;
            }
        }
        self
    }

    /// Preserve provider-reported token counts on a typed non-success.
    pub fn with_usage(mut self, usage: crate::provider::Usage) -> Self {
        if let Self::Provider { facts, .. } = &mut self {
            facts.get_or_insert_with(Default::default).usage = Some(usage);
        }
        self
    }
}

/// Typed facts about where/how a provider request failed (see
/// [`HarnessError::Provider`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProviderFacts {
    /// `send`, `http_status`, `read_body`, `parse`, `stream_read`,
    /// `stream_parse`, `stream_error_event`, `stream_incomplete`,
    /// `response_too_large`, `response_validation`, `client_build`.
    pub stage: &'static str,
    pub http_status: Option<u16>,
    pub served_model: Option<String>,
    pub router_request_id: Option<String>,
    pub router_error_category: Option<RouterErrorCategory>,
    /// Usage returned with a provider response that could not be decoded as a completion.
    pub usage: Option<crate::provider::Usage>,
}

impl From<std::io::Error> for HarnessError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}
