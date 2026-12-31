//! Soulsteads native agent harness: one execution engine shared by every
//! surface (CLI, ACP and A2A). It provides an MCP client (`mcp`) and a bounded
//! A2A server and client (`a2a`), including approved sends and
//! operator task readback. There is no MCP server surface.
//!
//! Layering: `engine` drives `provider` (model) and `tools` (effects) under a
//! `policy` (grants, per-tool approval, limits), journaling through `journal`
//! and reporting via `events`. Protocol surfaces (`acp`, `a2a`) call
//! `Engine::run`, never re-implement the loop.

pub mod a2a;
pub mod acp;
pub mod approval_shadow;
pub mod background;
pub mod beneath;
pub mod config;
pub mod engine;
pub mod error;
pub mod events;
pub mod excerpt;
pub mod followup;
pub mod goal;
pub mod goal_worker;
pub mod hooks;
pub mod image;
pub mod instructions;
pub mod interactive;
pub mod journal;
pub mod markdown_definitions;
pub mod mcp;
pub mod mcp_oauth;
#[doc(hidden)]
pub mod operator_doctor;
mod operator_question;
#[doc(hidden)]
pub mod operator_work;
pub mod plugins;
pub mod policy;
pub mod private;
#[cfg(target_os = "linux")]
pub mod process_lifetime;
pub mod provider;
pub mod reasoning;
#[cfg(target_os = "linux")]
pub mod sandbox;
#[cfg(not(target_os = "linux"))]
#[path = "sandbox_unavailable.rs"]
pub mod sandbox;
pub mod skill_sync;
pub mod skills;
pub mod tasks;
pub mod tls;
pub mod tools;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod trusted_launch;
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
#[path = "trusted_launch_unavailable.rs"]
pub mod trusted_launch;
pub mod usage;

pub use engine::{Engine, GrantsIdentity, RunOutcome, RunRequest, RunStatus};
pub use error::HarnessError;

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Per-engine overrides that may only NARROW what the operator's config allows.
#[derive(Default)]
pub struct EngineOptions {
    /// Confine the file tools to this directory instead of `grants.workspace`.
    /// The caller must have checked it with [`permitted_workspace`].
    pub workspace: Option<PathBuf>,
    /// Approver for `ask` tools. Default: fail-closed [`policy::DenyAsk`].
    pub approver: Option<Arc<dyn policy::Approver>>,
    /// MCP servers supplied by an ACP client (already marked
    /// `McpSource::AcpClient`). Their identities are pinned like operator ones.
    pub client_mcp: Vec<config::McpServerConfig>,
    /// Connected MCP servers (see [`connect_mcp`]). Without it the engine has
    /// the identities pinned but no MCP tools, and `run` refuses.
    pub mcp: Option<Arc<mcp::McpHost>>,
}

/// The MCP server configs in force: the operator's plus any client-supplied,
/// with stdio `cwd` resolved (relative to the config dir; default: workspace).
/// Identity is computed on the UNRESOLVED config (see `McpServerConfig::identity`).
pub fn effective_mcp_configs(
    loaded: &config::Loaded,
    client: &[config::McpServerConfig],
    workspace: Option<&Path>,
) -> Vec<config::McpServerConfig> {
    loaded
        .config
        .mcp_servers
        .iter()
        .chain(client.iter())
        .cloned()
        .collect::<Vec<_>>()
        .into_iter()
        .map(|mut c| {
            c.require_single_link = loaded.config.grants_commands();
            if let Some(ca) = &c.ca_file {
                if !ca.is_absolute() {
                    c.ca_file = Some(loaded.config_dir.join(ca));
                }
            }
            if let Some(oauth) = &mut c.oauth_slot {
                for path in [
                    &mut oauth.home,
                    &mut oauth.pins,
                    &mut oauth.key_file,
                    &mut oauth.issuer_credential,
                ] {
                    if !path.is_absolute() {
                        *path = loaded.config_dir.join(&*path);
                    }
                }
            }
            if c.transport == config::McpTransport::Stdio {
                c.cwd = Some(match (&c.cwd, workspace) {
                    (Some(p), _) if p.is_absolute() => p.clone(),
                    (Some(p), _) => loaded.config_dir.join(p),
                    (None, Some(w)) => w.to_path_buf(),
                    (None, None) => loaded.config_dir.clone(),
                });
            }
            c
        })
        .collect()
}

/// Select exactly one effective operator-configured MCP origin without starting
/// any peer. CLI routes that name an origin use this before accepting input so
/// their cwd/path resolution and trusted-launch refusal stay identical to the
/// general MCP connector.
pub fn selected_operator_mcp_config(
    loaded: &config::Loaded,
    origin: &str,
    workspace: Option<&Path>,
) -> Result<config::McpServerConfig, HarnessError> {
    if loaded.config.trusted_launch.is_some() {
        return Err(HarnessError::Config(
            "[trusted_launch] MCP connections are unavailable".into(),
        ));
    }
    let mut selected: Vec<_> = effective_mcp_configs(loaded, &[], workspace)
        .into_iter()
        .filter(|config| config.source == config::McpSource::Operator && config.name == origin)
        .collect();
    if selected.len() != 1 {
        return Err(HarnessError::Config(
            "mcp-upload requires enabled inline_files for the exact operator-selected origin"
                .into(),
        ));
    }
    let selected = selected.pop().expect("length checked above");
    selected.validate()?;
    Ok(selected)
}

/// Start exactly one selected operator-configured MCP origin. General engine
/// and ACP callers keep using [`connect_mcp`], which intentionally starts all
/// configured peers.
pub async fn connect_selected_operator_mcp(
    loaded: &config::Loaded,
    origin: &str,
    workspace: Option<&Path>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<mcp::McpHost, HarnessError> {
    let selected = selected_operator_mcp_config(loaded, origin, workspace)?;
    mcp::McpHost::connect_inline_upload(&selected, &loaded.config.limits, cancel).await
}

/// Start the MCP servers for one run or ACP session. The caller owns the host
/// and MUST call `shutdown().await` on every exit path.
pub async fn connect_mcp(
    loaded: &config::Loaded,
    client: &[config::McpServerConfig],
    workspace: Option<&Path>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<mcp::McpHost, HarnessError> {
    loaded.config.check_a2a_role_mcp(!client.is_empty())?;
    if loaded.config.trusted_launch.is_some() {
        return Err(HarnessError::Config(
            "[trusted_launch] MCP connections are unavailable".into(),
        ));
    }
    if loaded
        .config
        .mcp_servers
        .iter()
        .any(|server| server.oauth_slot.is_some())
        && (!client.is_empty() || workspace.is_some())
    {
        return Err(HarnessError::Config(
            "OAuth session does not admit client-supplied servers or workspaces".into(),
        ));
    }
    let cfgs = effective_mcp_configs(loaded, client, workspace);
    mcp::McpHost::connect(&cfgs, &loaded.config.limits, cancel).await
}

/// Connect the one operator-pinned stdio Workboard server for a supervised CLI
/// goal. The server dies with its native Harness owner, including on SIGKILL.
#[cfg(target_os = "linux")]
pub async fn connect_supervised_workboard(
    loaded: &config::Loaded,
    workspace: Option<&Path>,
    executable: &std::fs::File,
    database_identity: (u64, u64),
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<mcp::McpHost, HarnessError> {
    use std::os::fd::AsRawFd;
    let mut cfgs = effective_mcp_configs(loaded, &[], workspace);
    if let [cfg] = cfgs.as_mut_slice() {
        // Keep the configured identity in the Engine. Exec the exact verified
        // native binary even if an installer replaces the path during startup.
        cfg.command = Some(format!("/proc/self/fd/{}", executable.as_raw_fd()));
    }
    let host = mcp::McpHost::connect_owned_stdio(&cfgs, &loaded.config.limits, cancel).await?;
    if let Err(error) = host.require_owned_stdio_database(database_identity) {
        host.shutdown().await;
        return Err(error);
    }
    Ok(host)
}

/// Resolve a client-supplied directory to a workspace the operator's config
/// permits: it must exist and lie inside (or equal) `grants.workspace`. If the
/// config grants no workspace there are no file tools, so the directory is only
/// checked to be an existing absolute directory and grants nothing.
pub fn permitted_workspace(
    loaded: &config::Loaded,
    requested: &Path,
) -> Result<PathBuf, HarnessError> {
    if !requested.is_absolute() {
        return Err(HarnessError::Config("cwd must be an absolute path".into()));
    }
    let canon = requested.canonicalize().map_err(|e| {
        HarnessError::Config(format!("cwd {} is not usable: {e}", requested.display()))
    })?;
    if !canon.is_dir() {
        return Err(HarnessError::Config("cwd is not a directory".into()));
    }
    if let Some(root) = &loaded.config.grants.workspace {
        let root = root
            .canonicalize()
            .map_err(|e| HarnessError::Config(format!("grants.workspace: {e}")))?;
        if !canon.starts_with(&root) {
            return Err(HarnessError::Config(
                "cwd is outside the workspace the operator's config permits".into(),
            ));
        }
    }
    Ok(canon)
}

/// Build an engine from a loaded config. Fails with structured errors on missing
/// model/endpoint/credential or unsupported grants (fail closed).
pub fn build_engine(
    loaded: &config::Loaded,
    home: &Path,
    sink: Arc<dyn events::EventSink>,
) -> Result<Engine, HarnessError> {
    build_engine_with(loaded, home, sink, EngineOptions::default())
}

pub fn build_engine_with(
    loaded: &config::Loaded,
    home: &Path,
    sink: Arc<dyn events::EventSink>,
    opts: EngineOptions,
) -> Result<Engine, HarnessError> {
    let provider = provider::from_config(&loaded.config.provider, loaded.config.memory.is_some())?;
    build_engine_from(loaded, home, sink, opts, provider)
}

pub(crate) fn build_workflow_engine(
    loaded: &config::Loaded,
    home: &Path,
    durable: bool,
) -> Result<Engine, HarnessError> {
    let provider = provider::workflow_provider(&loaded.config.provider, durable)?;
    build_engine_from(
        loaded,
        home,
        Arc::new(events::NullSink),
        EngineOptions::default(),
        provider,
    )
}

/// An engine for OFFLINE inspection (`context preview`): the same instructions,
/// skills catalog, grants, policy and session store as [`build_engine_with`],
/// but its provider is only the configured identity (kind, endpoint hash,
/// model). No model client is built, no credential is resolved and it can make
/// no request. MCP servers are not started (they add tools, not message
/// content).
pub fn build_offline_engine(
    loaded: &config::Loaded,
    home: &Path,
    workspace: Option<PathBuf>,
) -> Result<Engine, HarnessError> {
    let identity = provider::OfflineIdentity::from_config(&loaded.config.provider)?;
    build_engine_from(
        loaded,
        home,
        Arc::new(events::VecSink::default()),
        EngineOptions {
            workspace,
            ..Default::default()
        },
        Arc::new(identity),
    )
}

fn build_engine_from(
    loaded: &config::Loaded,
    home: &Path,
    sink: Arc<dyn events::EventSink>,
    opts: EngineOptions,
    provider: Arc<dyn provider::Provider>,
) -> Result<Engine, HarnessError> {
    let cfg = &loaded.config;
    cfg.check_a2a_role_mcp(!opts.client_mcp.is_empty() || opts.mcp.is_some())?;
    if let Some(launch) = cfg.trusted_launch {
        launch.validate(cfg)?;
        if opts.workspace.is_some() || !opts.client_mcp.is_empty() || opts.mcp.is_some() {
            return Err(HarnessError::Config(
                "[trusted_launch] workspace overrides and MCP are unavailable".into(),
            ));
        }
        launch.admit(home)?;
    }
    let local_goal = matches!(cfg.goal, Some(goal::GoalConfig::LocalArtifact(_)));
    if local_goal && (opts.workspace.is_some() || !opts.client_mcp.is_empty() || opts.mcp.is_some())
    {
        return Err(HarnessError::Config(
            "local [goal] does not admit workspace overrides or client MCP".into(),
        ));
    }
    let ws_path = opts.workspace.or_else(|| cfg.grants.workspace.clone());
    let check_profile = |workspace| {
        if let Some(context) = &cfg.agent.context {
            context.check_paths(
                loaded,
                workspace,
                !opts.client_mcp.is_empty() || opts.mcp.is_some(),
            )?;
        }
        Ok::<(), HarnessError>(())
    };
    let mut job_runner: Option<Arc<tools::CommandJobs>> = None;
    let mut goal_workspace = None;
    let (registry, grants) = match (&ws_path, cfg.grants.tools.is_empty()) {
        (Some(ws), false) => {
            let ws = tools::Workspace::new(
                ws,
                cfg.limits.tool_output_max_bytes,
                cfg.limits.max_write_bytes,
            )
            .map_err(|e| HarnessError::Config(format!("workspace: {e}")))?;
            if let Some(role_root) = definition_root(loaded) {
                let granted = cfg
                    .grants
                    .workspace
                    .as_deref()
                    .map(Path::canonicalize)
                    .transpose()
                    .map_err(|_| {
                        HarnessError::Config(
                            "cannot verify workspace for agent role definitions".into(),
                        )
                    })?;
                // Compare the workspace actually bound to the tools, not a
                // second resolution of the requested workspace path.
                if std::iter::once(ws.root())
                    .chain(granted.as_deref())
                    .any(|workspace| workspace_overlaps_root(workspace, &role_root))
                {
                    return Err(HarnessError::Config(
                        "agent role definitions must be disjoint from the granted and effective workspaces".into(),
                    ));
                }
            }
            if cfg.grants_a2a_read() && workspace_overlaps_home(ws.root(), home) {
                return Err(HarnessError::Config(
                    "A2A task reads require a workspace disjoint from the harness home".into(),
                ));
            }
            if cfg
                .grants
                .tools
                .iter()
                .any(|name| name == tools::READ_BATCH)
            {
                check_read_batch_authority(loaded, home, ws.root(), &opts.client_mcp)?;
            }
            // Use the directory actually bound to the workspace tools.
            check_profile(Some(ws.root()))?;
            let root = ws.root().to_string_lossy().into_owned();
            let ws = Arc::new(ws);
            if local_goal {
                let config_path = loaded.config_file.canonicalize()?;
                if config_path.starts_with(ws.root()) || workspace_overlaps_home(ws.root(), home) {
                    return Err(HarnessError::Config(
                        "local goal config and session home must be outside its workspace".into(),
                    ));
                }
                goal_workspace = Some(ws.clone());
            }

            let mut reg = tools::ToolRegistry::with_file_tools(ws.clone());
            if cfg
                .grants
                .tools
                .iter()
                .any(|name| name == workspace_edit::TOOL)
            {
                check_workspace_edit_authority(loaded, home, ws.root())?;
                reg.register_workspace_edit(Arc::new(workspace_edit::Tool::new(
                    ws.clone(),
                    home.to_path_buf(),
                    cfg.limits.max_write_bytes,
                )));
            }
            if cfg.grants_commands() {
                check_command_authority(loaded, home, Some(ws.root()))?;
                // One validated runner: the synchronous tool and background
                // jobs share the exact argv/cwd/env/sandbox implementation.
                let runner = Arc::new(command_tool(loaded, ws)?);
                if cfg.grants.tools.iter().any(|t| t == "run_command") {
                    reg.register(runner.clone());
                }
                if let Some(j) = cfg
                    .jobs_config()
                    .filter(|_| cfg.grants.tools.iter().any(|t| t == "job_start"))
                {
                    let jobs = Arc::new(tools::CommandJobs::new(
                        runner,
                        j.clone(),
                        cfg.limits.tool_output_max_bytes,
                    ));
                    for name in config::JOB_TOOLS {
                        reg.register(Arc::new(tools::JobTool(name, jobs.clone())));
                    }
                    job_runner = Some(jobs);
                }
            }
            (reg, Some(root))
        }
        _ => {
            check_profile(ws_path.as_deref())?;
            (tools::ToolRegistry::empty(), None)
        }
    };
    let sources = instructions::load(loaded)?;
    if let Some(d) = cfg.delegation.as_ref().filter(|d| d.enabled) {
        engine::delegation::validate_paths(d, ws_path.as_deref(), home, &loaded.config_file)?;
        let goal_team = cfg
            .goal
            .as_ref()
            .and_then(goal::GoalConfig::workboard)
            .filter(|goal| goal.delegate_group);
        if !opts.client_mcp.is_empty() || (opts.mcp.is_some() && goal_team.is_none()) {
            return Err(error::HarnessError::Config(
                "delegation does not admit MCP tools in this increment".into(),
            ));
        }
        if let Some(goal) = goal_team {
            goal::team::validate_paths(loaded, goal, ws_path.as_deref(), home)?;
        }
    }
    // Skills: discovered from this agent's explicit roots only.
    let skill_set: Option<Arc<skills::SkillSet>> = if !cfg.skills.roots.is_empty()
        && cfg.skills.approval != policy::ApprovalMode::Deny
    {
        let roots = cfg.skills.paths(&loaded.config_dir);
        // Fail closed: the built-in write tools must not be able to reach
        // skill files (canonicalized comparison, both directions, against
        // the operator's workspace grant AND the effective workspace).
        let mut reach: Vec<&Path> = vec![];
        if let Some(g) = &cfg.grants.workspace {
            reach.push(g);
        }
        if let Some(w) = &ws_path {
            reach.push(w);
        }
        skills::refuse_overlap(&roots, &reach)?;
        let set =
            skills::discover_configured(&roots, &cfg.limits, cfg.grants_commands(), &cfg.skills)?;
        skill_admission(&set)?;
        Some(Arc::new(set))
    } else {
        None
    };
    let mut tool_names: Vec<String> = cfg.grants.tools.clone();
    const MEMORY: &str = tools::local_memory::NAME;
    let memory_approval = cfg
        .grants
        .approval
        .get(MEMORY)
        .copied()
        .unwrap_or(policy::ApprovalMode::Ask);
    let memory = cfg
        .memory
        .as_ref()
        .filter(|_| cfg.grants.tools.iter().any(|tool| tool == MEMORY))
        .map(|memory| -> Result<_, HarnessError> {
            // Pin the exact configured endpoint/model and effective workspace.
            let config_dir = if loaded.config_dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                loaded.config_dir.as_path()
            };
            let dir = config_dir
                .canonicalize()
                .map_err(|_| HarnessError::Config("memory config directory unavailable".into()))?;
            let source_path = memory.path(&dir);
            let workspace = grants
                .as_deref()
                .ok_or_else(|| HarnessError::Config("memory requires a workspace".into()))?;
            let configured = cfg
                .grants
                .workspace
                .as_ref()
                .and_then(|path| path.canonicalize().ok());
            if configured.as_deref() != Some(Path::new(workspace)) {
                return Err(HarnessError::Config(
                    "memory recall is unavailable with a different effective workspace".into(),
                ));
            }
            if source_path.starts_with(workspace) || resolved(&source_path).starts_with(workspace) {
                return Err(HarnessError::Config(
                    "memory file must be outside the granted workspace".into(),
                ));
            }
            tools::local_memory::validate_recipient(&cfg.provider.resolve_base_url()?)?;
            let source = tools::local_memory::LocalMemory::new(
                &dir,
                memory.clone(),
                &cfg.agent.id,
                cfg.limits.tool_output_max_bytes,
            )?;
            if !source.admits(&provider.endpoint_id(), provider.model()) {
                return Err(HarnessError::Config(
                    "memory recipient does not match the configured model endpoint and name".into(),
                ));
            }
            tool_names.push(memory.identity(
                &source_path,
                &cfg.agent.id,
                workspace,
                memory_approval.as_str(),
            ));
            Ok(source)
        })
        .transpose()?;
    // The discovered skill set (names + SKILL.md hashes) is pinned like grants.
    if let Some(set) = &skill_set {
        tool_names.extend(set.pins());
    }
    // What run_command may execute (and how it is confined) is pinned too.
    if cfg.grants_commands() {
        if let Some(c) = &cfg.commands {
            tool_names.push(c.identity());
        }
    }
    if cfg.grants.tools.iter().any(|t| t == "job_start") {
        if let Some(j) = cfg.jobs_config() {
            tool_names.push(j.identity());
        }
    }
    // Preserve static and stdio identities. For OAuth, compare the same
    // resolved configuration used to connect, then pin that connection's
    // verified semantic authority (not a second read of mutable pin files).
    let raw_mcp = cfg.mcp_servers.iter().chain(opts.client_mcp.iter());
    if cfg
        .mcp_servers
        .iter()
        .any(|server| server.oauth_slot.is_some())
    {
        let resolved = effective_mcp_configs(loaded, &opts.client_mcp, ws_path.as_deref());
        tool_names.extend(raw_mcp.zip(resolved.iter()).map(|(raw, effective)| {
            if raw.oauth_slot.is_some() {
                opts.mcp
                    .as_ref()
                    .map_or_else(|| effective.identity(), |h| h.grant_identity(effective))
            } else {
                raw.identity()
            }
        }));
    } else {
        tool_names.extend(raw_mcp.map(|server| server.identity()));
    }
    if let Some(d) = cfg.delegation.as_ref().filter(|d| d.enabled) {
        tool_names.push(format!("delegation:{}", d.identity()));
    }
    let a2a_enabled = cfg.grants_a2a_send() || cfg.grants_a2a_read();
    if a2a_enabled {
        tool_names.extend(cfg.a2a_peers.iter().map(|(name, peer)| peer.identity(name)));
    }
    let mut role_descriptions = std::collections::BTreeMap::new();
    for (alias, definition) in &cfg.a2a_role_definitions {
        // Open the original config-relative name, not a canonicalized path.
        let description =
            markdown_definitions::load_agent_description(&loaded.config_dir, alias, definition)
                .map_err(|err| {
                    HarnessError::Config(format!("a2a_role_definitions.{alias}: {err}"))
                })?;
        role_descriptions.insert(alias.clone(), description);
        // Pin the whole document without touching the peer identity used for
        // task receipts or giving SendTool anything other than descriptions.
        tool_names.push(format!("a2a_role_definition:{alias}@{}", definition.sha256));
    }
    if let Some(launch) = cfg.trusted_launch {
        tool_names.push(launch.identity());
    }
    tool_names.extend(cfg.hooks.before_tool.identity());
    tool_names.extend(cfg.goal.as_ref().map(goal::GoalConfig::identity));
    let mcp_expected = !cfg.mcp_servers.is_empty() || !opts.client_mcp.is_empty();
    let mut registry = registry;
    let mut policy = policy::Policy::new(&cfg.grants, &cfg.limits);
    policy.before_tool = cfg.hooks.before_tool;
    const SEARCH: &str = tools::searxng::NAME;
    if let Some(config) = cfg
        .searxng
        .as_ref()
        .filter(|_| policy.granted_tools.contains(SEARCH))
    {
        let endpoint = config.url()?;
        tool_names.push(format!(
            "web_search:{}@{}",
            policy.approval_mode(SEARCH).as_str(),
            instructions::sha256_hex(endpoint.as_str().as_bytes())
        ));
        registry.register(Arc::new(tools::searxng::Search(endpoint)));
    }
    tool_names.sort();
    tool_names.dedup();
    if let Some(memory) = memory {
        registry.register_local_memory(memory);
        policy.approval.insert(MEMORY.into(), memory_approval);
    }
    // run_command defaults to `ask` (a human decides each command) unless the
    // operator set its mode explicitly.
    if cfg.grants.tools.iter().any(|t| t == "run_command") {
        policy
            .approval
            .entry("run_command".into())
            .or_insert(policy::ApprovalMode::Ask);
    }
    // Starting a background job is an effect like run_command: `ask` unless
    // the operator chose. Status/wait/cancel act only on this run's own jobs.
    if cfg.grants.tools.iter().any(|t| t == "job_start") {
        policy
            .approval
            .entry("job_start".into())
            .or_insert(policy::ApprovalMode::Ask);
    }
    if let Some(h) = &opts.mcp {
        h.register_into(&mut registry, &mut policy);
    }
    if cfg.grants_a2a_send() {
        let mode = policy
            .approval_mode(a2a::SEND_TOOL)
            .max(policy::ApprovalMode::Ask);
        policy.approval.insert(a2a::SEND_TOOL.into(), mode);
        registry.register(Arc::new(a2a::SendTool::new(cfg, role_descriptions)));
    }
    if cfg.grants_a2a_get() {
        registry.register_a2a_read(a2a::TaskTool::new(cfg, false));
    }
    if cfg.grants_a2a_wait() {
        registry.register_a2a_read(a2a::TaskTool::new(cfg, true));
    }
    let mut system_prompt = instructions::compose_system_prompt(&sources);
    if let Some(goal) = cfg
        .goal
        .as_ref()
        .and_then(goal::GoalConfig::workboard)
        .filter(|goal| goal.delegate_group)
    {
        system_prompt.push_str(&format!(
            "\n\n[Harness Workboard team] Use delegate_group once for two independent scoped contributions before submitting. Only issue_get and the exact assigned epic's submission and reviewed reopen are available. For issue_submit provide key, expected_revision, summary and evidence: []; Harness attaches both native receipt digests and hashes the configured files {}. After submitting, reply so Harness can wait for the independent Workboard reviewer. Correct the existing report after a verified rejection without another group. Do not review or close your own work.\n",
            serde_json::to_string(&goal.artifact_paths).expect("artifact paths serialize"),
        ));
    }
    let system_pin_text = match &cfg.agent.definition {
        // The verified, fixed-width hex digest precedes the remaining prompt
        // bytes. The leading domain tag cannot prefix a legacy pin, which
        // starts with the base preamble. This framing never reaches the model.
        Some(definition) => format!(
            "\0soulsteads-agent-definition-system-pin-v1\0{}\0{system_prompt}",
            definition.sha256
        ),
        None => system_prompt.clone(),
    };
    if let Some(set) = &skill_set {
        if !set.skills.is_empty() {
            system_prompt.push_str(&set.catalog());
            registry.register(Arc::new(skills::SkillActivate {
                set: set.clone(),
                max_bytes: cfg.limits.skills_max_skill_md_bytes,
            }));
            registry.register(Arc::new(skills::SkillRead {
                set: set.clone(),
                max_bytes: cfg.limits.skills_max_resource_bytes,
            }));
            policy.granted_tools.insert("skill_activate".into());
            policy.granted_tools.insert("skill_read".into());
            for t in ["skill_activate", "skill_read"] {
                policy.approval.insert(t.into(), cfg.skills.approval);
            }
        }
    }
    registry.register(Arc::new(tasks::TaskListTool));
    let delegation = cfg.delegation.clone().filter(|d| d.enabled);
    if let Some(policy) = &delegation {
        registry.register(Arc::new(engine::delegation::DelegateTool::new(policy)));
        for name in engine::delegation::LIFECYCLE_TOOLS {
            registry.register(Arc::new(engine::delegation::LifecycleTool::new(
                name, policy,
            )));
        }
        if policy.group.is_some() {
            registry.register(Arc::new(engine::delegation::DelegateGroupTool));
        }
    }
    if local_goal
        && policy
            .granted_tools
            .iter()
            .any(|name| !goal::local_goal_file_tool(name))
    {
        return Err(HarnessError::Config(
            "local [goal] requires only scoped file tools in the effective tool policy".into(),
        ));
    }
    let goal = cfg
        .goal
        .clone()
        .map(|config| {
            goal::GoalVerifier::new(config, goal_workspace, &cfg.mcp_servers, ws_path.as_deref())
        })
        .transpose()?;
    Ok(Engine {
        goal_reviewer: engine::goal_reviewer::Reviewer::from_config(cfg),
        session_identity_model: None,
        jobs: job_runner,
        delegation,
        provider,
        registry,
        policy,
        store: journal::SessionStore::new(home, &cfg.agent.id)
            .with_local_project(ws_path.as_deref(), loaded)?
            .with_single_link(cfg.grants_commands() || cfg.grants_a2a_read()),
        system_prompt,
        system_pin_text,
        instruction_provenance: sources
            .iter()
            .map(|s| (s.label.clone(), s.sha256.clone()))
            .collect(),
        sink,
        approver: opts.approver.unwrap_or_else(|| Arc::new(policy::DenyAsk)),
        record_approval_waits: cfg.observation.approval_waits,
        grants: GrantsIdentity {
            workspace: grants,
            tools: tool_names,
        },
        mcp: opts.mcp,
        mcp_expected,
        skills: skill_set,
        goal,
        before_stop: cfg
            .hooks
            .before_stop
            .clone()
            .filter(|h| h.enabled)
            .map(hooks::BeforeStopHook::new),
        workboard: None,
    })
}

/// Absolute form of `p` (relative to the current directory), canonicalised as
/// far as it exists (symlinks resolved), the missing tail appended.
fn resolved(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    skills::canonical_or_projected(&abs)
}

/// The spellings under which `p` is protected: its canonical target, and its
/// own name in its canonical parent (a symlink or name in a writable directory
/// could be REPLACED even when its target lies elsewhere).
fn protected_forms(p: &Path) -> Vec<PathBuf> {
    let mut v = vec![resolved(p)];
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) {
        let lexical = resolved(parent).join(name);
        if !v.contains(&lexical) {
            v.push(lexical);
        }
    }
    v
}

fn definition_root(loaded: &config::Loaded) -> Option<PathBuf> {
    let cfg = &loaded.config;
    (cfg.agent.definition.is_some() || !cfg.a2a_role_definitions.is_empty())
        .then(|| loaded.config_dir.join(markdown_definitions::TEAMMATES_DIR))
}

fn workspace_overlaps_home(workspace: &Path, home: &Path) -> bool {
    workspace_overlaps_root(workspace, home)
}

fn workspace_overlaps_root(workspace: &Path, root: &Path) -> bool {
    protected_forms(root)
        .iter()
        .any(|path| path.starts_with(workspace) || workspace.starts_with(path))
}

pub fn check_workspace_edit_authority(
    loaded: &config::Loaded,
    home: &Path,
    workspace: &Path,
) -> Result<(), HarnessError> {
    if loaded.config.trusted_launch.is_some() || loaded.config.goal.is_some() {
        return Err(HarnessError::Config(
            "edit_files is available to ordinary local coding sessions".into(),
        ));
    }
    // Standalone preview and apply do not build the engine, so recheck
    // active skill roots even if the user presents an older edit receipt.
    if loaded.config.skills.approval != policy::ApprovalMode::Deny {
        let roots = loaded.config.skills.paths(&loaded.config_dir);
        let reach: Vec<_> = std::iter::once(workspace)
            .chain(loaded.config.grants.workspace.as_deref())
            .collect();
        skills::refuse_overlap(&roots, &reach)?;
    }
    check_read_batch_authority(loaded, home, workspace, &[]).map_err(|_| HarnessError::Config(
        "edit_files requires a workspace disjoint from the Harness home and agent control files".into()
    ))
}

/// A batch may return source contents from its entire workspace. Keep the
/// harness's private home, config and other configured control files outside
/// that scope. The scanner also rejects aliases with multiple hard links.
fn check_read_batch_authority(
    loaded: &config::Loaded,
    home: &Path,
    workspace: &Path,
    client_mcp: &[config::McpServerConfig],
) -> Result<(), HarnessError> {
    // Also covers workspace-edit preview and apply, which run without an engine.
    if let Some(context) = &loaded.config.agent.context {
        context.check_paths(loaded, Some(workspace), !client_mcp.is_empty())?;
    }
    // Offline previews must observe the same skill boundaries as the
    // engine, including the original grant when the selection is narrower.
    let cfg = &loaded.config;
    if !cfg.skills.roots.is_empty() && cfg.skills.approval != policy::ApprovalMode::Deny {
        let roots = cfg.skills.paths(&loaded.config_dir);
        let grant = cfg.grants.workspace.as_deref().unwrap_or(workspace);
        skills::refuse_overlap(&roots, &[grant, workspace])?;
    }
    let overlaps = workspace_overlaps_home(workspace, home);
    let config_files = std::iter::once(loaded.config_file.clone())
        .chain(
            loaded
                .config
                .agent
                .instructions_files
                .iter()
                .map(|p| loaded.config_dir.join(p)),
        )
        .chain(
            loaded
                .config
                .mcp_servers
                .iter()
                .chain(client_mcp)
                .filter_map(|m| m.ca_file.as_ref())
                .map(|p| loaded.config_dir.join(p)),
        );
    if overlaps
        || definition_root(loaded).is_some_and(|root| workspace_overlaps_root(workspace, &root))
        || config_files
            .flat_map(|path| protected_forms(&path))
            .any(|path| path.starts_with(workspace))
    {
        return Err(HarnessError::Config(
            "read_batch requires a workspace disjoint from the harness home and control files"
                .into(),
        ));
    }
    Ok(())
}

/// Q1 guard. When `run_command` is granted, nothing a command may write (the
/// effective workspace, and for `landlock` the `[commands].writable` roots)
/// may cover the harness's own controlling state:
/// * directories `--home` (journals, locks), every `[skills].roots` entry, and
///   the `teammates` root for pinned worker or peer definitions:
///   refused if one contains the other in either direction;
/// * files: the config file, `[agent].instructions_files` and MCP `ca_file`s:
///   refused if inside a writable root.
///
/// Compared after resolving symlinks (and also by the name as written, which
/// a writable parent could replace), so an alias cannot hide an overlap. A
/// config file BESIDE the workspace is fine. Hard links are not detected. This
/// does not confine `sandbox = "none"` commands, which can write anywhere the
/// user can; it only refuses to hand them the harness state as their workspace.
pub fn check_command_authority(
    loaded: &config::Loaded,
    home: &Path,
    workspace: Option<&Path>,
) -> Result<(), HarnessError> {
    let cfg = &loaded.config;
    cfg.check_a2a_read_command_sandbox()?;
    if !cfg.grants_commands() {
        return Ok(());
    }
    if let Some(context) = &cfg.agent.context {
        context.check_paths(loaded, workspace, false)?;
    }
    let mut roots: Vec<(String, PathBuf)> = vec![];
    if let Some(w) = workspace
        .map(Path::to_path_buf)
        .or_else(|| cfg.grants.workspace.clone())
    {
        roots.push(("the workspace".into(), resolved(&w)));
    }
    if let Some(c) = &cfg.commands {
        if c.mode() == config::SandboxMode::Landlock {
            for w in &c.writable {
                let p = if w.is_absolute() {
                    w.clone()
                } else {
                    loaded.config_dir.join(w)
                };
                roots.push((format!("[commands].writable {}", w.display()), resolved(&p)));
            }
        }
    }
    let mut dirs: Vec<(String, &Path)> = vec![("the harness home (--home)".into(), home)];
    let skill_roots = cfg.skills.paths(&loaded.config_dir);
    for r in &skill_roots {
        dirs.push((format!("skills root {}", r.display()), r));
    }
    let role_root = definition_root(loaded);
    if let Some(root) = &role_root {
        dirs.push(("agent and A2A role definitions".into(), root));
    }
    let mut files: Vec<(String, PathBuf)> =
        vec![("the config file".into(), loaded.config_file.clone())];
    for f in &cfg.agent.instructions_files {
        files.push((
            format!("instructions file {}", f.display()),
            loaded.config_dir.join(f),
        ));
    }
    for m in &cfg.mcp_servers {
        if let Some(ca) = &m.ca_file {
            files.push((
                format!("ca_file of mcp server `{}`", m.name),
                loaded.config_dir.join(ca),
            ));
        }
    }
    if let Some(memory) = &cfg.memory {
        if cfg
            .grants
            .tools
            .iter()
            .any(|tool| tool == tools::local_memory::NAME)
        {
            files.push(("memory source".into(), memory.path(&loaded.config_dir)));
        }
    }
    let refuse = |what: &str, wname: &str, w: &Path| {
        HarnessError::Config(format!(
            "run_command: {wname} ({}) would let commands write {what}; refused so a command cannot rewrite the harness's own state or configuration. Use a workspace/writable directory disjoint from it",
            w.display()
        ))
    };
    // QB1: hard links. A second name for a protected file defeats every path
    // comparison above; refuse any protected file with more than one link
    // (fstat on an opened descriptor; the consumers re-check on the
    // descriptors they read/append through). Links made later: not detected.
    // Admission is FAIL CLOSED: anything that exists but cannot be verified
    // (unreadable/unlistable, stat failure) refuses; only absence is benign.
    // Files are inspected without being read (a write-only file is checked).
    for (what, f) in &files {
        config::admit_single_link_path(f, what)
            .map_err(|m| HarnessError::Config(format!("run_command: {m}")))?;
    }
    match journal::linked_session_files(home) {
        Ok(v) => {
            if let Some(j) = v.first() {
                return Err(HarnessError::Config(format!(
                    "run_command: harness session file {} has more than one hard link; with run_command granted every protected harness file must have exactly one (another name for it, e.g. inside a command workspace, would let a command rewrite it). Remove the extra hard link (or copy the file)",
                    j.display()
                )));
            }
        }
        Err(m) => {
            return Err(HarnessError::Config(format!(
                "run_command: {m}; with run_command granted the harness state must be verifiable (fail closed)"
            )))
        }
    }
    if cfg.skills.approval != policy::ApprovalMode::Deny {
        skill_admission(&skills::discover_configured(
            &skill_roots,
            &cfg.limits,
            true,
            &cfg.skills,
        )?)?;
    }
    for (wname, w) in &roots {
        for (what, d) in &dirs {
            for p in protected_forms(d) {
                if p.starts_with(w) || w.starts_with(&p) {
                    return Err(refuse(&format!("{what} ({})", p.display()), wname, w));
                }
            }
        }
        for (what, f) in &files {
            for p in protected_forms(f) {
                if p.starts_with(w) {
                    return Err(refuse(&format!("{what} ({})", p.display()), wname, w));
                }
            }
        }
    }
    Ok(())
}

/// Refuse a skill set (with `require_single_link`) that has a hard-linked or
/// unverifiable file.
fn skill_admission(set: &skills::SkillSet) -> Result<(), HarnessError> {
    if let Some(f) = set.hard_linked.first() {
        return Err(HarnessError::Config(format!(
            "run_command: skill file {f} has more than one hard link; with run_command granted every protected harness file must have exactly one (another name for it, e.g. inside a command workspace, would let a command rewrite it). Remove the extra hard link (or copy the file)"
        )));
    }
    if let Some(u) = set.unverifiable.first() {
        return Err(HarnessError::Config(format!(
            "run_command: skill path {u} cannot be verified; with run_command granted the skill files must be verifiable (fail closed)"
        )));
    }
    Ok(())
}

/// The `run_command` tool for an effective workspace. For `sandbox =
/// "landlock"` the ruleset is built now and any failure (no Landlock, ABI too
/// old, a declared writable path missing) refuses the engine: fail closed.
fn command_tool(
    loaded: &config::Loaded,
    ws: Arc<tools::Workspace>,
) -> Result<tools::RunCommand, HarnessError> {
    let cfg = &loaded.config;
    let mut cc = cfg
        .commands
        .clone()
        .ok_or_else(|| HarnessError::Config("run_command requires a [commands] table".into()))?;
    cc.writable = cc
        .writable
        .iter()
        .map(|p| {
            let p = if p.is_absolute() {
                p.clone()
            } else {
                loaded.config_dir.join(p)
            };
            p.canonicalize().map_err(|e| {
                HarnessError::Config(format!(
                    "[commands].writable {} is not usable: {e}",
                    p.display()
                ))
            })
        })
        .collect::<Result<_, _>>()?;
    let ruleset = match cc.mode() {
        config::SandboxMode::None => None,
        config::SandboxMode::Landlock => {
            let mut dirs: Vec<&Path> = vec![ws.root()];
            dirs.extend(cc.writable.iter().map(PathBuf::as_path));
            Some(Arc::new(
                sandbox::Ruleset::new(&dirs, !cc.network)
                    .map_err(|e| HarnessError::SandboxUnavailable(e.to_string()))?,
            ))
        }
    };
    let command = tools::RunCommand::new(ws, cc, ruleset, cfg.limits.tool_output_max_bytes);
    Ok(match cfg.trusted_launch {
        Some(launch) => command.with_trusted_launch(launch),
        None => command,
    })
}

pub mod workspace_checkpoint;
pub mod workspace_edit;
