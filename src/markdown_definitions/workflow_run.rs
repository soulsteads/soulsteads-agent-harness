//! Foreground orchestration of a bounded linear workflow.

mod durable;
pub use durable::{workflow_status, DurableWorkflow};

use super::{
    inspect_workflow,
    source::{ReadSet, Source},
    valid_id,
    workflow::{MAX_STEPS, MAX_STEP_GATES},
    InspectionError,
};
use crate::{
    build_workflow_engine,
    config::{Config, ProviderKind},
    instructions::sha256_hex,
    RunStatus,
};
use serde::Serialize;
use std::{collections::BTreeMap, path::Path, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const MAX_BINDINGS: usize = MAX_STEPS * MAX_STEP_GATES;
const MAX_LITERAL_BYTES: usize = 256;
const MAX_ARTIFACT_PATH_BYTES: usize = 256;
const MAX_ARTIFACT_PATH_COMPONENTS: usize = 8;

#[derive(Serialize)]
pub struct WorkflowRun {
    verification: &'static str,
    route_sha256: Option<String>,
    status: &'static str,
    reason: Option<&'static str>,
    steps: Vec<StepResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_step: Option<Option<usize>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_actor: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending: Option<crate::journal::workflows::StepReservation>,
}

impl WorkflowRun {
    pub fn completed(&self) -> bool {
        self.status == "completed"
    }

    pub fn accepted_checkpoint(&self) -> bool {
        self.status == "ready" && self.reason.is_none()
    }
}

#[derive(Serialize)]
struct StepResult {
    relative_path: String,
    session_id: String,
    run_id: String,
    run_status: RunStatus,
    gates: Vec<GateResult>,
}

#[derive(Serialize)]
struct GateResult {
    name: String,
    status: &'static str,
}

pub async fn run_workflow(
    root: &Path,
    route_sha256: &str,
    expect: &[String],
    config: Option<&Path>,
    home: &Path,
    cancel: CancellationToken,
) -> WorkflowRun {
    run_workflow_with_gates(
        root,
        route_sha256,
        WorkflowGates {
            replies: expect,
            json_replies: &[],
            artifact_root: None,
            artifacts: &[],
        },
        config,
        home,
        cancel,
    )
    .await
}

/// Operator gate bindings for a foreground workflow. Markdown supplies only names.
pub struct WorkflowGates<'a> {
    pub replies: &'a [String],
    /// JSON-encoded strings allow exact checks on replies that contain newlines.
    pub json_replies: &'a [String],
    pub artifact_root: Option<&'a Path>,
    pub artifacts: &'a [String],
}

pub async fn run_workflow_with_gates(
    root: &Path,
    route_sha256: &str,
    gates: WorkflowGates<'_>,
    config: Option<&Path>,
    home: &Path,
    cancel: CancellationToken,
) -> WorkflowRun {
    let mut report = report_for(verification(&gates));
    report.reason = run(
        &mut report,
        root,
        route_sha256,
        gates,
        config,
        home,
        cancel,
        None,
    )
    .await
    .err();
    report
}

fn verification(gates: &WorkflowGates<'_>) -> crate::journal::workflows::WorkflowVerification {
    use crate::journal::workflows::WorkflowVerification::*;
    match (
        gates.replies.is_empty() && gates.json_replies.is_empty(),
        gates.artifacts.is_empty(),
    ) {
        (_, true) => Reply,
        (true, false) => Artifact,
        (false, false) => Mixed,
    }
}

fn report_for(mode: crate::journal::workflows::WorkflowVerification) -> WorkflowRun {
    use crate::journal::workflows::WorkflowVerification::*;
    WorkflowRun {
        verification: match mode {
            Reply => "reply_contract_only",
            Artifact => "local_artifact_contract_only",
            Mixed => "reply_and_local_artifact_contracts",
        },
        route_sha256: None,
        status: "refused",
        reason: None,
        steps: vec![],
        run_id: None,
        next_step: None,
        next_actor: None,
        pending: None,
    }
}

pub async fn run_durable_workflow(
    root: &Path,
    route_sha256: &str,
    gates: WorkflowGates<'_>,
    config: Option<&Path>,
    home: &Path,
    cancel: CancellationToken,
    options: DurableWorkflow<'_>,
) -> WorkflowRun {
    let mut report = report_for(verification(&gates));
    report.reason = run(
        &mut report,
        root,
        route_sha256,
        gates,
        config,
        home,
        cancel,
        Some(options),
    )
    .await
    .err();
    report
}

async fn run(
    report: &mut WorkflowRun,
    root: &Path,
    route_sha256: &str,
    gates: WorkflowGates<'_>,
    config: Option<&Path>,
    home: &Path,
    cancel: CancellationToken,
    durable: Option<DurableWorkflow<'_>>,
) -> Result<(), &'static str> {
    let mode = verification(&gates);
    if let Some(options) = &durable {
        options.validate()?;
    }
    if !valid_sha256(route_sha256) {
        return Err("invalid_route_sha256");
    }
    let bindings = parse_bindings(gates)?;
    let names: Vec<_> = bindings.keys().map(|name| (*name).to_owned()).collect();
    let route = inspect_workflow(root, &names).map_err(|error| match error {
        InspectionError::UnknownGate(_) => "missing_gate_binding",
        _ => "invalid_workflow_route",
    })?;
    if route.route_sha256 != route_sha256 {
        return Err("route_sha256_mismatch");
    }
    report.route_sha256 = Some(route.route_sha256.clone());
    if bindings.keys().any(|name| {
        !route
            .steps
            .iter()
            .any(|step| step.requires.iter().any(|gate| gate == name))
    }) {
        return Err("unused_gate_binding");
    }

    // Do not resolve installed plugin pins from the state home. Config::load
    // refuses any such pin; no workflow config may use the plugin runtime.
    let loaded = Config::load(config.ok_or("config_required")?).map_err(|_| "invalid_config")?;
    let cfg = &loaded.config;
    if cfg.provider.kind().map_err(|_| "invalid_config")? != ProviderKind::ChatCompletions
        || cfg.provider.stream == Some(true)
    {
        return Err("unsupported_provider_mode");
    }
    if cfg.grants.workspace.is_some()
        || !cfg.grants.tools.is_empty()
        || !cfg.mcp_servers.is_empty()
        || !cfg.skills.roots.is_empty()
        || cfg.goal.is_some()
        || cfg.delegation.as_ref().is_some_and(|d| d.enabled)
        || cfg.hooks.before_stop.as_ref().is_some_and(|h| h.enabled)
        || cfg.hooks.before_tool.is_configured()
        || cfg.trusted_launch.is_some()
        || cfg.commands.is_some()
        || cfg.memory.is_some()
        || cfg.a2a.enabled
        || !cfg.a2a_peers.is_empty()
        || cfg
            .provider
            .extra_body
            .as_ref()
            .is_some_and(|extra| !extra.is_empty())
        || cfg.provider.responses_encrypted_replay == Some(true)
        || cfg.limits.retry_interrupted_stream
    {
        return Err("effectful_config");
    }
    let start_clock = if durable.as_ref().is_some_and(|opts| !opts.resume) {
        Some(durable::start_clock()?)
    } else {
        None
    };
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(cfg.limits.deadline_secs))
        .ok_or("invalid_deadline")?;
    check_stop(report, &cancel, deadline)?;
    let engine = build_workflow_engine(&loaded, home, durable.is_some())
        .map_err(|_| "engine_setup_failed")?;
    if !engine.policy.granted_tools.is_empty()
        || engine.grants.workspace.is_some()
        || !engine.grants.tools.is_empty()
        || engine.mcp_expected
        || engine.mcp.is_some()
        || engine.skills.is_some()
        || engine.goal.is_some()
        || engine.goal_reviewer.is_some()
        || engine.delegation.is_some()
        || engine.jobs.is_some()
        || engine.before_stop.is_some()
        || engine.workboard.is_some()
    {
        return Err("effectful_config");
    }

    if let Some(options) = durable {
        return durable::Execution {
            options,
            config: cfg,
            engine: &engine,
            mode,
            bindings,
            route,
            cancel,
            start_clock,
        }
        .run(report)
        .await;
    }

    for step in route.steps {
        check_stop(report, &cancel, deadline)?;
        report.status = "failed";
        // No outer timeout/select: await the Engine so it can close its journal.
        let outcome = engine
            .run_workflow_turn(step.body, cancel.clone(), deadline, None)
            .await;
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(_) => {
                check_stop(report, &cancel, deadline)?;
                return Err("engine_run_failed");
            }
        };
        let complete = outcome.status == RunStatus::Completed
            && outcome.reason.is_none()
            && outcome.turns == 1
            && outcome.tool_calls == 0
            && !outcome.session_id.is_empty()
            && !outcome.run_id.is_empty();
        let run_status = outcome.status;
        let reply = outcome.final_text;
        let result = StepResult {
            relative_path: step.relative_path,
            session_id: outcome.session_id,
            run_id: outcome.run_id,
            run_status,
            gates: vec![],
        };
        report.steps.push(result);
        check_stop(report, &cancel, deadline)?;
        match run_status {
            RunStatus::Cancelled => {
                report.status = "cancelled";
                return Err("cancelled");
            }
            RunStatus::TimedOut => {
                report.status = "timed_out";
                return Err("deadline_exceeded");
            }
            _ => {}
        }
        let reply = reply
            .as_deref()
            .filter(|text| complete && !text.trim().is_empty())
            .ok_or("incomplete_turn")?;
        let (results, failed) = evaluate_gates(step.requires, &bindings, reply);
        report.steps.last_mut().expect("step just recorded").gates = results;
        check_stop(report, &cancel, deadline)?;
        if let Some(reason) = failed {
            return Err(reason);
        }
    }
    report.status = "completed";
    Ok(())
}

fn check_stop(
    report: &mut WorkflowRun,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<(), &'static str> {
    if cancel.is_cancelled() {
        report.status = "cancelled";
        Err("cancelled")
    } else if Instant::now() >= deadline {
        report.status = "timed_out";
        Err("deadline_exceeded")
    } else {
        Ok(())
    }
}

enum Gate<'a> {
    Reply(String),
    Artifact {
        root: &'a Path,
        relative: &'a Path,
        sha256: &'a str,
    },
}

fn valid_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn artifact_path(text: &str) -> bool {
    text.len() <= MAX_ARTIFACT_PATH_BYTES
        && text.split('/').count() <= MAX_ARTIFACT_PATH_COMPONENTS
        && text.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        })
}

fn parse_bindings(gates: WorkflowGates<'_>) -> Result<BTreeMap<&str, Gate<'_>>, &'static str> {
    if gates.artifacts.is_empty() && gates.artifact_root.is_some() {
        return Err("unused_artifact_root");
    }
    if !gates.artifacts.is_empty()
        && gates
            .artifact_root
            .is_none_or(|root| root.as_os_str().is_empty())
    {
        return Err("artifact_root_required");
    }
    let count = gates
        .replies
        .len()
        .saturating_add(gates.json_replies.len())
        .saturating_add(gates.artifacts.len());
    if count == 0 {
        return Err("missing_gate_binding");
    }
    if count > MAX_BINDINGS {
        return Err("too_many_gate_bindings");
    }
    let mut bindings = BTreeMap::new();
    for (binding, encoded) in gates
        .replies
        .iter()
        .map(|s| (s, false))
        .chain(gates.json_replies.iter().map(|s| (s, true)))
    {
        let (gate, value) = binding.split_once('=').ok_or("invalid_gate_binding")?;
        // A JSON string can use a six-byte escape for every decoded byte.
        if !valid_id(gate) || value.len() > MAX_LITERAL_BYTES * 6 + 2 {
            return Err("invalid_gate_binding");
        }
        let literal = if encoded {
            serde_json::from_str::<String>(value).map_err(|_| "invalid_gate_binding")?
        } else {
            value.to_owned()
        };
        if literal.len() > MAX_LITERAL_BYTES
            || literal.trim().is_empty()
            || literal.chars().any(|c| match c {
                '\n' | '\r' | '\t' => !encoded,
                '\u{2028}' | '\u{2029}' => true,
                _ => c.is_control(),
            })
        {
            return Err("invalid_gate_binding");
        }
        if bindings.insert(gate, Gate::Reply(literal)).is_some() {
            return Err("duplicate_gate_binding");
        }
    }
    if let Some(root) = gates.artifact_root {
        for binding in gates.artifacts {
            let (name, artifact) = binding.split_once('=').ok_or("invalid_artifact_binding")?;
            let (path, sha256) = artifact.split_once('=').ok_or("invalid_artifact_binding")?;
            if !valid_id(name) || !artifact_path(path) || !valid_sha256(sha256) {
                return Err("invalid_artifact_binding");
            }
            if bindings
                .insert(
                    name,
                    Gate::Artifact {
                        root,
                        relative: Path::new(path),
                        sha256,
                    },
                )
                .is_some()
            {
                return Err("duplicate_gate_binding");
            }
        }
    }
    Ok(bindings)
}

fn evaluate_gates(
    names: Vec<String>,
    bindings: &BTreeMap<&str, Gate<'_>>,
    reply: &str,
) -> (Vec<GateResult>, Option<&'static str>) {
    let mut readers = ReadSet::default();
    let checks: Vec<_> = names
        .into_iter()
        .map(|name| {
            let check = match &bindings[name.as_str()] {
                Gate::Reply(literal) if reply == literal => Ok(None),
                Gate::Reply(_) => Err("reply_mismatch"),
                Gate::Artifact {
                    root,
                    relative,
                    sha256,
                } => Source::read_with(root, relative, &mut readers)
                    .map_err(|_| "artifact_unavailable")
                    .and_then(|source| {
                        if sha256_hex(source.bytes()) == *sha256 {
                            Ok(Some(source))
                        } else {
                            Err("artifact_sha256_mismatch")
                        }
                    }),
            };
            (name, check)
        })
        .collect();
    // Rebind passed artifact snapshots after collecting the whole step's gate
    // evidence, not only before other files are read. No descriptors cross an await.
    let mut first_failure = None;
    let results = checks
        .into_iter()
        .map(|(name, check)| {
            let error = check
                .and_then(|source| match source {
                    Some(source) => source.recheck().map_err(|_| "artifact_unavailable"),
                    None => Ok(()),
                })
                .err();
            first_failure = first_failure.or(error);
            GateResult {
                name,
                status: if error.is_none() { "passed" } else { "failed" },
            }
        })
        .collect();
    (results, first_failure)
}
