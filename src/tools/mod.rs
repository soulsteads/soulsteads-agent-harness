//! Built-in tools: file tools confined to a granted workspace root
//! (`read_file`, `write_file`, `list_dir`, `edit_file`, `search_files`) and the
//! separately granted `run_command` (allowlisted argv, NO shell; see
//! `command.rs` for its boundary). Paths are resolved descriptor-relative beneath
//! the root (`crate::beneath`): no symlink is followed at any component and `..`
//! is refused, so a swap between check and use cannot escape. This closes
//! path-resolution escapes of the built-in FILE tools ONLY. It is not an OS
//! sandbox: it says nothing about the network, MCP servers, `run_command`
//! subprocesses (confined only by their declared `[commands].sandbox` mode), or
//! any other process running as the same user.

mod cargo_diagnostics;
mod cargo_navigation;
mod code;
mod command;
pub mod evidence;
mod fs;
pub mod jobs;
pub(crate) mod local_memory;
mod read_batch;
mod rust_declaration;
pub(crate) mod searxng;

pub use command::RunCommand;
pub use jobs::{CommandJobs, JobTool};
pub(crate) use read_batch::{ReadBatch, NAME as READ_BATCH};

pub(crate) use fs::open_regular_beneath;
pub use fs::Workspace;

use crate::provider::ToolDef;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    ReadOnly,
    Mutating,
    /// The harness cannot attest the effect (e.g. MCP). Remote hints never
    /// reclassify an MCP tool as read-only or mutating.
    Unknown,
}

impl Effect {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Mutating => "mutating",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug)]
pub enum ToolError {
    /// The call was sent (or may have been) but its outcome is not known: the
    /// connection died, the call timed out, or it was cancelled in flight. The
    /// engine records the attempt WITHOUT a result (effect unknown) and the run
    /// ends `uncertain`; resume refuses until the operator acknowledges it.
    Interrupted(String),
    /// Policy-style refusal enforced in code (path escape, size cap...).
    Denied(String),
    /// Ordinary failure (not found, bad arguments, io).
    Failed(String),
    /// The tool body died (panic); its effect is unknown.
    Uncertain(String),
}

pub struct ToolOutput {
    pub text: String,
}

/// Identity of a tool attempt already recorded by the engine.
pub struct ToolInvocation<'a> {
    pub session_id: &'a str,
    pub run_id: &'a str,
    pub attempt_id: &'a str,
}

/// Run a blocking tool body on the blocking pool. Dropping the returned future
/// (run cancelled / deadline) does NOT stop a body that already started: the
/// engine therefore records an interrupted attempt as unknown-effect.
pub(crate) async fn blocking<F>(f: F) -> Result<ToolOutput, ToolError>
where
    F: FnOnce() -> Result<ToolOutput, ToolError> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r,
        Err(_) => Err(ToolError::Uncertain("the tool panicked".into())),
    }
}

/// Like [`blocking`] for an arbitrary value.
pub(crate) async fn blocking_value<T, F>(f: F) -> Result<T, ToolError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ToolError> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r,
        Err(_) => Err(ToolError::Uncertain("the tool panicked".into())),
    }
}

/// Async tool. The engine races `call` against run cancellation and the
/// deadline and drops the future when either wins; `cancel` lets a cooperative
/// tool stop and clean up sooner. A tool that was dropped mid-flight is journaled
/// as `interrupted` (effect unknown), never as completed.
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters(&self) -> Value;
    fn effect(&self) -> Effect;
    /// Cheap validation WITHOUT any effect, run by the engine before an
    /// approval is requested: a call it refuses is answered without asking a
    /// human (or the policy) to approve something that cannot run. `call`
    /// must still enforce everything itself.
    fn precheck(&self, _args: &Value) -> Result<(), ToolError> {
        Ok(())
    }
    async fn call(&self, args: &Value, cancel: &CancellationToken)
        -> Result<ToolOutput, ToolError>;

    /// Tools that need the owning run can consume its exact recorded attempt.
    async fn call_in_run(
        &self,
        args: &Value,
        cancel: &CancellationToken,
        _invocation: ToolInvocation<'_>,
    ) -> Result<ToolOutput, ToolError> {
        self.call(args, cancel).await
    }
}

#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
    read_batch: Option<Arc<ReadBatch>>,
    workspace_edit: Option<Arc<crate::workspace_edit::Tool>>,
    local_memory: Option<local_memory::LocalMemory>,
    a2a_reads: Vec<crate::a2a::TaskTool>,
    deferred: std::collections::BTreeSet<String>,
}

impl ToolRegistry {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn register(&mut self, t: Arc<dyn Tool>) {
        self.tools.insert(t.name().to_string(), t);
    }

    pub(crate) fn defer(&mut self, name: &str) {
        self.deferred.insert(name.to_owned());
    }

    pub(crate) fn is_deferred(&self, name: &str) -> bool {
        self.deferred.contains(name)
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub(crate) fn register_local_memory(&mut self, memory: local_memory::LocalMemory) {
        self.register(Arc::new(memory.clone()));
        self.local_memory = Some(memory);
    }

    pub(crate) fn bind_local_memory(&mut self, endpoint: &str, model: &str) {
        if self
            .local_memory
            .as_ref()
            .is_some_and(|source| !source.admits(endpoint, model))
        {
            self.tools.remove(local_memory::NAME);
        }
    }

    pub(crate) fn register_a2a_read(&mut self, tool: crate::a2a::TaskTool) {
        self.register(Arc::new(tool.clone()));
        self.a2a_reads.push(tool);
    }

    pub(crate) fn bind_a2a_reads(&mut self, store: &crate::journal::SessionStore, session: &str) {
        for tool in std::mem::take(&mut self.a2a_reads) {
            self.register(Arc::new(tool.for_session(store, session)));
        }
    }

    /// Built-in file tools bound to one workspace. Registered is not offered:
    /// only tools named in `grants.tools` are shown to the model or run.
    pub fn with_file_tools(ws: Arc<Workspace>) -> Self {
        let mut r = Self::empty();
        r.register(Arc::new(fs::ReadFile(ws.clone())));
        r.register(Arc::new(fs::WriteFile(ws.clone())));
        r.register(Arc::new(fs::ListDir(ws.clone())));
        r.register(Arc::new(code::EditFile(ws.clone())));
        r.register(Arc::new(code::SearchFiles(ws.clone())));
        let batch = Arc::new(ReadBatch(ws));
        r.register(batch.clone());
        r.read_batch = Some(batch);
        r
    }

    pub(crate) fn file_workspace_identity(&self) -> std::io::Result<Option<(u64, u64)>> {
        self.read_batch
            .as_ref()
            .map(|batch| batch.0.directory_identity())
            .transpose()
    }

    pub(crate) fn read_batch(&self) -> Option<Arc<ReadBatch>> {
        self.read_batch.clone()
    }

    pub(crate) fn register_workspace_edit(&mut self, tool: Arc<crate::workspace_edit::Tool>) {
        self.register(tool.clone());
        self.workspace_edit = Some(tool);
    }

    pub(crate) fn workspace_edit(&self) -> Option<Arc<crate::workspace_edit::Tool>> {
        self.workspace_edit.clone()
    }

    /// Restrict command discovery to the hook's explicit subset; execution
    /// still uses the original registered tool and its validation/sandbox.
    pub fn defs_for_checker(
        &self,
        granted: &std::collections::BTreeSet<String>,
        commands: &[Vec<String>],
    ) -> Vec<ToolDef> {
        let mut defs = self.defs_for(granted);
        for def in &mut defs {
            if def.name == "run_command" {
                def.description = format!(
                    "Run an operator-approved verification command (argv, no shell). Only these argv prefixes are allowed for this check: {}. Original argument validation, approvals, sandbox and limits still apply. Inspect the actual exit status and output; nonzero is not a passing test.",
                    serde_json::to_string(commands).unwrap()
                );
            }
        }
        defs
    }

    pub fn defs_for(&self, granted: &std::collections::BTreeSet<String>) -> Vec<ToolDef> {
        self.defs_for_selection(granted, &std::collections::BTreeSet::new())
    }

    /// Construct definitions only for the current request's admission set.
    pub(crate) fn defs_for_selection(
        &self,
        granted: &std::collections::BTreeSet<String>,
        selected: &std::collections::BTreeSet<String>,
    ) -> Vec<ToolDef> {
        self.tools
            .values()
            .filter(|t| {
                granted.contains(t.name())
                    && (!self.is_deferred(t.name()) || selected.contains(t.name()))
            })
            .map(|t| ToolDef {
                name: t.name().to_string(),
                description: t.description().to_string(),
                parameters: t.parameters(),
            })
            .collect()
    }
}

pub(crate) fn path_schema(extra: Value) -> Value {
    let mut props =
        json!({"path": {"type":"string","description":"Path relative to the workspace root"}});
    let mut required = vec!["path"];
    if let Value::Object(m) = extra {
        for (k, v) in m {
            props[&k] = v;
            if k == "content" {
                required.push("content");
            }
        }
    }
    json!({"type":"object","properties":props,"required":required,"additionalProperties":false})
}
