//! Opt-in read-only-on-attachment policy, distinct from ordinary ACP controls.
use super::{invalid_params, s, Shared};
use crate::config::AcpConfig;
use crate::instructions::sha256_hex;
use crate::policy::ApprovalMode;
use crate::tools::{Effect, ToolRegistry};
use crate::Engine;
use agent_client_protocol as acp;

const PIN: &str = "acp_planning:v1:";

impl Shared {
    /// Admission happens before creating a journal or starting MCP. A profile
    /// requiring additional effects cannot partially run in this mode.
    pub(super) fn check_planning_profile(&self, client: &[s::McpServer]) -> Result<(), acp::Error> {
        let cfg = &self.loaded.config;
        if !cfg.acp.planning_mode {
            return Ok(());
        }
        if self.stdio_config_options.get() != Some(&true) {
            return Err(invalid_params(
                "acp.planning_mode requires a local stdio client advertising session.configOptions",
            ));
        }
        // Profile loading resolves plugin pins into mcp_servers.
        if !client.is_empty()
            || !cfg.mcp_servers.is_empty()
            || cfg.goal.is_some()
            || cfg.delegation.as_ref().is_some_and(|d| d.enabled)
            || cfg
                .hooks
                .before_stop
                .as_ref()
                .is_some_and(|hook| hook.enabled)
        {
            return Err(invalid_params(
                "acp.planning_mode is incompatible with MCP, plugins, goals, \
                 delegation and before_stop checks",
            ));
        }
        Ok(())
    }
}

/// Pin the opt-in and the full configured approval policy for both modes.
/// Keep all other pins. The marker is never registered as a tool. Older
/// agents and ordinary profiles must fail their existing grants checks.
pub(super) fn pin(engine: &mut Engine, cfg: &AcpConfig) {
    let approvals: Vec<_> = engine
        .policy
        .granted_tools
        .iter()
        .map(|name| {
            let effect = engine
                .registry
                .get(name)
                .map_or(Effect::Unknown, |tool| tool.effect());
            (
                name,
                effect.as_str(),
                engine.policy.effective_approval(name, effect).as_str(),
            )
        })
        .collect();
    let identity = serde_json::to_vec(&(
        approvals,
        &cfg.model_choices,
        cfg.local_skill_picker,
        cfg.steering,
        cfg.operator_questions,
    ))
    .expect("serializing ACP planning permissions");
    engine
        .grants
        .tools
        .push(format!("{PIN}{}", sha256_hex(&identity)));
    engine.grants.tools.sort();
}

/// GrantsChanged carries printable grant descriptions. Use the quoted pin
/// only to choose editor guidance after the actual grants check has failed.
pub(super) fn describes_planning(session: &str, config: &str) -> bool {
    let quoted = format!("\"{PIN}");
    session.contains(&quoted) || config.contains(&quoted)
}

/// Narrow both execution and discovery on the fresh per-turn engine only.
/// The durable identity and the remaining tools' approval floors stay intact.
pub(super) fn restrict(engine: &mut Engine) -> Result<(), acp::Error> {
    let mut reads = ToolRegistry::empty();
    for name in ["read_file", "list_dir", "search_files"] {
        if let Some(tool) = engine.registry.get(name) {
            if tool.effect() == Effect::ReadOnly
                && engine.policy.authorize_tool(name).is_ok()
                && engine.policy.effective_approval(name, tool.effect()) != ApprovalMode::Deny
            {
                reads.register(tool);
            }
        }
    }
    engine
        .policy
        .granted_tools
        .retain(|name| reads.get(name).is_some());
    engine.registry = reads;
    engine.jobs = None;
    if let Some(skills) = engine.skills.take() {
        // Remove exactly the generated catalog. The instruction pin can
        // include private metadata and must never become a model prompt.
        let base = engine
            .system_prompt
            .strip_suffix(&skills.catalog())
            .ok_or_else(|| invalid_params("Unable to isolate the Plan instructions"))?;
        engine.system_prompt.truncate(base.len());
    }
    engine.system_prompt.push_str(
        "\n\n[Harness Plan mode] Inspect the available context, explain your findings and \
         propose next steps. Only the offered workspace reads are available. Do not attempt \
         changes or claim to have made them.",
    );
    Ok(())
}
