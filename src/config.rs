//! Agent/provider/limit/grant configuration (TOML). Endpoints and credentials
//! come from the config file or environment, never from source.

use crate::error::HarnessError;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub const KNOWN_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "list_dir",
    "edit_file",
    crate::workspace_edit::TOOL,
    "search_files",
    crate::tools::searxng::NAME,
    crate::tools::READ_BATCH,
    "run_command",
    "session_search",
    "session_read",
    crate::background::QUESTION_TOOL,
    crate::tools::local_memory::NAME,
    "delegate",
    "delegate_group",
    "child_start",
    "child_status",
    "child_wait",
    "child_cancel",
    "job_start",
    "job_status",
    "job_wait",
    "job_cancel",
    "task_list",
    crate::a2a::SEND_TOOL,
    crate::a2a::GET_TOOL,
    crate::a2a::WAIT_TOOL,
];

/// Agent-facing background command job tools (`[commands.jobs]`). They are
/// granted together or not at all.
pub const JOB_TOOLS: [&str; 4] = ["job_start", "job_status", "job_wait", "job_cancel"];
pub(crate) const MAX_INSTRUCTION_FILE: u64 = 64 * 1024;

pub use crate::tools::local_memory::Config as MemoryConfig;
pub use crate::tools::searxng::Config as SearxngConfig;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub agent: AgentConfig,
    #[serde(default)]
    pub provider: ProviderConfig,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub grants: Grants,
    /// MCP servers this agent may use (the harness is an MCP CLIENT only).
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    #[serde(default)]
    plugins: Vec<crate::plugins::Pin>,
    #[serde(default)]
    pub acp: AcpConfig,
    #[serde(default)]
    pub skills: SkillsConfig,
    /// A2A server (declared subset). Absent or `enabled = false` = no listener
    /// can be started; even when enabled it only runs under `a2a serve`.
    #[serde(default)]
    pub a2a: A2aConfig,
    /// Named operator-pinned peers for CLI readback and separately granted sends.
    #[serde(default)]
    pub a2a_peers: std::collections::BTreeMap<String, A2aPeerConfig>,
    /// Optional purpose hints for selecting an already configured A2A peer.
    /// Hints are not grants or a dispatcher and never select an endpoint.
    #[serde(default)]
    pub a2a_preferences: std::collections::BTreeMap<String, String>,
    /// Reviewed v1 Agent files used only as a2a_send peer-description hints.
    #[serde(default)]
    pub(crate) a2a_role_definitions: std::collections::BTreeMap<String, AgentDefinitionConfig>,
    /// Subprocess execution for the `run_command` tool. Only consulted when
    /// `run_command` is in `grants.tools`; then it is REQUIRED.
    #[serde(default)]
    pub commands: Option<CommandsConfig>,
    /// Explicit local recall only. No memory writer is supported.
    #[serde(default)]
    pub memory: Option<MemoryConfig>,
    #[serde(default)]
    pub searxng: Option<SearxngConfig>,
    /// Opt-in kernel identity isolation for the foreground command path.
    #[serde(default)]
    pub trusted_launch: Option<crate::trusted_launch::TrustedLaunch>,
    /// Operator-configured lifecycle hooks. Absent or disabled = the engine
    /// behaves exactly as before hooks existed.
    #[serde(default)]
    pub hooks: HooksConfig,
    /// Optional authoritative goal check; does not grant tools.
    #[serde(default)]
    pub goal: Option<crate::goal::GoalConfig>,
    #[serde(default)]
    pub observation: ObservationConfig,
    /// Operator-admitted single native child; absent means unavailable.
    #[serde(default)]
    pub delegation: Option<crate::engine::delegation::DelegationConfig>,
}

/// Optional observational journal metadata. Never grants tools or answers an approval.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationConfig {
    #[serde(default)]
    pub approval_waits: bool,
}

/// Operator-configured lifecycle hooks. No external code is loaded or run.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct HooksConfig {
    #[serde(default)]
    pub before_stop: Option<BeforeStopConfig>,
    #[serde(default)]
    pub before_tool: BeforeToolConfig,
    /// Enables the explicit offline approval evaluator, never the run loop.
    #[serde(default)]
    pub approval_shadow: Option<crate::approval_shadow::ShadowConfig>,
}

/// Approval floors keyed by the harness's tool effect classification. Omission
/// leaves the existing mode alone; this hook can never grant or approve a tool.
#[derive(Debug, Clone, Copy, Default, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct BeforeToolConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only: Option<ApprovalFloor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mutating: Option<ApprovalFloor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown: Option<ApprovalFloor>,
}

#[derive(Debug, Clone, Copy, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalFloor {
    Ask,
    Deny,
}

impl BeforeToolConfig {
    pub fn is_configured(&self) -> bool {
        self.read_only.is_some() || self.mutating.is_some() || self.unknown.is_some()
    }

    pub(crate) fn identity(self) -> Option<String> {
        if !self.is_configured() {
            return None;
        }
        // This closed, versioned schema serializes in field order irrespective
        // of TOML key order. Use an existing grants pin, not a new record kind.
        let bytes = serde_json::to_vec(&self).expect("serializing before_tool settings");
        Some(format!(
            "before_tool:v1:{}",
            crate::instructions::sha256_hex(&bytes)
        ))
    }
}

/// Prompt-based `before_stop` completion check. The hook runs only when the
/// working agent proposes a nonblank answer without tool calls. The checker
/// uses the same provider, model and endpoint as the agent, has no tools by
/// default and cannot change grants, providers or limits. All counts and the
/// timeout are cumulative within one run and never reset.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeforeStopConfig {
    /// Explicit opt-in: a table with `enabled = false` (the default) does nothing.
    #[serde(default)]
    pub enabled: bool,
    /// Require complete to cite a successful tool result from THIS check.
    /// Default false keeps investigation optional; requires enabled, granted tools.
    #[serde(default)]
    pub require_checker_evidence: bool,
    /// The operator's completion policy, given to the checker as policy.
    pub prompt: String,
    /// Checker invocations allowed per run.
    #[serde(default = "d_max_checks")]
    pub max_checks: u32,
    /// Continuations (checker said "continue") allowed per run.
    #[serde(default = "d_max_continuations")]
    pub max_continuations: u32,
    /// A proposed stop with no new tool attempt since the previous check counts
    /// as no progress; the run stops (`limit_exceeded`) when this many occur
    /// in a row, without consulting the checker again.
    #[serde(default = "d_max_no_progress")]
    pub max_no_progress: u32,
    /// Seconds one checker call may take (also bounded by the run deadline).
    #[serde(default = "d_check_timeout")]
    pub check_timeout_secs: u64,
    /// Bytes of evidence (task, transcript, tool results) given to the checker.
    #[serde(default = "d_max_evidence")]
    pub max_evidence_bytes: usize,
    /// OPT-IN checker investigation: names of built-in file read tools or run_command
    /// (`read_file`, `list_dir`, `search_files`) the checker may call, over
    /// the SAME workspace and under the SAME policy as the agent. Must be a
    /// subset of `grants.tools`; anything else (write, shell, MCP, skills) is
    /// refused at config load. run_command additionally requires command_allow.
    /// Empty (default) = the checker has no tools.
    #[serde(default)]
    pub tools: Vec<String>,
    /// Explicit subset of the original [commands].allow argv prefixes.
    /// No command authority is inherited merely by opting in to run_command.
    #[serde(default)]
    pub command_allow: Vec<Vec<String>>,
    /// Checker tool calls allowed in ONE check (they also consume the run's
    /// cumulative `max_tool_calls`, `max_turns` and deadline).
    #[serde(default = "d_max_check_tool_calls")]
    pub max_check_tool_calls: u32,
}

/// Built-in tools a checker may be explicitly granted.
pub const CHECKER_TOOLS: [&str; 4] = ["read_file", "list_dir", "search_files", "run_command"];

fn d_max_check_tool_calls() -> u32 {
    8
}

fn d_max_checks() -> u32 {
    4
}
fn d_max_continuations() -> u32 {
    3
}
fn d_max_no_progress() -> u32 {
    2
}
fn d_check_timeout() -> u64 {
    120
}
fn d_max_evidence() -> usize {
    48 * 1024
}

impl BeforeStopConfig {
    pub fn validate(&self) -> Result<(), HarnessError> {
        let bad = |m: &str| Err(HarnessError::Config(format!("hooks.before_stop: {m}")));
        if self.require_checker_evidence && (!self.enabled || self.tools.is_empty()) {
            return bad("require_checker_evidence requires enabled = true and non-empty granted checker tools");
        }
        if self.prompt.trim().is_empty() {
            return bad("prompt must not be empty");
        }
        if self.prompt.len() > 16 * 1024 {
            return bad("prompt is limited to 16384 bytes");
        }
        if !(1..=16).contains(&self.max_checks) {
            return bad("max_checks must be 1..=16");
        }
        if self.max_continuations > 16 {
            return bad("max_continuations must be 0..=16");
        }
        if !(1..=16).contains(&self.max_no_progress) {
            return bad("max_no_progress must be 1..=16");
        }
        if !(1..=3600).contains(&self.check_timeout_secs) {
            return bad("check_timeout_secs must be 1..=3600");
        }
        if !(1024..=1 << 20).contains(&self.max_evidence_bytes) {
            return bad("max_evidence_bytes must be 1024..=1048576");
        }
        if !(1..=64).contains(&self.max_check_tool_calls) {
            return bad("max_check_tool_calls must be 1..=64");
        }
        let mut seen = std::collections::BTreeSet::new();
        for t in &self.tools {
            if !CHECKER_TOOLS.contains(&t.as_str()) {
                return bad(&format!(
                    "tool `{t}` is not allowed for the checker: only {} are supported (no write, shell, MCP or skill tools)",
                    CHECKER_TOOLS.join(", ")
                ));
            }
            if !seen.insert(t) {
                return bad(&format!("tool `{t}` is listed twice"));
            }
        }
        let command_tool = self.tools.iter().any(|t| t == "run_command");
        if command_tool == self.command_allow.is_empty() {
            return bad("run_command requires an explicit non-empty command_allow subset, and command_allow requires run_command");
        }
        let mut seen = std::collections::BTreeSet::new();
        for argv in &self.command_allow {
            if argv.is_empty() || argv.iter().any(|a| a.is_empty() || a.contains('\0')) {
                return bad("command_allow entries must be non-empty argv prefixes");
            }
            if !seen.insert(argv) {
                return bad("command_allow contains a duplicate prefix");
            }
        }
        Ok(())
    }

    /// The checker's tools must already be granted to the agent: the hook can
    /// narrow, never widen, access.
    pub fn validate_against(
        &self,
        grants: &Grants,
        commands: Option<&CommandsConfig>,
    ) -> Result<(), HarnessError> {
        for t in &self.tools {
            if !grants.tools.iter().any(|g| g == t) {
                return Err(HarnessError::Config(format!(
                    "hooks.before_stop: checker tool `{t}` is not in grants.tools; the hook cannot widen the agent's grants"
                )));
            }
        }
        for argv in &self.command_allow {
            if !commands.is_some_and(|c| c.allow.contains(argv)) {
                return Err(HarnessError::Config(
                    "hooks.before_stop: command_allow must select exact entries from [commands].allow; the hook cannot widen command grants".into(),
                ));
            }
        }
        Ok(())
    }

    /// Stable identity of the hook configuration (prompt and limits), recorded
    /// with every check. Contains no secrets.
    pub fn identity(&self) -> String {
        let mut id = format!(
            "before_stop/v1|prompt_sha256={}|max_checks={}|max_continuations={}|max_no_progress={}|check_timeout_secs={}|max_evidence_bytes={}",
            crate::instructions::sha256_hex(self.prompt.as_bytes()),
            self.max_checks,
            self.max_continuations,
            self.max_no_progress,
            self.check_timeout_secs,
            self.max_evidence_bytes
        );
        // Tool-less hooks keep the original identity byte-for-byte.
        if !self.tools.is_empty() {
            let mut t = self.tools.clone();
            t.sort();
            id.push_str(&format!(
                "|checker_tools={}|max_check_tool_calls={}",
                t.join(","),
                self.max_check_tool_calls
            ));
        }
        if !self.command_allow.is_empty() {
            let mut commands = self.command_allow.clone();
            commands.sort();
            id.push_str(&format!(
                "|checker_commands={}",
                serde_json::to_string(&commands).unwrap()
            ));
        }
        if self.require_checker_evidence {
            id.push_str("|require_checker_evidence=true");
        }
        crate::instructions::sha256_hex(id.as_bytes())
    }
}

/// How `run_command` subprocesses are confined. There is NO default: the
/// operator must choose, so that an unconfined command is never implied.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    /// Kernel-enforced (Linux Landlock): writes only beneath the workspace and
    /// `writable`; TCP denied unless `network = true`. Refused (fail closed)
    /// where the kernel lacks Landlock ABI >= 4. Reads are NOT confined.
    Landlock,
    /// Trusted and UNCONFINED: the command runs with the operator's full OS
    /// privileges. The workspace is only its working directory.
    None,
}

impl SandboxMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Landlock => "landlock",
            Self::None => "none",
        }
    }
}

/// `[commands]`: what `run_command` may execute and how.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandsConfig {
    /// REQUIRED: `"landlock"` or `"none"` (see [`SandboxMode`]).
    pub sandbox: Option<SandboxMode>,
    /// Allowed argv PREFIXES, element by element (no shell is involved; e.g.
    /// `[["cargo", "test"], ["cargo", "fmt"]]`). Allowing an interpreter or a
    /// build tool allows whatever code it runs: the sandbox mode, not this
    /// list, is the boundary.
    #[serde(default)]
    pub allow: Vec<Vec<String>>,
    /// Default and maximum seconds per command; the process group is killed
    /// when it expires.
    #[serde(default = "default_cmd_timeout")]
    pub timeout_secs: u64,
    /// Bytes of output kept per stream (head and tail; the middle is omitted).
    #[serde(default = "default_cmd_output")]
    pub max_output_bytes: usize,
    /// Names of harness environment variables copied to the command. The
    /// command otherwise gets an EMPTY environment (no provider credential).
    #[serde(default)]
    pub env_pass: Vec<String>,
    /// Literal non-secret variables for the command.
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// `landlock` only: extra directories (absolute, or relative to the config
    /// file) where the command may write, e.g. a build-cache or temp dir.
    #[serde(default)]
    pub writable: Vec<PathBuf>,
    /// `landlock` only: allow TCP connect/bind (default false = denied).
    #[serde(default)]
    pub network: bool,
    /// OPT-IN background command jobs for the same argv/sandbox/env/cwd
    /// policy. Absent or `enabled = false` = no job tool exists.
    #[serde(default)]
    pub jobs: Option<JobsConfig>,
}

/// `[commands.jobs]`: bounded, run-owned background command jobs. Every job
/// runs through the SAME `[commands]` validation, sandbox, environment and
/// working-directory rules as `run_command`; this table only narrows which
/// argv prefixes may run in the background and bounds count, time and output.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct JobsConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Exact entries of `[commands].allow` admitted as background jobs (no
    /// widening: each must already be an allowed prefix).
    pub allow: Vec<Vec<String>>,
    /// Default and maximum seconds per job (1..=3600); then SIGTERM, a short
    /// grace, SIGKILL of the job's process group.
    #[serde(default = "default_job_timeout")]
    pub timeout_secs: u64,
    /// Jobs a single run may start (1..=8). Never refunded.
    #[serde(default = "default_job_starts")]
    pub max_starts: u32,
    /// Jobs running at the same time in one run (1..=4).
    #[serde(default = "default_job_active")]
    pub max_active: u32,
    /// Bytes kept per stream in the result (head and tail; 256..=1 MiB).
    #[serde(default = "default_job_output")]
    pub max_output_bytes: usize,
    /// Most recent bytes per stream shown by `job_status` (0..=16384).
    #[serde(default = "default_job_tail")]
    pub status_tail_bytes: usize,
    /// Longest single `job_wait` (1..=300 seconds; also capped by the run deadline).
    #[serde(default = "default_job_wait")]
    pub max_wait_secs: u64,
}

fn default_job_timeout() -> u64 {
    600
}
fn default_job_starts() -> u32 {
    2
}
fn default_job_active() -> u32 {
    1
}
fn default_job_output() -> usize {
    16 * 1024
}
fn default_job_tail() -> usize {
    2048
}
fn default_job_wait() -> u64 {
    30
}

impl JobsConfig {
    fn validate(&self, commands: &CommandsConfig) -> Result<(), HarnessError> {
        let bad = |m: &str| HarnessError::Config(format!("[commands.jobs] {m}"));
        if self.allow.is_empty() {
            return Err(bad(
                "`allow` must list at least one entry of [commands].allow",
            ));
        }
        if self.allow.iter().any(|a| !commands.allow.contains(a)) {
            return Err(bad(
                "`allow` must select exact entries from [commands].allow; jobs cannot widen command grants",
            ));
        }
        if !(1..=3600).contains(&self.timeout_secs)
            || !(1..=8).contains(&self.max_starts)
            || !(1..=4).contains(&self.max_active)
            || self.max_active > self.max_starts
            || !(256..=1024 * 1024).contains(&self.max_output_bytes)
            || self.status_tail_bytes > 16384
            || !(1..=300).contains(&self.max_wait_secs)
        {
            return Err(bad("limits out of range: timeout_secs 1..=3600, max_starts 1..=8, max_active 1..=4 (<= max_starts), max_output_bytes 256..=1048576, status_tail_bytes 0..=16384, max_wait_secs 1..=300"));
        }
        Ok(())
    }

    /// Pin `command_jobs@<sha256/16>` over the whole table (sessions refuse a
    /// silent change of what may run in the background).
    pub fn identity(&self) -> String {
        use sha2::{Digest, Sha256};
        let h = Sha256::digest(serde_json::to_vec(self).expect("serializable").as_slice());
        let hex: String = h.iter().map(|b| format!("{b:02x}")).collect();
        format!("command_jobs@{}", &hex[..16])
    }
}

fn default_cmd_timeout() -> u64 {
    120
}

fn default_cmd_output() -> usize {
    16 * 1024
}

impl CommandsConfig {
    pub fn mode(&self) -> SandboxMode {
        self.sandbox.unwrap_or(SandboxMode::Landlock)
    }

    fn validate(&self) -> Result<(), HarnessError> {
        let bad = |m: &str| HarnessError::Config(format!("[commands] {m}"));
        if self.sandbox.is_none() {
            return Err(bad(
                "requires `sandbox = \"landlock\"` (kernel-enforced write/TCP boundary) or `sandbox = \"none\"` (trusted, UNCONFINED); there is no default",
            ));
        }
        if self.allow.is_empty() {
            return Err(bad("`allow` must list at least one argv prefix"));
        }
        for a in &self.allow {
            if a.is_empty() || a.iter().any(|x| x.is_empty() || x.contains('\0')) {
                return Err(bad(
                    "`allow` entries must be non-empty argv prefixes of non-empty strings",
                ));
            }
        }
        if self.timeout_secs == 0 || self.max_output_bytes == 0 {
            return Err(bad("timeout_secs and max_output_bytes must be non-zero"));
        }
        for k in self.env.keys().chain(self.env_pass.iter()) {
            if k.is_empty() || k.contains('=') || k.contains('\0') {
                return Err(bad(&format!("invalid environment variable name `{k}`")));
            }
        }
        if self.mode() == SandboxMode::None && (!self.writable.is_empty() || self.network) {
            return Err(bad(
                "`writable`/`network` only apply to sandbox = \"landlock\"; with \"none\" nothing is confined",
            ));
        }
        if let Some(j) = &self.jobs {
            j.validate(self)?;
        }
        Ok(())
    }

    /// Session pin: `run_command:<mode>@<sha256/64>` over everything that
    /// decides what may run and how (env literal VALUES included, like MCP
    /// server identities: supply secrets via `env_pass`, never `env`).
    pub fn identity(&self) -> String {
        use sha2::{Digest, Sha256};
        let canon = serde_json::json!({
            "sandbox": self.mode().as_str(), "allow": self.allow,
            "timeout_secs": self.timeout_secs, "env_pass": self.env_pass, "env": self.env,
            "writable": self.writable, "network": self.network,
        });
        let h = Sha256::digest(canon.to_string().as_bytes());
        let hex: String = h.iter().map(|b| format!("{b:02x}")).collect();
        format!("run_command:{}@{}", self.mode().as_str(), &hex[..16])
    }
}

/// A2A server surface switches and limits (see `docs/PROTOCOLS.md`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct A2aConfig {
    /// The listener may only be started when this is `true` (default `false`).
    pub enabled: bool,
    /// Cleartext listeners must bind to loopback.
    pub bind: String,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// Host advertised by the HTTPS agent card and required in Host.
    pub public_host: Option<String>,
    /// NAME of the environment variable that holds the bearer token. The token
    /// itself is never read from, or written to, the config. Required.
    pub token_env: Option<String>,
    /// Card description (default: a generic sentence).
    pub description: Option<String>,
    pub max_body_bytes: usize,
    /// Bytes of message text accepted in one request.
    pub max_message_bytes: usize,
    pub max_concurrent_tasks: usize,
    /// Newest tasks the in-memory task index keeps (older ones stay in the
    /// journal but are no longer addressable over A2A).
    pub max_tasks_retained: usize,
    /// A2A contexts (sessions this server created) that may exist. A message
    /// that would start one more is refused with `RESOURCE_EXHAUSTED`; existing
    /// contexts keep working. Nothing is ever deleted by the server: the
    /// operator removes old sessions (and their `a2a-contexts` markers).
    pub max_contexts: usize,
    /// Open SSE streams at once.
    pub max_streams: usize,
    /// Seconds a request may take to arrive, and a blocking `SendMessage` may
    /// wait for a terminal result before signaling a blocking wait timeout.
    pub request_timeout_secs: u64,
    /// Dedicated Workboard listener: every inbound task must bind a project issue.
    pub workboard: Option<A2aWorkboardConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct A2aWorkboardConfig {
    pub server: String,
    pub project: String,
    pub require_approval: bool,
}

impl Default for A2aConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: "127.0.0.1:8470".into(),
            tls_cert: None,
            tls_key: None,
            public_host: None,
            token_env: None,
            description: None,
            max_body_bytes: 1 << 20,
            max_message_bytes: 256 * 1024,
            max_concurrent_tasks: 4,
            max_tasks_retained: 256,
            max_contexts: 1000,
            max_streams: 8,
            request_timeout_secs: 120,
            workboard: None,
        }
    }
}

impl A2aConfig {
    /// Check the transport before binding, including for programmatic callers.
    pub fn bind_addr(&self) -> Result<std::net::SocketAddr, HarnessError> {
        let a: std::net::SocketAddr = self.bind.parse().map_err(|e| {
            HarnessError::Config(format!("a2a.bind `{}` is not host:port ({e})", self.bind))
        })?;
        if self.tls_cert.is_some() != self.tls_key.is_some() {
            return Err(HarnessError::Config(
                "a2a.tls_cert and a2a.tls_key must be set together".into(),
            ));
        }
        if self.tls_cert.is_none() && !a.ip().is_loopback() {
            return Err(HarnessError::A2aBindRefused(self.bind.clone()));
        }
        if let Some(host) = &self.public_host {
            let valid = reqwest::Url::parse(&format!("https://{host}/"))
                .ok()
                .is_some_and(|url| {
                    url.host_str()
                        .is_some_and(|name| name.eq_ignore_ascii_case(host))
                });
            if !valid || self.tls_cert.is_none() {
                return Err(HarnessError::Config(
                    "a2a.public_host requires TLS and a hostname or IP without a port".into(),
                ));
            }
        } else if a.ip().is_unspecified() {
            return Err(HarnessError::Config(
                "a2a.public_host is required for a wildcard bind".into(),
            ));
        }
        Ok(a)
    }

    fn validate(&self) -> Result<(), HarnessError> {
        if !self.enabled {
            return Ok(());
        }
        self.bind_addr()?;
        match self.token_env.as_deref() {
            Some(v) if !v.is_empty() && !v.contains('=') && !v.contains('\0') => {}
            _ => {
                return Err(HarnessError::Config(
                    "a2a.token_env (the NAME of an environment variable holding the bearer token) is required when a2a.enabled".into(),
                ))
            }
        }
        if self.max_body_bytes == 0
            || self.max_message_bytes == 0
            || self.max_concurrent_tasks == 0
            || self.max_tasks_retained == 0
            || self.max_contexts == 0
            || self.max_streams == 0
            || self.request_timeout_secs == 0
        {
            return Err(HarnessError::Config("a2a limits must be non-zero".into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct A2aPeerConfig {
    // Omit absent fields so existing peer identities and receipt pins stay stable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) address: Option<std::net::SocketAddr>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ca_pem: Option<String>,
    pub(crate) token_env: String,
}

pub(crate) fn valid_a2a_alias(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

impl A2aPeerConfig {
    /// Describe the configured transport without exposing addresses or credentials.
    pub fn transport(&self) -> &'static str {
        if self.url.is_some() {
            "HTTPS"
        } else {
            "loopback HTTP"
        }
    }

    pub(crate) fn validate(&self) -> Result<(), HarnessError> {
        match (&self.address, &self.url) {
            (Some(address), None) if self.ca_pem.is_none() && address.ip().is_loopback()
                && address.port() != 0 && !matches!(address, std::net::SocketAddr::V6(v) if v.scope_id() != 0) => {}
            (None, Some(url)) => {
                let endpoint = reqwest::Url::parse(url)
                    .map_err(|_| HarnessError::Config("invalid A2A peer URL".into()))?;
                if endpoint.scheme() != "https"
                    || endpoint.host().is_none()
                    || !endpoint.username().is_empty()
                    || endpoint.password().is_some()
                    || endpoint.port() == Some(0)
                    || endpoint.path() != "/a2a"
                    || endpoint.query().is_some()
                    || endpoint.fragment().is_some()
                    || url.contains(['@', '\\'])
                    || url.chars().any(|c| c.is_whitespace() || c.is_control())
                {
                    return Err(HarnessError::Config("A2A peer URL must be https://HOST[:PORT]/a2a without credentials, query or fragment".into()));
                }
                self.roots()?;
            }
            _ => return Err(HarnessError::Config(
                "a2a_peers requires either a literal loopback address with a nonzero port or an HTTPS url".into(),
            )),
        }
        let mut env = self.token_env.bytes();
        if self.token_env.len() > 128
            || !env
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            || !env.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(HarnessError::Config(
                "a2a_peers token_env must be an environment variable name".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn roots(&self) -> Result<Option<Vec<reqwest::Certificate>>, HarnessError> {
        self.ca_pem
            .as_ref()
            .map(|pem| {
                (pem.len() <= 256 * 1024)
                    .then(|| reqwest::Certificate::from_pem_bundle(pem.as_bytes()).ok())
                    .flatten()
                    .filter(|roots| !roots.is_empty())
                    .ok_or_else(|| {
                        HarnessError::Config(
                            "a2a_peers.ca_pem requires a PEM CA certificate bundle up to 256 KiB"
                                .into(),
                        )
                    })
            })
            .transpose()
    }

    pub(crate) fn identity(&self, name: &str) -> String {
        let bytes = serde_json::to_vec(self).expect("serializable A2A peer");
        format!(
            "a2a_peer:{name}@{}",
            crate::instructions::sha256_hex(&bytes)
        )
    }
}

/// A string inherits the agent's format. A table always selects exactly one.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(untagged, deny_unknown_fields)]
pub enum SkillRoot {
    Path(PathBuf),
    Library {
        path: PathBuf,
        format: crate::skills::SkillFormat,
    },
}

impl AsRef<Path> for SkillRoot {
    fn as_ref(&self) -> &Path {
        match self {
            Self::Path(path) | Self::Library { path, .. } => path,
        }
    }
}

/// Agent Skills. Skills are untrusted procedural context and grant nothing.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillsConfig {
    /// Explicit operator opt-in. No subprocess or registry access by default.
    #[serde(default)]
    pub sync: Option<crate::skill_sync::Settings>,
    /// Explicit skill roots for THIS agent (relative to the config file's
    /// directory). Native formats also support bounded category directories.
    #[serde(default)]
    pub roots: Vec<SkillRoot>,
    #[serde(default)]
    pub format: crate::skills::SkillFormat,
    /// Operator declarations for native offer-time requirements. Only
    /// names are needed. Imported metadata never resolves credentials.
    #[serde(default)]
    pub available: crate::skills::Availability,
    /// Approval mode of the harness-provided `skill_activate` / `skill_read`
    /// tools: `allow` (default), `ask`, or `deny` (skills disabled entirely:
    /// roots are not even scanned, nothing is offered and NO skill pins are
    /// recorded; enabling skills later on a resumed session is a grants change).
    #[serde(default = "allow_mode")]
    pub approval: crate::policy::ApprovalMode,
}

fn allow_mode() -> crate::policy::ApprovalMode {
    crate::policy::ApprovalMode::Allow
}

impl SkillsConfig {
    /// Preserve exactly the same order for path checks, discovery and reporting.
    pub(crate) fn paths(&self, config_dir: &Path) -> Vec<PathBuf> {
        self.roots
            .iter()
            .map(|root| config_dir.join(root))
            .collect()
    }

    pub fn root_formats(&self) -> Vec<crate::skills::SkillFormat> {
        self.roots
            .iter()
            .map(|root| match root {
                SkillRoot::Path(_) => self.format,
                SkillRoot::Library { format, .. } => *format,
            })
            .collect()
    }
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            sync: None,
            roots: vec![],
            format: Default::default(),
            available: Default::default(),
            approval: allow_mode(),
        }
    }
}

/// ACP surface switches.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AcpConfig {
    /// Additional model IDs the ACP client may select on the configured provider.
    #[serde(default)]
    pub model_choices: Vec<String>,
    /// Trust a local stdio editor to choose a user-invocable skill for one prompt.
    #[serde(default)]
    pub local_skill_picker: bool,
    /// Start trusted stdio editor attachments in Plan until they explicitly select Build.
    #[serde(default)]
    pub planning_mode: bool,
    /// Whether an ACP client may supply MCP servers on `session/new` /
    /// `session/load`. Default `deny`: ACP v1 says agents MUST support stdio MCP
    /// servers, but accepting them lets the client make this process run
    /// arbitrary commands, so the operator must opt in.
    #[serde(default)]
    pub client_mcp_servers: ClientMcpMode,
    /// Allow the local ACP client to queue corrections for its own active turns.
    #[serde(default)]
    pub steering: bool,
    /// Allow a local stdio ACP client to answer explicitly granted operator questions.
    #[serde(default)]
    pub operator_questions: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClientMcpMode {
    #[default]
    Deny,
    Allow,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    Stdio,
    /// MCP Streamable HTTP (not the legacy HTTP+SSE transport).
    Http,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum McpSource {
    #[default]
    Operator,
    /// Supplied by an ACP client; every tool is forced to `ask`.
    AcpClient,
}

fn deny_mode() -> crate::policy::ApprovalMode {
    crate::policy::ApprovalMode::Deny
}

/// An operator-selected encrypted OAuth slot. This type contains paths and
/// names only; credential values are never TOML inputs.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpOAuthSlotConfig {
    pub home: PathBuf,
    pub pins: PathBuf,
    pub key_file: PathBuf,
    pub issuer_credential: PathBuf,
    pub slot: String,
    pub tool: String,
}

/// Explicit, bounded opt-in for the draft `io.modelcontextprotocol/files`
/// inline-upload extension. It intentionally admits no paths, filenames,
/// targets, or out-of-band transfer.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InlineFilesConfig {
    /// Must be true to expose the operator-only `mcp-upload` CLI route.
    #[serde(default)]
    pub enabled: bool,
    /// Local decoded-byte ceiling for the one stdin-provided inline file.
    pub max_inline_bytes: usize,
}

pub const MAX_INLINE_FILE_BYTES: usize = 1024 * 1024;

impl InlineFilesConfig {
    fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Err("inline_files.enabled must be true when the table is present".into());
        }
        if !(1..=MAX_INLINE_FILE_BYTES).contains(&self.max_inline_bytes) {
            return Err(format!(
                "inline_files.max_inline_bytes must be 1..={MAX_INLINE_FILE_BYTES}"
            ));
        }
        Ok(())
    }
}

/// One operator-configured (or ACP-client-supplied) MCP server.
///
/// A stdio server is an arbitrary subprocess run with the operator's OS
/// privileges. It is NOT sandboxed and workspace confinement does not apply to it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// `[a-z0-9-]{1,24}`; becomes the tool namespace `mcp__<name>__<tool>`.
    pub name: String,
    pub transport: McpTransport,
    // ---- stdio ----
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// Names of harness environment variables copied to the child. The child
    /// otherwise gets an EMPTY environment (no provider credential, no PATH).
    #[serde(default)]
    pub env_pass: Vec<String>,
    /// Literal non-secret variables for the child.
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Child working directory (relative to the config file); default: the
    /// agent workspace, else the config directory.
    pub cwd: Option<PathBuf>,
    // ---- streamable http ----
    pub url: Option<String>,
    /// Header to send (default `Authorization`); its VALUE is read from the
    /// environment variable named by `header_value_env`, never from config.
    pub header_name: Option<String>,
    pub header_value_env: Option<String>,
    /// PEM file of the CA certificate(s) to trust for this server's `https://`
    /// URL (relative to the config file). When set, ONLY these certificates are
    /// trusted for this server (the platform roots are not consulted). There is
    /// no option to accept invalid certificates.
    pub ca_file: Option<PathBuf>,
    pub oauth_slot: Option<McpOAuthSlotConfig>,
    /// Mode for server tools not listed in `tools`. Default `deny` (fail
    /// closed): such tools are not even shown to the model.
    #[serde(default = "deny_mode")]
    pub default_approval: crate::policy::ApprovalMode,
    /// Per server-tool-name mode (`allow` | `ask` | `deny`).
    #[serde(default)]
    pub tools: std::collections::BTreeMap<String, crate::policy::ApprovalMode>,
    /// Explicitly enable read-only Skills-over-MCP catalog discovery for this
    /// server. Default false preserves the legacy MCP tool-only surface.
    #[serde(default)]
    pub skills: bool,
    /// Revalidate the exposed tool against the live list immediately before dispatch.
    /// The startup catalog remains the maximum set offered to this model.
    #[serde(default)]
    pub refresh_before_call: bool,
    /// Offer schemas on demand. An explicit false opts into eager exposure.
    pub defer_tools: Option<bool>,
    /// Opt an operator-managed MCP server into foreground Tasks.
    /// Requires modern negotiation, and task state never persists.
    #[serde(default)]
    pub tasks: bool,
    /// Explicit operator-only draft inline upload route. The bytes come from
    /// the CLI's bounded stdin reader; this configuration never accepts paths.
    #[serde(default)]
    pub inline_files: Option<InlineFilesConfig>,
    #[serde(skip)]
    pub source: McpSource,
    /// Set by the harness (never from config) when `run_command` is granted:
    /// `ca_file` must then be a single-link regular file (QB1).
    #[serde(skip)]
    pub require_single_link: bool,
}

impl McpServerConfig {
    pub(crate) fn defers_tools(&self) -> bool {
        self.defer_tools.unwrap_or(true)
    }

    pub fn validate(&self) -> Result<(), HarnessError> {
        let bad = |m: String| HarnessError::mcp(&self.name, "mcp_invalid_config", m);
        let n = &self.name;
        if n.is_empty()
            || n.len() > 24
            || !n
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(bad("name must be 1-24 chars of [a-z0-9-]".into()));
        }
        if let Some(oauth) = &self.oauth_slot {
            use crate::policy::ApprovalMode;
            if self.source != McpSource::Operator
                || self.transport != McpTransport::Http
                || self.ca_file.is_none()
                || self.header_name.is_some()
                || self.header_value_env.is_some()
                || self.skills
                || self.tasks
                || self.inline_files.is_some()
                || self.default_approval != ApprovalMode::Deny
                || self.tools.len() != 1
                || !matches!(
                    self.tools.get(&oauth.tool),
                    Some(ApprovalMode::Ask | ApprovalMode::Allow)
                )
            {
                return Err(bad("OAuth slot requires operator HTTPS with a pinned CA and exactly one explicit tool grant; static auth, default grants, remote skills, inline files, and MCP tasks are excluded".into()));
            }
        }
        if self.tasks && self.source != McpSource::Operator {
            return Err(bad(
                "tasks requires an operator-configured MCP server".into()
            ));
        }
        match self.transport {
            McpTransport::Stdio => {
                if self.command.as_deref().is_none_or(|c| c.trim().is_empty()) {
                    return Err(bad("stdio transport requires `command`".into()));
                }
                if self.url.is_some()
                    || self.header_name.is_some()
                    || self.header_value_env.is_some()
                    || self.ca_file.is_some()
                {
                    return Err(bad(
                        "url/header_*/ca_file are only valid for transport = \"http\"".into(),
                    ));
                }
            }
            McpTransport::Http => {
                let Some(u) = self.url.as_deref() else {
                    return Err(bad("http transport requires `url`".into()));
                };
                let parsed =
                    reqwest::Url::parse(u).map_err(|e| bad(format!("invalid url: {e}")))?;
                if !matches!(parsed.scheme(), "http" | "https") {
                    return Err(bad("url scheme must be http or https".into()));
                }
                if !parsed.username().is_empty() || parsed.password().is_some() {
                    return Err(bad(
                        "credentials in the url are refused; use header_value_env".into(),
                    ));
                }
                // Plain http:// is allowed only to a loopback host. Anything else
                // would send tool arguments/results (and any credential header)
                // in cleartext and let an on-path attacker inject tool output.
                // Fail closed: there is no override flag in this milestone.
                if parsed.scheme() == "http" && !host_is_loopback(&parsed) {
                    let what = if self.header_value_env.is_some() {
                        "a credential header would be sent in cleartext"
                    } else {
                        "traffic (tool arguments and results) would be cleartext and unauthenticated"
                    };
                    return Err(HarnessError::mcp(
                        &self.name,
                        "mcp_insecure_url",
                        format!(
                            "plain http:// to a non-loopback host is refused ({what}); use https:// or a loopback address"
                        ),
                    ));
                }
                if self.ca_file.is_some() && parsed.scheme() != "https" {
                    return Err(bad("ca_file is only meaningful for an https:// url".into()));
                }
                if self.command.is_some()
                    || !self.args.is_empty()
                    || !self.env.is_empty()
                    || !self.env_pass.is_empty()
                    || self.cwd.is_some()
                {
                    return Err(bad(
                        "command/args/env/cwd are only valid for transport = \"stdio\"".into(),
                    ));
                }
                if self.header_name.is_some() && self.header_value_env.is_none() {
                    return Err(bad("header_name requires header_value_env".into()));
                }
            }
        }
        if let Some(files) = &self.inline_files {
            if self.source != McpSource::Operator {
                return Err(bad(
                    "inline_files is only available to operator-configured MCP servers".into(),
                ));
            }
            if self.transport != McpTransport::Stdio {
                return Err(bad(
                    "inline_files is limited to operator-configured stdio MCP servers".into(),
                ));
            }
            files.validate().map_err(bad)?;
        }
        for k in self.env.keys().chain(self.env_pass.iter()) {
            if k.is_empty() || k.contains('=') || k.contains('\0') {
                return Err(bad(format!("invalid environment variable name `{k}`")));
            }
        }
        Ok(())
    }

    /// Stable identity of this server's configuration for session pinning:
    /// `mcp_server:<name>:<source>@<sha256>`. Covers everything that decides
    /// what runs and what is permitted, INCLUDING env literal values (they can
    /// change roots, endpoints or permissions). Header VALUES are never in
    /// config. Caveat (deferred to Milestone 6): the value is only inside a
    /// 64-bit truncated sha256, so a LOW-ENTROPY literal is offline-guessable by
    /// anyone who reads the journal; supply secrets via `env_pass` /
    /// `header_value_env`, never as `env` literals.
    pub fn identity(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut canon = serde_json::json!({
            "transport": match self.transport { McpTransport::Stdio => "stdio", McpTransport::Http => "http" },
            "command": self.command, "args": self.args, "env_pass": self.env_pass,
            "env": self.env, "cwd": self.cwd, "url": self.url,
            "header_name": self.header_name, "header_value_env": self.header_value_env,
            "default_approval": self.default_approval.as_str(),
            "tools": self.tools.iter().map(|(k, v)| (k.clone(), v.as_str())).collect::<std::collections::BTreeMap<_, _>>(),
        });
        // Omitted when false so existing tool-only configurations retain their
        // recorded grants identity; explicit remote-skill discovery is pinned.
        if self.skills {
            canon["skills"] = serde_json::json!(true);
        }
        if self.defer_tools == Some(true) {
            canon["defer_tools"] = serde_json::json!(true);
        }
        if self.refresh_before_call {
            canon["refresh_before_call"] = serde_json::json!(true);
        }
        if self.tasks {
            canon["tasks"] = serde_json::json!(true);
        }
        if let Some(files) = &self.inline_files {
            canon["inline_files"] = serde_json::json!({
                "enabled": files.enabled,
                "max_inline_bytes": files.max_inline_bytes,
            });
        }
        // Only present when set, so identities of existing sessions are unchanged.
        // The path (not the file's contents) is what is pinned.
        if let Some(ca) = &self.ca_file {
            canon["ca_file"] = serde_json::json!(ca);
        }
        if let Some(oauth) = &self.oauth_slot {
            canon["oauth_slot"] = serde_json::json!(oauth);
        }
        let h = Sha256::digest(canon.to_string().as_bytes());
        let hex: String = h.iter().map(|b| format!("{b:02x}")).collect();
        let src = match self.source {
            McpSource::Operator => "operator",
            McpSource::AcpClient => "acp_client",
        };
        format!("mcp_server:{}:{}@{}", self.name, src, &hex[..16])
    }
}

/// True for 127.0.0.0/8, `::1`, and the names `localhost` / `localhost.`.
/// A hostname that merely starts with `127.` or `localhost` is NOT loopback.
pub(crate) fn host_is_loopback(u: &reqwest::Url) -> bool {
    // `Url::parse` already lowercases the host and normalises IPv4 forms.
    let Some(h) = u.host_str() else { return false };
    if let Some(v6) = h.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        return v6
            .parse::<std::net::Ipv6Addr>()
            .is_ok_and(|a| a.is_loopback());
    }
    if let Ok(v4) = h.parse::<std::net::Ipv4Addr>() {
        return v4.is_loopback();
    }
    let d = h.to_ascii_lowercase();
    d == "localhost" || d == "localhost."
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(url: &str, cred: bool) -> Result<(), HarnessError> {
        let mut t = format!("name=\"x\"\ntransport=\"http\"\nurl=\"{url}\"\n");
        if cred {
            t.push_str("header_value_env=\"SOME_VAR\"\n");
        }
        toml::from_str::<McpServerConfig>(&t).unwrap().validate()
    }

    #[test]
    fn non_loopback_http_with_credential_is_refused() {
        let e = http("http://mcp.example.com/mcp", true).unwrap_err();
        assert_eq!(e.code(), "mcp_insecure_url", "{e}");
        assert!(e.to_string().contains("cleartext"), "{e}");
        assert!(http("http://192.0.2.7:8080/mcp", true).is_err());
    }

    #[test]
    fn non_loopback_http_without_credential_is_also_refused() {
        let e = http("http://mcp.example.com/mcp", false).unwrap_err();
        assert_eq!(e.code(), "mcp_insecure_url", "{e}");
    }

    #[test]
    fn loopback_http_and_any_https_are_accepted_with_credential() {
        for u in [
            "http://127.0.0.1:8000/mcp",
            "http://127.9.9.9/mcp",
            "http://[::1]:8000/mcp",
            "http://localhost:8000/mcp",
            "http://localhost./mcp",
            "HTTP://LOCALHOST/mcp",
            "https://mcp.example.com/mcp",
            "HTTPS://mcp.example.com/mcp",
        ] {
            http(u, true).unwrap_or_else(|e| panic!("{u}: {e}"));
        }
    }

    #[test]
    fn identity_binds_env_values_but_never_shows_them() {
        let mk = |v: &str| {
            toml::from_str::<McpServerConfig>(&format!(
                "name=\"x\"\ntransport=\"stdio\"\ncommand=\"/bin/true\"\n[env]\nROOT=\"{v}\"\n"
            ))
            .unwrap()
            .identity()
        };
        let a = mk("/srv/alpha-secret-ish");
        // continuity binding is deliberately kept: a changed env value (which can
        // move a server's root or endpoint) is a grants change
        assert_ne!(a, mk("/srv/beta"));
        assert_eq!(a, mk("/srv/alpha-secret-ish"));
        // the literal is not present in the recorded string
        assert!(!a.contains("alpha"), "{a}");
        assert!(a.starts_with("mcp_server:x:operator@"), "{a}");
    }

    #[test]
    fn remote_skills_default_does_not_change_legacy_server_identity() {
        use sha2::{Digest, Sha256};
        let config: McpServerConfig =
            toml::from_str("name=\"x\"\ntransport=\"stdio\"\ncommand=\"/bin/true\"\n").unwrap();
        assert!(!config.skills);
        let legacy = serde_json::json!({
            "transport": "stdio", "command": "/bin/true", "args": [],
            "env_pass": [], "env": {}, "cwd": null, "url": null,
            "header_name": null, "header_value_env": null,
            "default_approval": "deny", "tools": {},
        });
        let digest = Sha256::digest(legacy.to_string().as_bytes());
        let expected = format!(
            "mcp_server:x:operator@{}",
            &digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()[..16]
        );
        assert_eq!(config.identity(), expected);
    }

    #[test]
    fn host_parsing_edge_cases_fail_closed() {
        // userinfo is refused outright; the real host here is not loopback anyway
        assert!(http("http://127.0.0.1@evil.example/mcp", true).is_err());
        assert!(http(
            &["http:", "//loc", "alhos", "t:80@", "evil.", "examp", "le/mc", "p"].concat(),
            true
        )
        .is_err());
        // hostnames that merely start with loopback-looking text
        for u in [
            "http://127.example.com/mcp",
            "http://localhost.evil.example/mcp",
            "http://localhostx/mcp",
            "http://127.0.0.1.evil.example/mcp",
            "http://[2001:db8::1]/mcp",
            "http://[::ffff:192.0.2.1]/mcp",
        ] {
            let e = http(u, true).unwrap_err();
            assert_eq!(e.code(), "mcp_insecure_url", "{u}: {e}");
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub id: String,
    /// An explicitly trusted, read-only OpenClaw workspace or Hermes profile.
    #[serde(default)]
    pub context: Option<crate::instructions::AgentContext>,
    #[serde(default)]
    pub instructions: Option<String>,
    /// Paths relative to the config file's directory.
    #[serde(default)]
    pub instructions_files: Vec<PathBuf>,
    /// Opt-in pin for an AGENT.yaml or AGENT.md in teammates/<agent.id>.
    #[serde(default)]
    pub definition: Option<AgentDefinitionConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentDefinitionConfig {
    pub sha256: String,
    /// Required if both supported definitions exist for this role.
    pub format: Option<crate::markdown_definitions::AgentFormat>,
}

impl AgentDefinitionConfig {
    fn validate(&self, field: &str) -> Result<(), HarnessError> {
        if self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(HarnessError::Config(format!(
                "{field}.sha256 must be 64 lowercase ASCII hexadecimal characters"
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// "openai-compat" (default), "openai-responses", "anthropic-messages", or "gemini-generate-content".
    #[serde(default)]
    pub kind: Option<String>,
    pub base_url: Option<String>,
    pub base_url_env: Option<String>,
    pub model: Option<String>,
    /// Name of the env var holding a bearer token. Optional; if named it must be set.
    pub api_key_env: Option<String>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
    /// Extra JSON merged into every request body (e.g. server-specific knobs).
    pub extra_body: Option<toml::Table>,
    /// Operator-declared reasoning levels; omitted preserves the wire body.
    pub reasoning: Option<crate::reasoning::ReasoningPolicy>,
    /// Seconds allowed to establish a connection.
    pub connect_timeout_secs: Option<u64>,
    /// Maximal idle time, in seconds, waiting for provider headers or body data.
    /// The engine's run deadline also applies.
    pub read_timeout_secs: Option<u64>,
    /// Request SSE for the working model. Chat Completions emits text deltas.
    /// Responses releases its output after validating the completed event.
    /// Default false.
    pub stream: Option<bool>,
    /// Opt in to same-run, in-memory Responses encrypted tool continuation.
    pub responses_encrypted_replay: Option<bool>,
    /// Declare that the configured model accepts inline image content in user
    /// messages. Never probed: a wrong claim
    /// surfaces as the server's own error, with no retry and no fallback.
    /// Default false: attaching an image is then refused before anything is
    /// written or sent.
    pub vision: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderKind {
    ChatCompletions,
    Responses,
    Anthropic,
    Gemini,
}

impl ProviderKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "openai-compat",
            Self::Responses => "openai-responses",
            Self::Anthropic => "anthropic-messages",
            Self::Gemini => "gemini-generate-content",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    /// Maximum model turns per run; 0 disables only this limit.
    pub max_turns: u32,
    /// Allow one retry of an interrupted model stream per uncapped standalone run.
    pub retry_interrupted_stream: bool,
    pub max_tool_calls: u32,
    /// Permit an explicit exact-run cancellation request from the private local state owner.
    pub local_run_control: bool,
    pub max_model_response_bytes: usize,
    pub tool_output_max_bytes: usize,
    pub max_write_bytes: usize,
    pub deadline_secs: u64,
    /// Most sessions one ACP connection may hold (created or loaded). Extra
    /// `session/new` / `session/load` are refused with a protocol error.
    pub max_acp_sessions: usize,
    /// Seconds allowed to start an MCP server, handshake and list its tools.
    pub mcp_connect_timeout_secs: u64,
    /// Seconds one MCP `tools/call` may take before it is abandoned as an
    /// unknown-effect attempt.
    pub mcp_call_timeout_secs: u64,
    /// Maximum admitted tools per server. Admission considers the initial
    /// pages through the first page that brings the advertised count over it.
    pub mcp_max_tools_per_server: usize,
    /// Maximum pages in one MCP catalog scan, including guard verification.
    pub mcp_max_list_pages: usize,
    pub mcp_max_description_bytes: usize,
    pub mcp_max_schema_bytes: usize,
    /// Cap on the text the harness keeps from one MCP result (a truncation
    /// marker is appended). The frame itself is bounded by the transport.
    pub mcp_max_result_bytes: usize,
    /// Skills kept per agent (after validation); extras are skipped with a diagnostic.
    pub skills_max_skills: usize,
    /// Bytes of `SKILL.md` accepted.
    pub skills_max_skill_md_bytes: usize,
    /// Bytes returned from one `skill_read`. A larger file is cut and the
    /// result wrapper carries `truncated="true"` (no marker text is appended).
    pub skills_max_resource_bytes: usize,
    /// Total bytes of the name+description catalog put in the model context.
    pub skills_max_catalog_bytes: usize,
    /// Files in one skill package (a larger package is skipped).
    pub skills_max_package_files: usize,
    /// Directory depth inside one skill package (a deeper package is skipped).
    pub skills_max_package_depth: usize,
    /// Directory entries examined per skill root.
    pub skills_max_root_entries: usize,
    /// Upper bound (bytes of message content) for one model request. Above
    /// it the CONTENT of the oldest tool results (then of older messages) is
    /// replaced by a short marker in that request only; the journal keeps
    /// everything. The system prompt, the newest user message and the newest,
    /// not yet answered tool results are never elided; a working-agent
    /// request that still exceeds the bound is not sent (`limit_exceeded`,
    /// reason `max_context_bytes`). 0 = no bound (the default; opt in, e.g.
    /// 393216).
    pub max_context_bytes: usize,
    /// Opt-in automatic semantic compaction before a resumed run or after a
    /// completed tool round when the next request exceeds this many bytes of
    /// message content. Excludes A2A and delegated sessions. A failed coverage
    /// is not retried, and automatic attempts suspend after two consecutive
    /// failures. 0 = off (default).
    /// With `max_context_bytes` set it must be smaller, so compaction happens
    /// before the request is refused. See README, "Automatic compaction".
    pub auto_compact_bytes: usize,
    /// Ceiling for one tool-free checkpoint, including any reasoning tokens.
    /// A lower provider or shared-worker cap still applies.
    pub compaction_max_output_tokens: u32,
    /// Optional model-pinned context estimate for automatic checkpointing.
    pub model_context: Option<ModelContext>,
    /// Opt-in ceiling on provider-reported tokens (prompt + completion) for a
    /// whole SESSION, summed from its journal across every run, restart, the
    /// `before_stop` checker, compaction and delegation children. Checked
    /// before each model request: once the recorded total reaches it, the run
    /// ends `limit_exceeded` (`max_session_tokens`) and nothing more is sent.
    /// The request that crosses the line finishes (one-request overshoot,
    /// bounded by its output cap and context bound). A response that reports
    /// no usage makes the ceiling unverifiable and the next request is
    /// refused (`session_token_usage_unverifiable`). 0 = off (default).
    /// Tokens only; this is not a currency budget.
    pub max_session_tokens: u64,
    /// Largest attached image, in decoded bytes (the base64 form on the wire is a
    /// third larger and counts against `max_context_bytes`).
    pub max_image_bytes: usize,
    /// Most images attached to one user message.
    pub max_images_per_message: usize,
}

/// Operator-declared window for one exact configured model. Not provider telemetry.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelContext {
    pub model: String,
    pub window_tokens: usize,
    pub reserve_output_tokens: u32,
}

impl ModelContext {
    pub(crate) fn input_budget(&self, model: &str) -> Option<usize> {
        (self.model == model).then(|| {
            self.window_tokens
                .saturating_sub(self.reserve_output_tokens as usize)
        })
    }
}

impl Limits {
    pub(crate) fn turn_limit_reached(&self, turns: u32) -> bool {
        self.max_turns != 0 && turns >= self.max_turns
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_turns: 16,
            retry_interrupted_stream: false,
            max_tool_calls: 64,
            local_run_control: false,
            max_model_response_bytes: 1 << 20,
            tool_output_max_bytes: 32 * 1024,
            max_write_bytes: 1 << 20,
            deadline_secs: 300,
            max_acp_sessions: 16,
            mcp_connect_timeout_secs: 30,
            mcp_call_timeout_secs: 60,
            mcp_max_tools_per_server: 64,
            mcp_max_list_pages: 16,
            mcp_max_description_bytes: 2048,
            mcp_max_schema_bytes: 16 * 1024,
            mcp_max_result_bytes: 256 * 1024,
            skills_max_skills: 64,
            skills_max_skill_md_bytes: 64 * 1024,
            skills_max_resource_bytes: 64 * 1024,
            skills_max_catalog_bytes: 8 * 1024,
            skills_max_package_files: 256,
            skills_max_package_depth: 6,
            skills_max_root_entries: 256,
            // Off by default: the 549aa21 request/event behaviour is unchanged
            // unless the operator opts in (recommended: 393216).
            max_context_bytes: 0,
            auto_compact_bytes: 0,
            compaction_max_output_tokens: crate::journal::compaction::OUTPUT_TOKENS,
            model_context: None,
            max_session_tokens: 0,
            max_image_bytes: crate::image::DEFAULT_MAX_IMAGE_BYTES,
            max_images_per_message: crate::image::DEFAULT_MAX_IMAGES_PER_MESSAGE,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Grants {
    /// Directory the file tools are confined to (NOT an OS sandbox).
    pub workspace: Option<PathBuf>,
    #[serde(default)]
    pub tools: Vec<String>,
    /// Per-tool approval mode (`allow` | `ask` | `deny`). Unlisted granted
    /// tools default to `allow`. `ask` needs an approver (ACP client or the
    /// CLI `--approve-ask` flag); with none it is denied. `edit_files` always
    /// requires individual approval even if configured as `allow`.
    #[serde(default)]
    pub approval: std::collections::BTreeMap<String, crate::policy::ApprovalMode>,
}

#[derive(Debug, Clone)]
pub struct Loaded {
    pub config: Config,
    pub config_dir: PathBuf,
    /// Digest of the bytes parsed by this load, used to pin a supervised invocation.
    pub config_sha256: String,
    /// The config file as given (used to keep command write grants away from
    /// it; see `check_command_authority`).
    pub config_file: PathBuf,
    /// In-memory identity of the exact config bytes loaded from one descriptor.
    /// Never written to a journal, where its inputs could include credentials.
    pub source_sha256: String,
}

impl Config {
    pub fn load(path: &Path) -> Result<Loaded, HarnessError> {
        Self::load_inner(path, None)
    }

    pub fn load_for_home(path: &Path, home: &Path) -> Result<Loaded, HarnessError> {
        Self::load_inner(path, Some(home))
    }

    fn load_inner(path: &Path, home: Option<&Path>) -> Result<Loaded, HarnessError> {
        use std::io::Read;
        let cant = |e: std::io::Error| {
            HarnessError::Config(format!("cannot read {}: {e}", path.display()))
        };
        // One descriptor: what is checked is what is read.
        let mut f = std::fs::File::open(path).map_err(cant)?;
        let meta = f.metadata().map_err(cant)?;
        let mut text = String::new();
        f.read_to_string(&mut text).map_err(cant)?;
        let mut config: Config =
            toml::from_str(&text).map_err(|e| HarnessError::Config(e.to_string()))?;
        if config.grants_commands() || config.skills.sync.is_some() {
            require_single_link(&meta, &format!("the config file {}", path.display()))
                .map_err(HarnessError::Config)?;
        }
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        if !config.plugins.is_empty() {
            let home = home.ok_or_else(|| {
                HarnessError::Config("plugin configuration requires a harness home".into())
            })?;
            if config.plugins.len() > crate::plugins::MAX_PINS {
                return Err(HarnessError::Config(
                    "at most 16 MCP plugins can be selected".into(),
                ));
            }
            for pin in &config.plugins {
                config.mcp_servers.push(crate::plugins::resolve(home, pin)?);
            }
        }
        if config
            .mcp_servers
            .iter()
            .any(|mcp| mcp.oauth_slot.is_some())
        {
            if config.mcp_servers.len() != 1
                || config.grants.workspace.is_some()
                || !config.grants.tools.is_empty()
                || !config.skills.roots.is_empty()
                || config.trusted_launch.is_some()
                || config.a2a.enabled
                || !config.a2a_peers.is_empty()
                || config.delegation.is_some()
            {
                return Err(HarnessError::Config("OAuth session qualification requires one operator server and no workspace, local tools, skills or trusted launch".into()));
            }
        }
        config.validate()?;
        let loaded = Loaded {
            config,
            config_dir: dir,
            config_sha256: crate::instructions::sha256_hex(text.as_bytes()),
            config_file: path.to_path_buf(),
            source_sha256: crate::instructions::sha256_hex(text.as_bytes()),
        };
        if let Some(sync) = &loaded.config.skills.sync {
            sync.check_paths(&loaded)?;
        }
        Ok(loaded)
    }

    pub fn validate(&self) -> Result<(), HarnessError> {
        let id = &self.agent.id;
        if id.is_empty()
            || id.len() > 64
            || !id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        {
            return Err(HarnessError::Config(
                "agent.id must be 1-64 chars of [a-z0-9_-]".into(),
            ));
        }
        if let Some(definition) = &self.agent.definition {
            definition.validate("agent.definition")?;
        }
        self.provider.kind()?;
        if let Some(sync) = &self.skills.sync {
            sync.validate(self)?;
        }
        if let Some(context) = &self.agent.context {
            context.validate(self)?;
        }
        if self.skills.roots.iter().any(
            |root| matches!(root, SkillRoot::Library { path, .. } if path.as_os_str().is_empty()),
        ) {
            return Err(HarnessError::Config(
                "skills root path must not be empty".into(),
            ));
        }
        if let Some(goal) = &self.goal {
            goal.validate()?;
            if let Some(checkpoints) = goal.checkpoints() {
                if checkpoints.trigger_bytes < 4096
                    || (self.limits.max_context_bytes > 0
                        && checkpoints.trigger_bytes >= self.limits.max_context_bytes)
                    || !(1..=crate::journal::compaction::MAX_OUTPUT_TOKENS)
                        .contains(&checkpoints.max_output_tokens)
                {
                    return Err(HarnessError::Config(format!(
                        "[goal.checkpoints] needs trigger_bytes of at least 4096 and below max_context_bytes when set, and max_output_tokens of 1..={}",
                        crate::journal::compaction::MAX_OUTPUT_TOKENS
                    )));
                }
                if goal.workboard().is_some_and(|board| board.delegate_group)
                    || self.provider.responses_encrypted_replay == Some(true)
                {
                    return Err(HarnessError::Config(
                        "[goal.checkpoints] is incompatible with team goals and encrypted Responses replay".into(),
                    ));
                }
            }
            if matches!(goal, crate::goal::GoalConfig::LocalArtifact(_))
                && (self.grants.workspace.is_none()
                    || self.grants.tools.is_empty()
                    || self
                        .grants
                        .tools
                        .iter()
                        .any(|tool| !crate::goal::local_goal_file_tool(tool))
                    || !self.mcp_servers.is_empty()
                    || !self.plugins.is_empty()
                    || self.delegation.as_ref().is_some_and(|d| d.enabled))
            {
                return Err(HarnessError::Config(
                    "local [goal] requires only scoped file tools, with no MCP, plugins or delegation".into(),
                ));
            }

            if let Some(board) = goal.workboard().filter(|board| board.delegate_group) {
                crate::goal::team::validate(self, board)?;
            }
            if let Some(alias) = goal.independent_reviewer() {
                if !self.a2a_peers.contains_key(alias)
                    || !self.grants_a2a_send()
                    || !self.grants_a2a_get()
                {
                    return Err(HarnessError::Config("goal.independent_reviewer must name a configured A2A peer with a2a_send and a2a_get_task granted".into()));
                }
            }
            if self
                .hooks
                .before_stop
                .as_ref()
                .is_some_and(|hook| hook.enabled)
            {
                return Err(HarnessError::Config(
                    "[goal] and enabled [hooks.before_stop] cannot be used together".into(),
                ));
            }
        }
        if let Some(reasoning) = &self.provider.reasoning {
            reasoning.validate(&self.provider)?;
            if reasoning.mode == crate::reasoning::ReasoningMode::Adaptive
                && !self
                    .hooks
                    .before_stop
                    .as_ref()
                    .is_some_and(|hook| hook.enabled)
            {
                return Err(HarnessError::Config(
                    "provider.reasoning: adaptive mode requires enabled hooks.before_stop".into(),
                ));
            }
        }
        let mut seen = BTreeSet::new();
        for t in &self.grants.tools {
            if !KNOWN_TOOLS.contains(&t.as_str()) {
                return Err(HarnessError::Unsupported(format!(
                    "tool `{t}` (known: {KNOWN_TOOLS:?}); there is no shell tool (run_command executes allowlisted argv only)"
                )));
            }
            seen.insert(t);
        }
        for t in self.grants.approval.keys() {
            if !self.grants.tools.contains(t) {
                return Err(HarnessError::Config(format!(
                    "grants.approval names `{t}`, which is not in grants.tools"
                )));
            }
        }
        if let Some(search) = &self.searxng {
            search.url()?;
        } else if self
            .grants
            .tools
            .iter()
            .any(|t| t == crate::tools::searxng::NAME)
        {
            return Err(HarnessError::Config("web_search requires [searxng]".into()));
        }
        if let Some(memory) = &self.memory {
            memory.validate()?;
            crate::tools::local_memory::validate_recipient(&self.provider.resolve_base_url()?)?;
        }
        if self
            .grants
            .tools
            .iter()
            .any(|tool| tool == crate::tools::local_memory::NAME)
            && self.memory.is_none()
        {
            return Err(HarnessError::Config(
                "memory_recall grant requires [memory]".into(),
            ));
        }
        if !self.grants.tools.is_empty() {
            let ws = self.grants.workspace.as_ref().ok_or_else(|| {
                HarnessError::Config("grants.tools requires grants.workspace".into())
            })?;
            if !ws.is_dir() {
                return Err(HarnessError::Config(format!(
                    "grants.workspace {} is not an existing directory",
                    ws.display()
                )));
            }
        }
        if self.grants.tools.iter().any(|t| t == "run_command") {
            match &self.commands {
                None => {
                    return Err(HarnessError::Config(
                        "grants.tools includes run_command, which requires a [commands] table"
                            .into(),
                    ))
                }
                Some(c) => c.validate()?,
            }
        } else if let Some(c) = &self.commands {
            c.validate()?;
        }
        let jobs_granted = JOB_TOOLS
            .iter()
            .filter(|n| self.grants.tools.iter().any(|t| t == *n))
            .count();
        let jobs_enabled = self.jobs_config().is_some();
        if jobs_granted != 0 && (jobs_granted != JOB_TOOLS.len() || !jobs_enabled) {
            return Err(HarnessError::Config(
                "job_start/job_status/job_wait/job_cancel are granted together and require [commands] with [commands.jobs] enabled = true".into(),
            ));
        }
        let mut names = BTreeSet::new();
        for m in &self.mcp_servers {
            m.validate()?;
            if !names.insert(m.name.clone()) {
                return Err(HarnessError::mcp(
                    &m.name,
                    "mcp_invalid_config",
                    "duplicate mcp server name",
                ));
            }
        }
        let l = &self.limits;
        if l.mcp_connect_timeout_secs == 0
            || l.mcp_call_timeout_secs == 0
            || l.mcp_max_tools_per_server == 0
            || l.mcp_max_list_pages == 0
        {
            return Err(HarnessError::Config("mcp limits must be non-zero".into()));
        }
        if l.max_tool_calls == 0 || l.deadline_secs == 0 || l.max_acp_sessions == 0 {
            return Err(HarnessError::Config("limits must be non-zero".into()));
        }
        if !(1..=crate::journal::compaction::MAX_OUTPUT_TOKENS)
            .contains(&l.compaction_max_output_tokens)
        {
            return Err(HarnessError::Config(format!(
                "limits.compaction_max_output_tokens must be 1..={}",
                crate::journal::compaction::MAX_OUTPUT_TOKENS
            )));
        }
        if l.auto_compact_bytes != 0
            && (l.auto_compact_bytes < 4096
                || (l.max_context_bytes != 0 && l.auto_compact_bytes >= l.max_context_bytes))
        {
            return Err(HarnessError::Config(
                "limits.auto_compact_bytes must be 0 (off) or at least 4096, and below max_context_bytes when that is set".into(),
            ));
        }
        if let Some(context) = &l.model_context {
            if context.model.trim().is_empty()
                || context.reserve_output_tokens == 0
                || context.window_tokens > 16_000_000
                || context
                    .window_tokens
                    .saturating_sub(context.reserve_output_tokens as usize)
                    < 4096
            {
                return Err(HarnessError::Config(
                    "limits.model_context requires a model, a positive output reserve, and at least 4096 input tokens in a window of at most 16000000".into(),
                ));
            }
        }
        if !(crate::image::MIN_MAX_IMAGE_BYTES..=crate::image::MAX_MAX_IMAGE_BYTES)
            .contains(&l.max_image_bytes)
            || !(1..=crate::image::MAX_MAX_IMAGES).contains(&l.max_images_per_message)
        {
            return Err(HarnessError::Config(format!(
                "limits.max_image_bytes must be {}..={} and limits.max_images_per_message 1..={}",
                crate::image::MIN_MAX_IMAGE_BYTES,
                crate::image::MAX_MAX_IMAGE_BYTES,
                crate::image::MAX_MAX_IMAGES
            )));
        }
        self.a2a.validate()?;
        if let Some(board) = &self.a2a.workboard {
            if !self.a2a.enabled
                || !crate::a2a::workboard::valid_project(&board.project)
                || !self.mcp_servers.iter().any(|server| {
                    server.name == board.server
                        && server
                            .tools
                            .get("workboard_execute")
                            .copied()
                            .unwrap_or(server.default_approval)
                            == crate::policy::ApprovalMode::Allow
                })
                || self.hooks.before_tool.unknown.is_some()
            {
                return Err(HarnessError::Config(
                    "a2a.workboard requires an enabled listener, a Workboard project key, and a configured MCP server with workboard_execute already allowed without approval".into(),
                ));
            }
        }
        if self.a2a_peers.len() > 8 || self.a2a_peers.keys().any(|name| !valid_a2a_alias(name)) {
            return Err(HarnessError::Config(
                "a2a_peers admits up to 8 names of 1–64 characters from [a-z0-9_-]".into(),
            ));
        }
        for peer in self.a2a_peers.values() {
            peer.validate()?;
        }
        self.check_a2a_role_mcp(false)?;
        if !self.a2a_role_definitions.is_empty() {
            if !self.grants_a2a_send() {
                return Err(HarnessError::Config(
                    "a2a_role_definitions requires a2a_send in grants.tools".into(),
                ));
            }
            if self
                .goal
                .as_ref()
                .and_then(crate::goal::GoalConfig::independent_reviewer)
                .is_some()
            {
                return Err(HarnessError::Config(
                    "a2a_role_definitions is incompatible with goal.independent_reviewer".into(),
                ));
            }
            if self.a2a_role_definitions.len() > self.a2a_peers.len()
                || self
                    .a2a_role_definitions
                    .keys()
                    .any(|alias| !self.a2a_peers.contains_key(alias))
            {
                return Err(HarnessError::Config(
                    "a2a_role_definitions accepts only configured peer aliases (up to 8)".into(),
                ));
            }
            for (alias, definition) in &self.a2a_role_definitions {
                definition.validate(&format!("a2a_role_definitions.{alias}"))?;
            }
        }
        if !self.a2a_preferences.is_empty()
            && (!self.grants_a2a_send()
                || self.a2a_preferences.len() > 8
                || self.a2a_preferences.iter().any(|(purpose, peer)| {
                    !valid_a2a_alias(purpose) || !self.a2a_peers.contains_key(peer)
                }))
        {
            return Err(HarnessError::Config(
                "a2a_preferences requires a2a_send and admits up to 8 named purposes of 1–64 characters from [a-z0-9_-], each pointing to a configured peer".into(),
            ));
        }
        if self.grants_a2a_send() {
            if self.a2a_peers.is_empty()
                || self.limits.tool_output_max_bytes < crate::a2a::MIN_SEND_OUTPUT
            {
                return Err(HarnessError::Config(
                    "a2a_send requires a2a_peers and tool_output_max_bytes of at least 256".into(),
                ));
            }
            if self.grants.approval.get(crate::a2a::SEND_TOOL)
                == Some(&crate::policy::ApprovalMode::Allow)
            {
                return Err(HarnessError::Config(
                    "a2a_send requires approval mode ask or deny".into(),
                ));
            }
        }
        if self.grants_a2a_read()
            && (self.a2a_peers.is_empty()
                || self.limits.tool_output_max_bytes < crate::a2a::MIN_TASK_OUTPUT)
        {
            return Err(HarnessError::Config(
                "A2A task reads require a2a_peers and tool_output_max_bytes of at least 256".into(),
            ));
        }
        self.check_a2a_read_command_sandbox()?;
        if let Some(launch) = self.trusted_launch {
            launch.validate(self)?;
        }
        crate::engine::delegation::validate_config(self)?;
        if let Some(h) = &self.hooks.before_stop {
            h.validate()?;
            h.validate_against(&self.grants, self.commands.as_ref())?;
        }
        Ok(())
    }

    /// The first role-selection profile uses native A2A only. Refuse an
    /// MCP combination rather than starting a connector before role admission.
    pub(crate) fn check_a2a_role_mcp(&self, additional_mcp: bool) -> Result<(), HarnessError> {
        if !self.a2a_role_definitions.is_empty()
            && (additional_mcp || !self.mcp_servers.is_empty() || !self.plugins.is_empty())
        {
            return Err(HarnessError::Config(
                "A2A role definitions do not support MCP or plugins".into(),
            ));
        }
        Ok(())
    }

    pub fn grants_a2a_send(&self) -> bool {
        self.grants
            .tools
            .iter()
            .any(|tool| tool == crate::a2a::SEND_TOOL)
    }

    pub fn grants_a2a_get(&self) -> bool {
        self.grants
            .tools
            .iter()
            .any(|tool| tool == crate::a2a::GET_TOOL)
    }

    pub fn grants_a2a_wait(&self) -> bool {
        self.grants
            .tools
            .iter()
            .any(|tool| tool == crate::a2a::WAIT_TOOL)
    }

    pub fn grants_a2a_read(&self) -> bool {
        self.grants
            .tools
            .iter()
            .any(|tool| tool == crate::a2a::GET_TOOL || tool == crate::a2a::WAIT_TOOL)
    }

    /// Journal receipts are authorization evidence for task reads. Do not
    /// grant a command runner that can write outside its declared roots.
    pub(crate) fn check_a2a_read_command_sandbox(&self) -> Result<(), HarnessError> {
        if self.grants_a2a_read()
            && self.grants_commands()
            && self.commands.as_ref().and_then(|c| c.sandbox) != Some(SandboxMode::Landlock)
        {
            return Err(HarnessError::Config(
                "A2A task reads require `sandbox = \"landlock\"` when run_command or command jobs are granted"
                    .into(),
            ));
        }
        Ok(())
    }
}

impl ProviderConfig {
    pub(crate) fn kind(&self) -> Result<ProviderKind, HarnessError> {
        match self.kind.as_deref() {
            None | Some("openai-compat") => {
                if self.responses_encrypted_replay == Some(true) {
                    return Err(HarnessError::Unsupported(
                        "provider.responses_encrypted_replay requires openai-responses".into(),
                    ));
                }
                Ok(ProviderKind::ChatCompletions)
            }
            Some("openai-responses") => {
                if self
                    .api_key_env
                    .as_deref()
                    .is_none_or(|key| key.trim().is_empty())
                {
                    return Err(HarnessError::Config(
                        "openai-responses requires provider.api_key_env".into(),
                    ));
                }
                for (enabled, name) in [
                    (self.extra_body.is_some(), "extra_body"),
                    (self.temperature.is_some(), "temperature"),
                ] {
                    if enabled {
                        return Err(HarnessError::Unsupported(format!(
                            "openai-responses does not support provider.{name}"
                        )));
                    }
                }
                Ok(ProviderKind::Responses)
            }
            Some("anthropic-messages") => {
                if self
                    .api_key_env
                    .as_deref()
                    .is_none_or(|key| key.trim().is_empty())
                {
                    return Err(HarnessError::Config(
                        "anthropic-messages requires provider.api_key_env".into(),
                    ));
                }
                for (enabled, name) in [
                    (self.extra_body.is_some(), "extra_body"),
                    (self.reasoning.is_some(), "reasoning"),
                    (
                        self.responses_encrypted_replay == Some(true),
                        "responses_encrypted_replay",
                    ),
                    (self.vision == Some(true), "vision"),
                ] {
                    if enabled {
                        return Err(HarnessError::Unsupported(format!(
                            "anthropic-messages does not support provider.{name}"
                        )));
                    }
                }
                if self.max_tokens == Some(0)
                    || self
                        .temperature
                        .is_some_and(|t| !t.is_finite() || !(0.0..=1.0).contains(&t))
                {
                    return Err(HarnessError::Config("anthropic-messages requires positive max_tokens and temperature from 0 to 1".into()));
                }
                Ok(ProviderKind::Anthropic)
            }
            Some("gemini-generate-content") => {
                if self
                    .api_key_env
                    .as_deref()
                    .is_none_or(|key| key.trim().is_empty())
                {
                    return Err(HarnessError::Config(
                        "gemini-generate-content requires provider.api_key_env".into(),
                    ));
                }
                for (enabled, name) in [
                    (self.extra_body.is_some(), "extra_body"),
                    (self.reasoning.is_some(), "reasoning"),
                    (
                        self.responses_encrypted_replay == Some(true),
                        "responses_encrypted_replay",
                    ),
                    (self.vision == Some(true), "vision"),
                ] {
                    if enabled {
                        return Err(HarnessError::Unsupported(format!(
                            "gemini-generate-content does not support provider.{name}"
                        )));
                    }
                }
                if self.max_tokens == Some(0)
                    || self
                        .temperature
                        .is_some_and(|t| !t.is_finite() || !(0.0..=1.0).contains(&t))
                {
                    return Err(HarnessError::Config("gemini-generate-content requires positive max_tokens and temperature from 0 to 1".into()));
                }
                Ok(ProviderKind::Gemini)
            }
            Some(kind) => Err(HarnessError::Unsupported(format!("provider.kind `{kind}`"))),
        }
    }

    pub fn resolve_model(&self) -> Result<String, HarnessError> {
        self.resolve_model_id().map(str::to_owned)
    }

    pub(crate) fn resolve_model_id(&self) -> Result<&str, HarnessError> {
        match self.model.as_deref().map(str::trim) {
            Some(m) if !m.is_empty() => Ok(m),
            _ => Err(HarnessError::MissingModel),
        }
    }

    pub fn resolve_base_url(&self) -> Result<String, HarnessError> {
        if let Some(u) = self.base_url.as_deref().filter(|u| !u.trim().is_empty()) {
            return Ok(u.trim().to_string());
        }
        if let Some(var) = &self.base_url_env {
            if let Ok(v) = std::env::var(var) {
                if !v.trim().is_empty() {
                    return Ok(v.trim().to_string());
                }
            }
        }
        Err(HarnessError::MissingEndpoint)
    }

    pub fn resolve_api_key(&self) -> Result<Option<String>, HarnessError> {
        match &self.api_key_env {
            None => Ok(None),
            Some(var) => match std::env::var(var) {
                Ok(v) if !v.trim().is_empty() => Ok(Some(v)),
                _ => Err(HarnessError::MissingCredential(var.clone())),
            },
        }
    }
}

/// QB1: a protected harness file (config, instructions, MCP `ca_file`, skill
/// files, session journals) must be a regular file with exactly ONE link when
/// `run_command` is granted: a second link (possibly inside the command
/// workspace) is another name for the same inode, which a path check cannot
/// see and Landlock would let a command write. Checked with `fstat` on the
/// descriptor the harness actually reads or appends through. Links created
/// AFTER this check are not detected.
pub fn require_single_link(md: &std::fs::Metadata, what: &str) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if !md.is_file() {
        return Err(format!("{what} is not a regular file"));
    }
    if md.nlink() != 1 {
        return Err(format!(
            "{what} has {} hard links; with run_command granted every protected harness file must have exactly one (another name for the same file, e.g. inside a command workspace, would let a command rewrite it). Remove the extra hard link (or copy the file)",
            md.nlink()
        ));
    }
    Ok(())
}

/// Startup admission of a protected file by path, WITHOUT reading it (works
/// for a write-only file): `stat` follows the operator's path to the inode
/// the loader will read. Absent = `Ok` (the loader reports it); any other
/// failure to verify = `Err` (fail closed).
pub fn admit_single_link_path(p: &Path, what: &str) -> Result<(), String> {
    match std::fs::metadata(p) {
        Ok(md) => require_single_link(&md, what),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "{what} cannot be verified ({e}); refusing (fail closed)"
        )),
    }
}

/// Bounded text read through ONE descriptor (size and, with `single_link`,
/// the link count are checked on that descriptor before reading).
pub(crate) fn read_bounded_text(path: &Path, single_link: bool) -> Result<String, HarnessError> {
    use std::io::Read;
    let cant =
        |e: std::io::Error| HarnessError::Config(format!("cannot read {}: {e}", path.display()));
    let f = std::fs::File::open(path).map_err(cant)?;
    let meta = f.metadata().map_err(cant)?;
    if single_link {
        require_single_link(&meta, &format!("instructions file {}", path.display()))
            .map_err(HarnessError::Config)?;
    }
    if meta.len() > MAX_INSTRUCTION_FILE {
        return Err(HarnessError::Config(format!(
            "{} exceeds {MAX_INSTRUCTION_FILE} bytes",
            path.display()
        )));
    }
    let mut s = String::new();
    f.take(MAX_INSTRUCTION_FILE + 1)
        .read_to_string(&mut s)
        .map_err(cant)?;
    if s.len() as u64 > MAX_INSTRUCTION_FILE {
        return Err(HarnessError::Config(format!(
            "{} exceeds {MAX_INSTRUCTION_FILE} bytes",
            path.display()
        )));
    }
    Ok(s)
}

impl Config {
    /// True when the `run_command` tool is granted (the protected-state
    /// guarantees apply).
    /// Does this config grant ANY subprocess execution (`run_command` or
    /// background command jobs)? Drives every harness-state protection.
    pub fn grants_commands(&self) -> bool {
        self.grants
            .tools
            .iter()
            .any(|t| t == "run_command" || t == "job_start")
    }

    /// The enabled `[commands.jobs]` table, if any.
    pub fn jobs_config(&self) -> Option<&JobsConfig> {
        self.commands
            .as_ref()
            .and_then(|c| c.jobs.as_ref())
            .filter(|j| j.enabled)
    }
}
