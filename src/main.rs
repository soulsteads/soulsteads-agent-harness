mod agent_report;
mod background_cli;
mod goal_follow;
mod operator_goal;
mod operator_stats;
mod operator_watch;
mod parallel_review;
mod session_catalog;
#[cfg(target_os = "linux")]
mod supervised_goal;
mod worker_cli;

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;
use soulsteads_harness::config::{Config, MAX_INLINE_FILE_BYTES};
use soulsteads_harness::events::{EventSink, JsonlSink};
use soulsteads_harness::interactive::{terminal_safe, TextSink, TtyApprover};
use soulsteads_harness::journal::observation;
use soulsteads_harness::journal::{derive_runs, SessionStore};
use soulsteads_harness::mcp::{validate_inline_upload_cli_config, InlineUploadRequest, McpHost};
use soulsteads_harness::policy::{ApproveAll, Approver, DenyAsk};
use soulsteads_harness::provider::OfflineIdentity;
use soulsteads_harness::usage::{
    ModelFailureCoverage, ResponseCoverage, RunUsageCoverage, SessionUsage,
};
use soulsteads_harness::{
    build_engine, build_engine_with, connect_mcp, connect_selected_operator_mcp,
    permitted_workspace, selected_operator_mcp_config, Engine, EngineOptions, HarnessError,
    RunRequest, RunStatus,
};
mod chat_input;
#[rustfmt::skip]
#[path = "../vendor/soulsteads-platform/config_cli.rs"]
#[allow(dead_code)]
mod config_cli;
#[rustfmt::skip]
#[allow(dead_code)]
#[path = "../vendor/soulsteads-platform/config_postgres.rs"]
mod config_postgres;
#[rustfmt::skip]
#[allow(dead_code)]
#[path = "../vendor/soulsteads-platform/config_sqlite.rs"]
mod config_sqlite;
#[rustfmt::skip]
#[allow(unused_imports)]
#[path = "../vendor/soulsteads-platform/config_store.rs"]
mod config_store;
#[rustfmt::skip]
#[path = "../vendor/soulsteads-platform/database.rs"]
#[allow(dead_code)]
mod database;
#[rustfmt::skip]
#[path = "../vendor/soulsteads-platform/product_settings.rs"]
#[allow(dead_code)]
mod product_settings;
mod settings_storage;
#[rustfmt::skip]
#[path = "../vendor/soulsteads-platform/strict_json.rs"]
#[allow(dead_code)]
mod strict_json;
mod terminal_config;
mod terminal_ui;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[derive(PartialEq, Eq)]
enum GoalStatusView {
    Json(serde_json::Value),
    Human {
        goal: soulsteads_harness::journal::goals::Progress,
        last_check: Option<u128>,
        reviewer_observed_at: Option<u128>,
        recorded_open_run: bool,
    },
}

// Use only typed local goal state. A recorded open run is not an owner probe,
// and an absent open run cannot guarantee that the writer lock will be free.
fn human_goal_status(
    session: &str,
    goal: &soulsteads_harness::journal::goals::Progress,
    last_check: Option<u128>,
    reviewer_observed_at: Option<u128>,
    recorded_open_run: bool,
) -> String {
    use soulsteads_harness::journal::goals::{Disposition, Reason};
    let disposition = match goal.disposition {
        Disposition::Runnable => "Runnable",
        Disposition::Waiting => "Waiting",
        Disposition::Blocked => "Blocked",
        Disposition::Cancelled => "Cancelled",
        Disposition::Verified => "Verified",
    };
    let reason = match goal.reason {
        Some(Reason::IndependentReview) => "independent review is pending",
        Some(Reason::ReviewerPending) => "waiting on the A2A reviewer",
        Some(Reason::ReviewerChanged) => "the original A2A reviewer binding could not be confirmed",
        Some(Reason::ReviewerStopped) => "the A2A reviewer stopped without completing the review",
        Some(Reason::ReviewerReadbackUnavailable) => {
            "no valid A2A reviewer observation is available"
        }
        Some(Reason::NoActionableWork) => "no eligible work is ready",
        Some(Reason::PermissionRequired) => "an operation needs permission",
        Some(Reason::ReadbackUnavailable) => "no fresh valid Workboard evidence",
        Some(Reason::UnknownEffect) => "a previous operation has unknown effects",
        Some(Reason::CumulativeLimit) => "the goal's cumulative limit was reached",
        Some(Reason::InconclusiveReply) => "the last model reply was inconclusive",
        Some(Reason::Cancelled) => "the operator cancelled this goal",
        Some(Reason::Verified) => "independent completion evidence was recorded",
        Some(Reason::ExecutionStopped) => "execution stopped",
        None => "no stop reason recorded",
    };
    let check = last_check.map_or_else(
        || "none recorded".into(),
        |ms| {
            let ago = soulsteads_harness::events::now_ms().saturating_sub(ms) / 1000;
            format!("{ago}s ago (Unix ms {ms})")
        },
    );
    let cancellation = if goal.disposition == Disposition::Verified {
        "unavailable: already verified"
    } else if goal.disposition == Disposition::Cancelled {
        "already cancelled"
    } else if recorded_open_run {
        "unknown: an open run is recorded; owner liveness was not checked"
    } else {
        "eligible if inactive; cancel-goal checks the writer lock"
    };
    let (summary, reviewer_readback) = match &goal.reviewer {
        Some(reviewer) => {
            let observed = match (reviewer.last_state.as_deref(), reviewer_observed_at) {
                (Some(state), Some(ms)) => format!("{state} at Unix ms {ms}"),
                _ => "none recorded".into(),
            };
            (
                format!("{disposition}. Stored goal reason: {reason}"),
                format!(
                    "\nLast exact A2A reviewer observation (not Workboard approval): {observed}."
                ),
            )
        }
        None => (format!("{disposition}: {reason}"), String::new()),
    };
    format!(
        "Goal {} (session {}, revision {})\n{summary}.\nLast recorded check (may not have reached Workboard): {}.{reviewer_readback}\nBudget remaining: {} model requests, {} tool calls.\nCancellation: {}.",
        terminal_safe(&goal.binding.goal_id, false),
        terminal_safe(session, false),
        goal.revision,
        check,
        goal.binding.max_requests.saturating_sub(goal.requests_reserved),
        goal.binding.max_tools.saturating_sub(goal.tools_reserved),
        cancellation,
    )
}

#[derive(Parser)]
#[command(
    name = "soulsteads-harness",
    version,
    about = "Run model sessions in a local workspace with explicitly granted tools",
    after_help = "Next: follow the read-only task in README.md, then see Inspect and recover for session review."
)]
struct Cli {
    /// Agent config (TOML). An explicit path always takes precedence.
    #[arg(long, short, global = true, env = "SOULSTEADS_HARNESS_CONFIG")]
    config: Option<PathBuf>,
    /// Data home for per-agent sessions.
    #[arg(long, global = true, env = "SOULSTEADS_HARNESS_HOME")]
    home: Option<PathBuf>,
    /// Select system configuration and persistent data defaults (no service is installed).
    #[arg(long, global = true)]
    system: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Jsonl,
    Text,
}

#[derive(Clone, Copy, ValueEnum)]
enum GoalStatusFormat {
    Json,
    Text,
    Html,
}

#[derive(Clone, Copy, ValueEnum)]
enum ObservedEvent {
    ToolResult,
    RunFinished,
}

#[derive(Clone, Copy, ValueEnum)]
enum OAuthCredentialCommand {
    Enroll,
    Refresh,
    Revoke,
    Probe,
}

#[derive(Subcommand)]
enum WorkspaceCheckpointCmd {
    /// Capture existing files; does not include Git history or remote effects.
    Create {
        #[arg(long)]
        workspace: PathBuf,
        #[arg(long = "path", required = true)]
        paths: Vec<PathBuf>,
    },
    /// Preview by default. Apply only with the exact plan token from a preview.
    Restore {
        #[arg(long)]
        workspace: PathBuf,
        checkpoint: String,
        #[arg(long, value_name = "PLAN_TOKEN")]
        apply_plan: Option<String>,
    },
}

#[derive(Subcommand)]
enum WorkspaceEditCmd {
    /// Inspect exact replacements and print a confirmation code.
    Preview {
        /// JSON edit request file, or - for stdin.
        #[arg(long)]
        edits: PathBuf,
        /// Narrow the configured workspace to this directory.
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Apply the exact review. Any changed input requires another preview.
    Apply {
        #[arg(long)]
        edits: PathBuf,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        confirm: String,
    },
    /// Review the inverse of a completed edit. Pass its confirmation to apply.
    Revert {
        /// Recovery ID from the edit result.
        id: String,
        /// The same effective workspace used for the edit.
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Confirmation code from the revert preview.
        #[arg(long)]
        confirm: Option<String>,
    },
    /// List reviewed edit batches by recorded user turn.
    History {
        /// Session ID from chat, run or sessions.
        session: String,
        /// Select one exact run instead of the recent history.
        #[arg(long)]
        run: Option<String>,
        /// The effective workspace used for the selected turns.
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Review an inverse from one turn. Pass its confirmation to apply.
    Turn {
        session: String,
        run: String,
        /// Original or revision recovery ID shown by workspace-edit history.
        edit: String,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// List recovery records or compare one against the workspace.
    Recover {
        id: Option<String>,
        /// Print this reviewed path's original text as a JSON string.
        #[arg(long, requires = "id")]
        original: Option<String>,
    },
}

#[derive(Subcommand)]
enum TeammatesCmd {
    /// Inspect an AGENT.yaml identity or compatible AGENT.md without running it.
    Inspect {
        /// Explicit directory containing teammate role directories.
        #[arg(long)]
        root: PathBuf,
        /// Choose one definition if both files exist.
        #[arg(long, value_enum)]
        format: Option<soulsteads_harness::markdown_definitions::AgentFormat>,
        /// Exact role directory name (1–64 ASCII a-z, 0-9, _ or -).
        #[arg(allow_hyphen_values = true)]
        role: String,
    },
}

#[derive(Subcommand)]
enum WorkflowsCmd {
    /// Check a v1 route and report its steps, gates and reviewed hashes.
    Inspect {
        /// Directory containing exactly one WORKFLOW.md or WORKFLOW.yaml.
        #[arg(long)]
        root: PathBuf,
        /// Recognize this gate ID for static checks only (repeat as needed).
        #[arg(long, value_name = "ID", allow_hyphen_values = true, num_args = 1)]
        known_gate: Vec<String>,
    },
    /// Run 1 to 32 pinned, tool-less steps with reply or local artifact checks.
    Run {
        #[command(flatten)]
        inputs: WorkflowInputs,
        /// Opt into a durable run using a new canonical UUIDv4.
        #[arg(long)]
        run_id: Option<String>,
        /// Return after N verified steps; requires a durable run.
        #[arg(long, requires = "run_id")]
        stop_after: Option<usize>,
    },
    /// Continue an existing durable run, without retrying an unresolved step.
    Resume {
        #[command(flatten)]
        inputs: WorkflowInputs,
        #[arg(long)]
        run_id: String,
        /// Return after N further verified steps.
        #[arg(long)]
        stop_after: Option<usize>,
    },
    /// Inspect a durable run without loading config or changing state.
    Status {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        run_id: String,
    },
}

#[derive(clap::Args)]
struct WorkflowInputs {
    /// Directory containing exactly one WORKFLOW.md or WORKFLOW.yaml.
    #[arg(long)]
    root: PathBuf,
    /// Reviewed route_sha256 from workflows inspect.
    #[arg(long)]
    route_sha256: String,
    /// Bind an exact reply to a required gate (repeat for each gate).
    #[arg(
        long,
        value_name = "GATE=LITERAL",
        num_args = 1,
        allow_hyphen_values = true
    )]
    expect: Vec<String>,
    /// Bind an exact reply encoded as a JSON string, including escaped newlines.
    #[arg(
        long,
        value_name = "GATE=JSON_STRING",
        num_args = 1,
        allow_hyphen_values = true
    )]
    expect_json: Vec<String>,
    /// Explicit directory containing all artifacts used by this run.
    #[arg(long)]
    artifact_root: Option<PathBuf>,
    /// Bind a gate to an artifact's relative path and reviewed SHA-256.
    #[arg(
        long,
        value_name = "GATE=PATH=SHA256",
        num_args = 1,
        allow_hyphen_values = true
    )]
    expect_artifact: Vec<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Review exact replacements across existing workspace files.
    WorkspaceEdit {
        #[command(subcommand)]
        cmd: WorkspaceEditCmd,
    },
    /// Configure terminal display preferences or review their storage.
    Settings {
        #[command(subcommand)]
        cmd: settings_storage::Command,
    },
    /// Inspect explicitly selected local teammate definitions offline.
    Teammates {
        #[command(subcommand)]
        cmd: TeammatesCmd,
    },
    /// Inspect local workflow routes or run a pinned linear workflow.
    Workflows {
        #[command(subcommand)]
        cmd: WorkflowsCmd,
    },
    /// Checkpoint explicitly selected local file contents, or preview a restore.
    WorkspaceCheckpoint {
        #[command(subcommand)]
        cmd: WorkspaceCheckpointCmd,
    },
    /// Check pinned MCP OAuth metadata and optionally an existing token binding.
    McpOauthQualify {
        /// TOML file with the exact operator-approved URLs and scopes.
        #[arg(long)]
        pins: PathBuf,
        /// Optional dedicated certificate authority for both HTTPS metadata origins.
        #[arg(long)]
        ca_file: Option<PathBuf>,
        /// Owner-only file containing an access token already obtained from this issuer.
        #[arg(long, requires = "introspection_bearer_file")]
        access_token_file: Option<PathBuf>,
        /// Owner-only file with a separate credential for the issuer introspection endpoint.
        #[arg(long)]
        introspection_bearer_file: Option<PathBuf>,
        /// Open an authorization transaction; manually visit the displayed issuer link.
        #[arg(
            long,
            requires = "introspection_bearer_file",
            conflicts_with = "access_token_file"
        )]
        authorize: bool,
        /// Explicitly manage one private encrypted slot (never used by automatic routes).
        #[arg(long, value_enum, conflicts_with_all = ["authorize", "access_token_file"], requires_all = ["credential_slot", "vault_key_file", "introspection_bearer_file", "ca_file"])]
        credential_action: Option<OAuthCredentialCommand>,
        #[arg(long, requires = "credential_action")]
        credential_slot: Option<String>,
        #[arg(long, requires = "credential_action")]
        vault_key_file: Option<PathBuf>,
        /// Exact separately pinned closed-world read-only tool. No input arguments.
        #[arg(long, requires = "credential_action")]
        probe_tool: Option<String>,
    },
    /// Install or inspect a local MCP plugin manifest without activating it.
    Plugin {
        #[command(subcommand)]
        cmd: PluginCmd,
    },
    /// Read-only inspection of explicitly opted-in Skills-over-MCP catalogs.
    #[command(name = "mcp-skills")]
    McpSkills {
        #[command(subcommand)]
        cmd: McpSkillsCmd,
    },
    /// Experimental operator-only one-shot x-mcp-file upload. Reads bytes only
    /// from stdin; never accepts a path, filename, URL, or destination.
    #[command(name = "mcp-upload")]
    McpUpload {
        #[arg(long)]
        origin: String,
        #[arg(long)]
        tool: String,
        #[arg(long)]
        argument: String,
        #[arg(long = "mime-type")]
        mime_type: String,
        /// Approve the explicitly configured tool when its policy is `ask`.
        #[arg(long = "approve-ask", conflicts_with = "ask_tty")]
        approve_ask: bool,
        /// Prompt on the controlling terminal when policy is `ask`.
        #[arg(long = "ask-tty")]
        ask_tty: bool,
    },
    /// Preview a local workspace excerpt and its destination without sending it.
    Excerpt {
        /// Workspace-relative PATH:START-END (inclusive, numbered from 1).
        range: String,
        #[command(flatten)]
        sel: Selection,
    },
    /// Run an agent in the background and return later to review or cancel.
    Background {
        #[command(subcommand)]
        cmd: background_cli::Command,
    },
    /// Run a task (new session, or resume with --session).
    Run {
        /// Task text, or `-` to read stdin.
        #[arg(required_unless_present = "resume_goal")]
        task: Option<String>,
        /// Resume an exact local artifact goal without a new task prompt.
        #[arg(long, requires = "session", conflicts_with_all = ["task", "wait_for_review", "image", "approve_ask", "ask_tty", "ack", "allow_instruction_change", "allow_grants_change", "model", "workspace", "remote_skill_origin", "remote_skill_uri"])]
        resume_goal: bool,
        #[arg(long)]
        session: Option<String>,
        /// Reattach to this goal's foreground review wait with an empty task.
        #[arg(long, requires = "session", conflicts_with_all = ["ack", "allow_instruction_change", "allow_grants_change", "approve_ask", "image"])]
        wait_for_review: bool,
        /// Linux only: recover one clean Workboard review wait if its owner crashes. Stop the supervisor with Ctrl-C or SIGTERM.
        #[arg(long, conflicts_with_all = ["session", "wait_for_review", "ack", "allow_instruction_change", "allow_grants_change", "approve_ask", "ask_tty", "image", "remote_skill_origin", "remote_skill_uri"])]
        recover_once: bool,
        /// Acknowledge an interrupted tool attempt by attempt id (see `show`);
        /// recorded as uncertain, never replayed.
        #[arg(long = "ack-interrupted")]
        ack: Vec<String>,
        /// Resume although the agent instructions differ from the session's
        /// (the change is journaled and emitted).
        #[arg(long = "allow-instruction-change")]
        allow_instruction_change: bool,
        /// Resume although the workspace/tool grants differ from the ones the
        /// session recorded (the change is journaled and emitted).
        #[arg(long = "allow-grants-change")]
        allow_grants_change: bool,
        /// Approve every tool whose approval mode is `ask`. Without this flag
        /// (or `--ask-tty`) `ask` tools are DENIED.
        #[arg(long = "approve-ask", conflicts_with = "ask_tty")]
        approve_ask: bool,
        /// Ask on the controlling terminal for each `ask` tool (no terminal =
        /// denied).
        #[arg(long = "ask-tty")]
        ask_tty: bool,
        /// Attach an image file to the task message (repeatable). PNG, JPEG, GIF
        /// or WebP, decided by content. Needs `provider.vision = true`; bounded by
        /// `limits.max_image_bytes` and `limits.max_images_per_message`. Refused
        /// (nothing written, nothing sent) if unsupported; never dropped.
        #[arg(long = "image")]
        image: Vec<PathBuf>,
        /// Attach a reviewed PATH:START-END as untrusted text. Preview with excerpt.
        #[arg(long, requires = "confirm_excerpt", conflicts_with_all = ["resume_goal", "wait_for_review", "recover_once", "remote_skill_origin", "remote_skill_uri"])]
        attach: Option<String>,
        /// Confirmation from excerpt for these bytes, workspace, agent and model.
        #[arg(long, requires = "attach")]
        confirm_excerpt: Option<String>,
        /// Select one configured local skill for this turn. Requires effective
        /// approval allow for skill_activate, including on --session resumes.
        #[arg(
            long,
            value_name = "NAME",
            conflicts_with_all = [
                "resume_goal", "wait_for_review", "recover_once", "allow_grants_change",
                "image", "remote_skill_origin", "remote_skill_uri"
            ]
        )]
        skill: Option<String>,
        /// Configured MCP server label for the one remote SKILL.md entry point to
        /// frame into this fresh run. Requires --remote-skill-uri.
        #[arg(
            long,
            requires = "remote_skill_uri",
            conflicts_with_all = ["session", "ack", "allow_instruction_change", "allow_grants_change", "image"]
        )]
        remote_skill_origin: Option<String>,
        /// Exact SKILL.md URI served by --remote-skill-origin. Remote skill
        /// content is framed only for this run and is not journaled or resumable.
        #[arg(
            long,
            requires = "remote_skill_origin",
            conflicts_with_all = ["session", "ack", "allow_instruction_change", "allow_grants_change", "image"]
        )]
        remote_skill_uri: Option<String>,
        #[command(flatten)]
        sel: Selection,
        #[arg(long, value_enum, default_value = "jsonl")]
        format: Format,
    },
    #[cfg(target_os = "linux")]
    #[command(name = "__goal-owner", hide = true)]
    GoalOwner {
        session: String,
        #[command(flatten)]
        sel: Selection,
        #[arg(long, value_enum)]
        format: Format,
    },
    /// Interactive multi-turn session on the terminal: each input line is one
    /// turn of the same session (new, or `--session` to continue). Tool
    /// progress on stderr, answers on stdout; `ask` tools are approved at the
    /// terminal (`/dev/tty`). Ctrl-C cancels the current turn; at the prompt it
    /// exits. Use /help to see chat commands. In the full-screen terminal,
    /// /sessions browses saved sessions, /new starts a fresh chat, and
    /// /model reviews a saved model profile.
    Chat {
        /// Open the full-screen terminal interface (requires an interactive terminal).
        #[arg(long)]
        tui: bool,
        #[arg(long)]
        session: Option<String>,
        /// Approve every `ask` tool without prompting.
        #[arg(long = "approve-ask")]
        approve_ask: bool,
        #[arg(long = "allow-instruction-change")]
        allow_instruction_change: bool,
        #[arg(long = "allow-grants-change")]
        allow_grants_change: bool,
        #[command(flatten)]
        sel: Selection,
    },
    /// Serve ACP over stdio, or WebSocket and Streamable HTTP on /acp.
    Acp {
        /// Bind an ACP WebSocket and HTTP listener. Requires an explicit --home and --token-file.
        #[arg(long, requires = "token_file")]
        listen: Option<std::net::SocketAddr>,
        /// Owner-only file containing the remote ACP bearer token.
        #[arg(long, requires = "listen")]
        token_file: Option<PathBuf>,
        /// PEM certificate chain. Required on non-loopback listeners.
        #[arg(long, requires_all = ["listen", "tls_key"])]
        tls_cert: Option<PathBuf>,
        /// Owner-only PEM private key for the certificate.
        #[arg(long, requires_all = ["listen", "tls_cert"])]
        tls_key: Option<PathBuf>,
    },
    /// Open the configured workspace in Neovim and start the CodeCompanion ACP chat.
    /// Requires the opt-in adapter described in docs/EDITORS.md.
    Neovim,
    /// Serve an A2A agent or read a known task from a configured peer.
    A2a {
        #[command(subcommand)]
        cmd: A2aCmd,
    },
    /// Read an exact session's durable goal state without inference or a Workboard request.
    GoalStatus {
        session: String,
        /// Stable JSON, a human-readable summary, or a self-contained HTML snapshot.
        #[arg(long, value_enum, default_value = "json")]
        format: GoalStatusFormat,
        /// Poll local metadata for up to 15 seconds, stopping on a terminal goal.
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u64).range(0..=15))]
        watch_secs: u64,
        /// Show local status and budgets in plain language.
        #[arg(long, conflicts_with = "format")]
        human: bool,
    },
    /// Compare current workspace files with a pinned independent evaluator manifest.
    VerifyArtifacts {
        /// Path to the evaluator-written v1 manifest outside the granted workspace.
        #[arg(long)]
        manifest: PathBuf,
        /// Exact lowercase SHA-256 obtained from the evaluator independently.
        #[arg(long)]
        manifest_sha256: String,
        /// Exact workspace-relative path to verify. Repeat for every expected artifact.
        #[arg(long = "artifact-path", required = true)]
        artifact_paths: Vec<String>,
    },
    /// Cancel one inactive durable goal from this agent's local state.
    CancelGoal { session: String, goal: String },
    /// Keep one existing waiting Workboard goal in the foreground.
    GoalFollow {
        /// Exact existing durable session for this agent.
        session: String,
        /// Stop waiting after this many seconds or the original goal deadline.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=300))]
        wait_seconds: u64,
        /// Optional continuation instruction supplied before waiting starts.
        #[arg(long)]
        task: Option<String>,
    },
    /// Operate one explicitly enrolled local goal worker.
    GoalWorker {
        #[command(subcommand)]
        cmd: worker_cli::Command,
    },
    /// List this agent's session IDs or manage local project conversations.
    Sessions {
        /// Narrow the configured project for a management command.
        #[arg(long, global = true)]
        workspace: Option<PathBuf>,
        #[command(subcommand)]
        cmd: Option<session_catalog::Command>,
    },
    /// Summarize recorded model usage and tool outcomes across local sessions.
    Stats(operator_stats::Args),
    /// Inspect configured peers and a session's delegation and local evidence.
    Agents {
        session: Option<String>,
        /// Read this recorded handoff once from its original peer.
        #[arg(long, requires = "session")]
        refresh: Option<String>,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Inspect current work in one local project.
    Work {
        /// Select an exact project within the configured workspace.
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Maximum number of work items.
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=100))]
        limit: u32,
        /// Print one versioned JSON report.
        #[arg(long)]
        json: bool,
    },
    /// Summarise one session journal (stable JSON on stdout). Read-only.
    Show {
        session: String,
        /// Print a bounded human-readable summary instead of JSON: run
        /// states, tool attempt / provider call ids, tool status, recorded
        /// truncation, unknown-effect warnings and typed provider/context
        /// diagnostics. No arguments, prompts or tool output.
        #[arg(long)]
        human: bool,
    },
    /// Review a completed conversation for transfer to another private model profile.
    /// A matching confirmation creates a separate child and sends nothing.
    Continue {
        session: String,
        /// Exact sibling profile name, such as alternate.toml.
        #[arg(long)]
        profile: String,
        /// Confirmation returned by the review of this session and profile.
        #[arg(long)]
        confirm: Option<String>,
        #[command(flatten)]
        sel: Selection,
    },
    /// Create a separate conversation from a stable source record. No tools,
    /// provider requests, or workspace changes. Prints lineage as JSON.
    Fork {
        session: String,
        /// One-based source journal record (inclusive). Defaults to the end.
        #[arg(long)]
        at_record: Option<usize>,
        #[command(flatten)]
        sel: Selection,
    },
    /// Evaluate a finished run's recorded approvals; never execute a tool or approve anything.
    ApprovalShadow {
        session: String,
        /// Exact run ID from `show`, as a lowercase hyphenated UUIDv4.
        #[arg(long = "run", allow_hyphen_values = true)]
        run_id: String,
    },
    /// Page through recorded tool results and run endings (metadata-only JSON).
    Observe {
        session: String,
        /// Start at 0 or continue from this journal's next_offset.
        #[arg(long, default_value_t = 0)]
        from_offset: u64,
        /// Emit a run-bound cursor and optionally resume from an earlier one.
        #[arg(long, requires = "run_id", conflicts_with_all = ["from_offset", "event"])]
        reconnectable: bool,
        /// Include recorded approval request and decision metadata (read-only).
        #[arg(long, requires = "reconnectable")]
        include_approvals: bool,
        /// Cursor JSON from last reconnectable page (also needs --run).
        #[arg(long, requires = "reconnectable")]
        cursor: Option<String>,
        /// Filter by recorded event kind. Omit to include both kinds.
        #[arg(long, value_enum)]
        event: Option<ObservedEvent>,
        /// Only include this exact run ID (a lowercase hyphenated UUIDv4).
        #[arg(long = "run", value_name = "RUN_ID", allow_hyphen_values = true)]
        run_id: Option<String>,
        /// Maximum events on one page (1-100).
        #[arg(long, default_value_t = observation::MAX_EVENTS)]
        limit: u32,
    },
    /// Export one read-only lifecycle page to an explicitly approved consumer.
    ObserveConsumer {
        /// Private, operator-owned TOML containing the exact authorized scope.
        #[arg(long)]
        declaration: PathBuf,
        /// Cursor JSON from the previous consumer page (same declaration).
        #[arg(long)]
        cursor: Option<String>,
        /// Maximum events on one page (1-100).
        #[arg(long, default_value_t = observation::MAX_EVENTS)]
        limit: u32,
    },
    /// Watch recorded progress for one exact run. Read-only; never controls it.
    Watch {
        session: String,
        /// Exact run ID from the owning client or recorded session.
        #[arg(long = "run", value_name = "RUN_ID", allow_hyphen_values = true)]
        run_id: String,
        /// Resume from the last Reconnect cursor JSON, bound to this same run.
        #[arg(long)]
        cursor: Option<String>,
        /// Include recorded approval request and decision metadata (read-only).
        #[arg(long)]
        include_approvals: bool,
        /// Poll for newly written metadata for up to 15 seconds (0: one page).
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=15))]
        wait_secs: u8,
    },
    /// Request cancellation of one exact live run owned by this local account.
    CancelRun { session: String, run: String },
    /// Inspect this agent's delegated children/groups without model calls or writes.
    Children {
        session: String,
        /// Select one child task id (must belong to this parent).
        #[arg(long)]
        child: Option<String>,
        /// Select one group id (must belong to this parent).
        #[arg(long)]
        group: Option<String>,
        /// Include actual child assistant text and artifact snapshots.
        #[arg(long)]
        result: bool,
        /// Aggregate UTF-8 content bytes returned across all selected children.
        #[arg(long, default_value_t = 8192)]
        max_bytes: usize,
        /// Operator-selected byte-preserving copy of children_root. Recorded
        /// homes still must match the configured original children_root.
        #[arg(long)]
        snapshot_root: Option<PathBuf>,
        #[arg(long)]
        human: bool,
    },
    /// Inspect this session's background command jobs (read-only JSON): state,
    /// argv/cwd/pid, exit status, whole-stream SHA-256 and byte counts, and for
    /// a job whose outcome the harness lost, what of its process group exists
    /// now. Never signals, relaunches or writes anything.
    Jobs {
        session: String,
        /// Select jobs owned by this recorded run in the session.
        #[arg(long)]
        run: Option<String>,
        /// Select one job id.
        #[arg(long)]
        job: Option<String>,
        /// Include the recorded (bounded head+tail) output text.
        #[arg(long)]
        output: bool,
        /// Aggregate output text bytes returned across all selected jobs.
        #[arg(long, default_value_t = 8192)]
        max_bytes: usize,
    },
    /// Read-only diagnostic of the agent-facing session evidence tools. No model call.
    Evidence {
        session: String,
        #[arg(value_parser = ["session_search", "session_read"])]
        tool: String,
        /// The same bounded JSON arguments used by the native tool.
        arguments: String,
        #[arg(long)]
        allow_instruction_change: bool,
        #[arg(long)]
        allow_grants_change: bool,
    },
    /// Check profile readiness locally, with optional synthetic provider probes.
    Doctor(soulsteads_harness::operator_doctor::Args),
    /// Print declared provider capabilities and effective policy.
    Capabilities,
    /// Back up local skills and fetch approved updates for this agent.
    SkillSync {
        /// Check the configured files and policy without starting Skillstore.
        #[arg(long)]
        check: bool,
    },
    /// Queue an operator follow-up for a RUNNING session (durable inbox,
    /// delivered at the run's next safe checkpoint). Text, or `-` for stdin.
    Steer {
        session: String,
        text: String,
        /// Select a child_start handle of this parent session.
        #[arg(long)]
        child: Option<String>,
    },
    /// Read one follow-up's state from the journal and inbox.
    SteerStatus {
        session: String,
        followup_id: String,
        /// Select a child_start handle of this parent session.
        #[arg(long)]
        child: Option<String>,
    },
    /// Offline inspection of the request context.
    Context {
        #[command(subcommand)]
        cmd: ContextCmd,
    },
}

#[derive(Subcommand)]
enum ContextCmd {
    /// Explicit tool-free semantic summary (one bounded provider request).
    Compact {
        #[arg(long)]
        session: String,
        #[arg(long)]
        allow_instruction_change: bool,
        #[arg(long)]
        allow_grants_change: bool,
        #[command(flatten)]
        sel: Selection,
    },
    /// Predict whether the next run's FIRST model request (with INPUT as its
    /// message) fits `limits.max_context_bytes`, using the same session checks
    /// and request preparation as `run`. Offline and read-only: no model
    /// client, credential, network, tool, session lock or journal write.
    /// Exit 0 = fits or bound disabled, 6 = would be refused, 2/7 = the run
    /// itself would be refused first (same error as `run`).
    Preview {
        /// The next message, or `-` to read stdin.
        input: String,
        /// Existing session to continue (as `run --session`); omit for a new one.
        #[arg(long)]
        session: Option<String>,
        /// As `run --ack-interrupted`: predict the request after acknowledging.
        #[arg(long = "ack-interrupted")]
        ack: Vec<String>,
        #[arg(long = "allow-instruction-change")]
        allow_instruction_change: bool,
        #[arg(long = "allow-grants-change")]
        allow_grants_change: bool,
        #[command(flatten)]
        sel: Selection,
        /// Include the configured HTTP(S) origin, model and declared features.
        /// Omits the URL path and makes no provider request.
        #[arg(long)]
        destination: bool,
        #[arg(long, value_enum, default_value = "text")]
        format: PreviewFormat,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum PreviewFormat {
    Text,
    Json,
}

/// Explicit per-invocation selection. Both only apply to what the operator's
/// config already permits: `--workspace` must lie inside `grants.workspace`;
/// `--model` replaces `provider.model` for a NEW session (a resumed session
/// pinned to another model is refused, never switched silently).
#[derive(clap::Args, Clone, Default)]
struct Selection {
    /// Model id for this invocation (overrides `provider.model`).
    #[arg(long)]
    model: Option<String>,
    /// Narrow the file/command tools to this directory (absolute; inside
    /// `grants.workspace`).
    #[arg(long)]
    workspace: Option<PathBuf>,
}

#[derive(Subcommand)]
enum A2aCmd {
    /// Start the A2A listener (TLS required off loopback) and serve until SIGINT/SIGTERM.
    /// Prints one JSON line `{"type":"a2a_listening",...}` on stdout when ready.
    Serve,
    /// Work on a fork during an approved A2A review, then continue the original
    /// session when the report arrives. Print a join preview for confirmation.
    ParallelReview(parallel_review::Options),
    /// Fork independent work from a completed turn with an approved review receipt.
    ForkReview {
        /// Original coordinator session and local attempt UUID from a2a receipts.
        session: String,
        attempt: String,
        #[command(flatten)]
        sel: Selection,
    },
    /// Check the original task and attach its completed report to the coordinator.
    ReceiveReview {
        session: String,
        attempt: String,
        /// Wait for up to 1–60 seconds. Without this option, check once.
        #[arg(long, value_name="SECONDS", value_parser=clap::value_parser!(u64).range(1..=60))]
        wait: Option<u64>,
        #[command(flatten)]
        sel: Selection,
    },
    /// Preview both session results, or attach the reviewed fork result to the parent.
    JoinReview {
        /// Session ID returned by a2a fork-review.
        fork: String,
        /// The exact join_sha256 previously previewed.
        #[arg(long, value_name = "SHA256")]
        apply: Option<String>,
        /// Acknowledge possible overlapping edits. Only text is attached.
        #[arg(long, requires = "apply")]
        accept_overlap: bool,
        #[command(flatten)]
        sel: Selection,
    },
    /// Inspect recorded sends in one local coordinator session.
    Receipts {
        /// Existing session ID for the configured agent.
        session: String,
    },
    /// Reconcile one independent send attempt from a stopped coordinator.
    Reconcile {
        /// Existing coordinator session ID; live coordinator sessions are refused.
        session: String,
        /// Exact local a2a_send attempt UUID from `a2a receipts`.
        attempt: String,
    },
    /// Fetch one current task snapshot. Peer text in the JSON result is untrusted.
    GetTask {
        /// Alias from [a2a_peers].
        peer: String,
        /// Exact task ID previously reported by the peer.
        task_id: String,
        /// Wait up to 1–60 seconds for a terminal snapshot.
        #[arg(long, value_name = "SECONDS")]
        wait: Option<u64>,
    },
}

#[derive(Subcommand)]
enum PluginCmd {
    /// Retain a local schema-1 manifest by its SHA-256 (does not connect).
    Install { manifest: PathBuf },
    /// Show a retained manifest after verifying its SHA-256.
    Show { sha256: String },
}

#[derive(Subcommand)]
enum McpSkillsCmd {
    /// List held manifests from servers with `skills = true`; never reads files.
    List,
    /// Show one held manifest. The URI must identify its `SKILL.md`.
    Inspect { origin: String, skill_uri: String },
    /// Lazily verify and print one declared textual resource. `resource_uri`
    /// defaults to the entry-point `skill_uri`.
    Read {
        origin: String,
        skill_uri: String,
        #[arg(long)]
        resource_uri: Option<String>,
    },
}

fn default_home(system: bool) -> PathBuf {
    if system {
        return PathBuf::from("/var/lib/soulsteads/harness");
    }
    if let Ok(x) = std::env::var("XDG_DATA_HOME") {
        if !x.is_empty() {
            return PathBuf::from(x).join("soulsteads-harness");
        }
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
        .join(".local/share/soulsteads-harness")
}

fn first_profile_path(system: bool) -> Result<PathBuf, HarnessError> {
    if system {
        return Ok(PathBuf::from("/etc/soulsteads/harness/llm-profile.toml"));
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            HarnessError::Config(
                "HOME must be absolute for the default config; use --config or --system.".into(),
            )
        })?;
    Ok(home.join(".soulsteads/harness/llm-profile.toml"))
}

#[cfg(test)]
#[test]
fn system_layout_keeps_profiles_and_sessions_separate() {
    assert_eq!(
        first_profile_path(true).unwrap(),
        PathBuf::from("/etc/soulsteads/harness/llm-profile.toml")
    );
    assert_eq!(
        default_home(true),
        PathBuf::from("/var/lib/soulsteads/harness")
    );
    let cli = Cli::try_parse_from([
        "soulsteads-harness",
        "--system",
        "--config",
        "/fixture/profile.toml",
        "--home",
        "/fixture/sessions",
        "sessions",
    ])
    .unwrap();
    assert!(cli.system);
    assert_eq!(cli.config, Some(PathBuf::from("/fixture/profile.toml")));
    assert_eq!(cli.home, Some(PathBuf::from("/fixture/sessions")));
    assert_eq!(
        terminal_config::first_profile_relaunch(
            std::path::Path::new("/fixture/profile.toml"),
            std::path::Path::new("/fixture/sessions"),
            true
        ).as_deref(),
        Some("soulsteads-harness --system --config '/fixture/profile.toml' --home '/fixture/sessions' chat --tui")
    );
}

fn launch_neovim(
    loaded: &soulsteads_harness::config::Loaded,
    config: &std::path::Path,
    home: &std::path::Path,
) -> Result<(), HarnessError> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;

    let caller_dir = std::env::current_dir()?;
    let requested = match &loaded.config.grants.workspace {
        Some(workspace) => workspace.clone(),
        None => caller_dir.clone(),
    };
    let workspace = permitted_workspace(loaded, &requested)?;
    // Same PATH order as a normal editor launch, but never search relative to
    // the workspace we are about to enter instead of the invoking directory.
    let path = std::env::var_os("PATH");
    let editor = path
        .as_deref()
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| caller_dir.join(dir).join("nvim"))
        .find(|path| {
            let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
                return false;
            };
            // SAFETY: access reads a live, NUL-terminated C string.
            path.is_file() && unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
        })
        .ok_or_else(|| HarnessError::Io("could not start Neovim: nvim not found on PATH".into()))?;
    // Resolve relative inputs before the editor changes to the project directory.
    let error = std::process::Command::new(editor)
        .args(["-c", "CodeCompanionChat adapter=nativeHarness"])
        .current_dir(workspace)
        .env("SOULSTEADS_HARNESS_BIN", std::env::current_exe()?)
        .env("SOULSTEADS_HARNESS_CONFIG", std::path::absolute(config)?)
        .env("SOULSTEADS_HARNESS_HOME", std::path::absolute(home)?)
        .exec();
    Err(HarnessError::Io(format!(
        "could not start Neovim (nvim on PATH): {error}"
    )))
}

fn fail(e: &HarnessError, jsonl: bool) -> ExitCode {
    let line = e.to_json().to_string();
    if jsonl {
        println!("{line}");
    } else {
        // Text mode: a human reads stderr; messages may quote untrusted text.
        eprintln!("{}", terminal_safe(&line, false));
    }
    ExitCode::from(match e {
        HarnessError::InterruptedEffect(_) => 7,
        HarnessError::A2aWaitExpired => 5,
        HarnessError::Provider { .. } => 3,
        HarnessError::Io(_) | HarnessError::Journal(_) | HarnessError::JournalCorrupt { .. } => 3,
        _ => 2,
    })
}

fn print_observation(result: Result<observation::Page, HarnessError>) -> ExitCode {
    match result.and_then(|page| {
        serde_json::to_string(&page)
            .map_err(|_| HarnessError::Journal("could not encode observation page".into()))
    }) {
        Ok(page) => {
            println!("{page}");
            ExitCode::SUCCESS
        }
        Err(e) => fail(&e, true),
    }
}

const INLINE_STDIN_POLL: Duration = Duration::from_millis(100);
const INLINE_STDIN_DEADLINE: Duration = Duration::from_secs(30);

/// Register both termination sources before starting work. An unavailable
/// handler is a refusal rather than an uninterruptible foreground operation.
fn cli_cancel_token(command: &str) -> Result<CancellationToken, HarnessError> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut interrupt = signal(SignalKind::interrupt()).map_err(|error| {
        HarnessError::Config(format!(
            "{command} cannot register SIGINT handling: {error}"
        ))
    })?;
    let mut terminate = signal(SignalKind::terminate()).map_err(|error| {
        HarnessError::Config(format!(
            "{command} cannot register SIGTERM handling: {error}"
        ))
    })?;
    let cancel = CancellationToken::new();
    let signal_cancel = cancel.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
        signal_cancel.cancel();
    });
    Ok(cancel)
}

/// Bounded, cancellation-aware stdin read for mcp-upload. It polls only fd 0,
/// never changes descriptor flags, and reads only after readiness; no other
/// task in this CLI owns stdin. An open pipe reaches the finite deadline unless
/// SIGINT/SIGTERM cancels it first.
fn read_inline_stdin(
    cap: usize,
    origin: &str,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, HarnessError> {
    let stdin = std::io::stdin();
    let fd = stdin.as_raw_fd();
    if fd != libc::STDIN_FILENO {
        return Err(HarnessError::Config(
            "mcp-upload requires the process stdin descriptor".into(),
        ));
    }
    let deadline = Instant::now() + INLINE_STDIN_DEADLINE;
    let mut bytes = Vec::with_capacity(cap.saturating_add(1));
    loop {
        if cancel.is_cancelled() {
            return Err(HarnessError::mcp(
                origin,
                "mcp_inline_upload_cancelled",
                "cancelled while reading bounded stdin before any peer was started",
            ));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(HarnessError::mcp(
                origin,
                "mcp_inline_upload_refused",
                "stdin did not reach EOF within the bounded inline upload read deadline",
            ));
        }
        let wait = deadline
            .saturating_duration_since(now)
            .min(INLINE_STDIN_POLL);
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pollfd` contains only stdin fd 0 and has a finite timeout.
        let polled = unsafe {
            libc::poll(
                &mut pollfd,
                1,
                i32::try_from(wait.as_millis()).unwrap_or(i32::MAX),
            )
        };
        if polled == 0 {
            continue;
        }
        if polled < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(HarnessError::Io(format!(
                "polling mcp-upload stdin: {}",
                std::io::Error::last_os_error()
            )));
        }
        if pollfd.revents & libc::POLLNVAL != 0 {
            return Err(HarnessError::Io(
                "mcp-upload stdin descriptor is invalid".into(),
            ));
        }
        let remaining = cap.saturating_add(1).saturating_sub(bytes.len());
        if remaining == 0 {
            return Err(HarnessError::Config(
                "stdin bytes exceed the configured inline upload limit".into(),
            ));
        }
        let mut chunk = [0u8; 8192];
        // SAFETY: a bounded buffer is valid for `remaining.min(chunk.len())`
        // bytes, and poll reported stdin readable or hung up. This does not
        // change any descriptor state.
        let read = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), remaining.min(chunk.len())) };
        if read == 0 {
            break;
        }
        if read < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(HarnessError::Io(format!(
                "reading mcp-upload stdin: {}",
                std::io::Error::last_os_error()
            )));
        }
        bytes.extend_from_slice(&chunk[..read as usize]);
        if bytes.len() > cap {
            return Err(HarnessError::Config(
                "stdin bytes exceed the configured inline upload limit".into(),
            ));
        }
    }
    Ok(bytes)
}

async fn shutdown_inline_host(host: &McpHost, origin: &str) -> Result<(), HarnessError> {
    tokio::time::timeout(Duration::from_secs(9), host.shutdown())
        .await
        .map_err(|_| {
            HarnessError::mcp(
                origin,
                "mcp_inline_upload_failed",
                "the selected MCP host did not shut down within its bounded cleanup deadline",
            )
        })
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let home = cli.home.clone().unwrap_or_else(|| default_home(cli.system));
    if let Cmd::Doctor(args) = &cli.cmd {
        return ExitCode::from(
            soulsteads_harness::operator_doctor::run(cli.config.as_deref(), &home, args).await,
        );
    }
    if let Cmd::WorkspaceEdit {
        cmd: WorkspaceEditCmd::Recover { id, original },
    } = &cli.cmd
    {
        return edit_output(id.as_ref().map_or_else(
            || soulsteads_harness::workspace_edit::list_recovery(&home),
            |id| soulsteads_harness::workspace_edit::inspect(&home, id, original.as_deref()),
        ));
    }
    if let Cmd::Settings { cmd } = &cli.cmd {
        return match settings_storage::execute(&home, cmd).await {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("Harness settings: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if let Cmd::Teammates {
        cmd: TeammatesCmd::Inspect { root, role, format },
    } = &cli.cmd
    {
        return match soulsteads_harness::markdown_definitions::inspect_teammate_as(
            root, role, *format,
        ) {
            Ok(inspection) => {
                println!("{}", json!(inspection));
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("teammate inspection refused: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if let Cmd::Workflows {
        cmd: WorkflowsCmd::Inspect { root, known_gate },
    } = &cli.cmd
    {
        return match soulsteads_harness::markdown_definitions::inspect_workflow(root, known_gate) {
            Ok(inspection) => {
                println!("{}", json!(inspection));
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("workflow inspection refused: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if let Cmd::Workflows { cmd } = &cli.cmd {
        use soulsteads_harness::markdown_definitions::{
            run_durable_workflow, run_workflow_with_gates, workflow_status, DurableWorkflow,
            WorkflowGates,
        };
        let (inputs, durable) = match cmd {
            WorkflowsCmd::Status { agent, run_id } => {
                return match workflow_status(&home, agent, run_id) {
                    Ok(report) => {
                        println!("{}", json!(report));
                        ExitCode::SUCCESS
                    }
                    Err(error) => fail(&error, true),
                }
            }
            WorkflowsCmd::Run {
                inputs,
                run_id,
                stop_after,
            } => (
                inputs,
                run_id.as_deref().map(|id| DurableWorkflow {
                    run_id: id,
                    resume: false,
                    stop_after: *stop_after,
                }),
            ),
            WorkflowsCmd::Resume {
                inputs,
                run_id,
                stop_after,
            } => (
                inputs,
                Some(DurableWorkflow {
                    run_id,
                    resume: true,
                    stop_after: *stop_after,
                }),
            ),
            WorkflowsCmd::Inspect { .. } => unreachable!("handled before loading home"),
        };
        let cancel = match cli_cancel_token("workflows") {
            Ok(cancel) => cancel,
            Err(error) => return fail(&error, true),
        };
        let gates = WorkflowGates {
            replies: &inputs.expect,
            json_replies: &inputs.expect_json,
            artifact_root: inputs.artifact_root.as_deref(),
            artifacts: &inputs.expect_artifact,
        };
        let report = match durable {
            None => {
                run_workflow_with_gates(
                    &inputs.root,
                    &inputs.route_sha256,
                    gates,
                    cli.config.as_deref(),
                    &home,
                    cancel,
                )
                .await
            }
            Some(options) => {
                run_durable_workflow(
                    &inputs.root,
                    &inputs.route_sha256,
                    gates,
                    cli.config.as_deref(),
                    &home,
                    cancel,
                    options,
                )
                .await
            }
        };
        let code = if report.completed() || report.accepted_checkpoint() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
        println!("{}", json!(report));
        return code;
    }
    if let Cmd::Plugin { cmd } = &cli.cmd {
        use soulsteads_harness::plugins;
        let result = match cmd {
            PluginCmd::Install { manifest } => plugins::install(&home, manifest),
            PluginCmd::Show { sha256 } => plugins::show(&home, sha256),
        };
        return match result {
            Ok(plugin) => {
                println!("{}", json!(plugin));
                ExitCode::SUCCESS
            }
            Err(e) => fail(&e, true),
        };
    }
    if let Cmd::WorkspaceCheckpoint { cmd } = &cli.cmd {
        use soulsteads_harness::workspace_checkpoint;
        let result = match cmd {
            WorkspaceCheckpointCmd::Create { workspace, paths } => {
                workspace_checkpoint::create(&home, workspace, paths)
            }
            WorkspaceCheckpointCmd::Restore {
                workspace,
                checkpoint,
                apply_plan,
            } => workspace_checkpoint::restore(&home, workspace, checkpoint, apply_plan.as_deref()),
        };
        return match result {
            Ok(value) => {
                println!("{value}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("workspace checkpoint refused: {e}");
                ExitCode::FAILURE
            }
        };
    }
    if let Cmd::McpOauthQualify {
        pins,
        ca_file,
        access_token_file,
        introspection_bearer_file,
        authorize,
        credential_action,
        credential_slot,
        vault_key_file,
        probe_tool,
    } = &cli.cmd
    {
        let cancel = CancellationToken::new();
        let signal = cancel.clone();
        let watch = tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                signal.cancel();
            }
        });
        let publish_link = |url: &str| {
            use std::io::Write;
            let mut stderr = std::io::stderr().lock();
            writeln!(
                stderr,
                "Open this pinned issuer authorization link locally:\n{url}"
            )?;
            stderr.flush()
        };
        let result = if let Some(action) = credential_action {
            use soulsteads_harness::mcp_oauth::{CredentialAction, CredentialOptions};
            let action = match (action, probe_tool.as_deref()) {
                (OAuthCredentialCommand::Enroll, None) => Ok(CredentialAction::Enroll),
                (OAuthCredentialCommand::Refresh, None) => Ok(CredentialAction::Refresh),
                (OAuthCredentialCommand::Revoke, None) => Ok(CredentialAction::Revoke),
                (OAuthCredentialCommand::Probe, Some(tool)) => Ok(CredentialAction::Probe { tool }),
                _ => Err(std::io::Error::other("only a probe requires --probe-tool")),
            };
            match action {
                Ok(action) => {
                    soulsteads_harness::mcp_oauth::qualify_credential_lifecycle(
                        pins,
                        ca_file.as_deref().expect("Clap requires pinned CA"),
                        &CredentialOptions {
                            home: &home,
                            slot: credential_slot.as_deref().expect("Clap requires slot"),
                            key_file: vault_key_file.as_deref().expect("Clap requires key file"),
                            issuer_credential: introspection_bearer_file
                                .as_deref()
                                .expect("Clap requires issuer credential"),
                            action,
                        },
                        &cancel,
                        publish_link,
                    )
                    .await
                }
                Err(e) => Err(e),
            }
        } else if *authorize {
            soulsteads_harness::mcp_oauth::qualify_authorization_code(
                pins,
                ca_file.as_deref(),
                introspection_bearer_file
                    .as_deref()
                    .expect("Clap requires issuer credential"),
                &cancel,
                publish_link,
            )
            .await
        } else if introspection_bearer_file.is_some() && access_token_file.is_none() {
            Err(std::io::Error::other(
                "--introspection-bearer-file requires --access-token-file or --authorize",
            ))
        } else {
            soulsteads_harness::mcp_oauth::qualify_with_binding(
                pins,
                ca_file.as_deref(),
                access_token_file
                    .as_deref()
                    .zip(introspection_bearer_file.as_deref()),
                &cancel,
            )
            .await
        };
        watch.abort();
        return match result {
            Ok(summary) => {
                println!("{}", json!(summary));
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("MCP OAuth qualification refused: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let jsonl = !matches!(
        &cli.cmd,
        Cmd::Run {
            format: Format::Text,
            ..
        } | Cmd::Acp { .. }
            | Cmd::Neovim
            | Cmd::A2a { .. }
            | Cmd::Chat { .. }
            | Cmd::Show { human: true, .. }
            | Cmd::Stats(operator_stats::Args { json: false, .. })
            | Cmd::Agents { json: false, .. }
            | Cmd::Work { json: false, .. }
            | Cmd::Watch { .. }
            | Cmd::GoalStatus { human: true, .. }
            | Cmd::GoalStatus {
                format: GoalStatusFormat::Text | GoalStatusFormat::Html,
                ..
            }
            | Cmd::Children { human: true, .. }
            | Cmd::Context {
                cmd: ContextCmd::Preview {
                    format: PreviewFormat::Text,
                    ..
                }
            }
    );
    let first_run_allowed = matches!(
        &cli.cmd,
        Cmd::Chat {
            tui: true,
            session: None,
            ..
        }
    );
    let mut startup_profile = None;
    let (cfg_path, first_run, create_parent) = match cli.config.clone() {
        Some(path) => {
            let missing = first_run_allowed
                && std::fs::symlink_metadata(&path)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            (path, missing, false)
        }
        None if first_run_allowed => {
            let path = match first_profile_path(cli.system) {
                Ok(path) => path,
                Err(e) => return fail(&e, jsonl),
            };
            match std::fs::symlink_metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (path, true, true),
                Ok(metadata) if metadata.is_file() && terminal_ui::View::supported()
                    && matches!(&cli.cmd, Cmd::Chat { sel, .. } if sel.workspace.is_none()) => {
                    let Cmd::Chat { sel, .. } = &cli.cmd else { unreachable!("first-run chat") };
                    match terminal_config::PendingFirstProfile::load(&path, true, sel.model.as_deref()) {
                        Ok(profile) => startup_profile = Some(profile),
                        Err(error) => return fail(&HarnessError::Config(error.into()), jsonl),
                    }
                    (path, true, true)
                }
                Ok(metadata) if metadata.is_file() && terminal_config::safe_existing_default_profile(&path) => {
                    // A bare restart may offer a complete command. If the
                    // operator supplied a selection, never suggest a command
                    // which silently drops that restriction or override.
                    if matches!(&cli.cmd, Cmd::Chat { sel, .. } if sel.workspace.is_none() && sel.model.is_none()) {
                        if let Some(command) = terminal_config::first_profile_relaunch(&path, &home, cli.system) {
                            eprintln!("A first profile already exists. Start a new TUI session with:");
                            eprintln!("{command}");
                        }
                    }
                    return fail(&HarnessError::Config("A first profile already exists. Select it explicitly with --config and the same --home; retain any workspace or model selection and --system if used.".into()), jsonl);
                }
                _ => return fail(&HarnessError::Config("The first profile path is unavailable; check it or select an explicit config.".into()), jsonl),
            }
        }
        None => {
            return fail(
                &HarnessError::Config("--config (or SOULSTEADS_HARNESS_CONFIG) is required".into()),
                jsonl,
            )
        }
    };
    let mut loaded = match if first_run {
        terminal_config::first_run(&cfg_path)
    } else {
        Config::load_for_home(&cfg_path, &home)
    } {
        Ok(l) => l,
        Err(e) => return fail(&e, jsonl),
    };
    if loaded
        .config
        .mcp_servers
        .iter()
        .any(|server| server.oauth_slot.is_some())
        && !matches!(
            &cli.cmd,
            Cmd::Run { .. }
                | Cmd::Chat { .. }
                | Cmd::Sessions { cmd: None, .. }
                | Cmd::Stats(_)
                | Cmd::Agents { refresh: None, .. }
                | Cmd::Work { .. }
                | Cmd::Show { .. }
                | Cmd::Observe { .. }
        )
    {
        return fail(
            &HarnessError::Config(
                "OAuth MCP slots are available only to local run/chat and session inspection"
                    .into(),
            ),
            jsonl,
        );
    }
    if loaded.config.trusted_launch.is_some()
        && !matches!(
            &cli.cmd,
            Cmd::Run { .. }
                | Cmd::Sessions { cmd: None, .. }
                | Cmd::Stats(_)
                | Cmd::Agents { refresh: None, .. }
                | Cmd::Work { .. }
                | Cmd::Show { .. }
                | Cmd::Observe { .. }
                | Cmd::ObserveConsumer { .. }
                | Cmd::Watch { .. }
        )
    {
        return fail(
            &HarnessError::Config(
                "[trusted_launch] supports CLI run and session inspection only".into(),
            ),
            jsonl,
        );
    }
    match cli.cmd {
        Cmd::SkillSync { check } => {
            match soulsteads_harness::skill_sync::manual(&loaded, check).await {
                Ok(report) => {
                    println!("{report}");
                    ExitCode::SUCCESS
                }
                Err(error) => fail(&error, true),
            }
        }
        Cmd::Background { cmd } => match background_cli::exec(&mut loaded, &home, cmd).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => fail(&error, true),
        },
        Cmd::Excerpt { range, sel } => match reviewed_excerpt(&loaded, &home, &sel, &range) {
            Ok(review) => {
                println!("{}", json!(review));
                ExitCode::SUCCESS
            }
            Err(error) => fail(&error, true),
        },
        Cmd::WorkspaceEdit { cmd } => execute_workspace_edit(&loaded, &home, cmd).await,
        Cmd::Settings { .. }
        | Cmd::Teammates { .. }
        | Cmd::Workflows { .. }
        | Cmd::Plugin { .. }
        | Cmd::WorkspaceCheckpoint { .. }
        | Cmd::McpOauthQualify { .. } => {
            unreachable!("handled without an agent config")
        }
        Cmd::ApprovalShadow { session, run_id } => {
            match soulsteads_harness::approval_shadow::evaluate(
                &loaded.config,
                &home,
                &session,
                &run_id,
            )
            .await
            {
                Ok(report) => {
                    println!(
                        "{}",
                        serde_json::to_string(&report).expect("serializing shadow report")
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e, jsonl),
            }
        }
        Cmd::McpUpload {
            origin,
            tool,
            argument,
            mime_type,
            approve_ask,
            ask_tty,
        } => {
            // Resolve exactly one effective operator config and reject all
            // locally knowable fields before consuming stdin or starting a peer.
            let selected = match selected_operator_mcp_config(&loaded, &origin, None) {
                Ok(config) => config,
                Err(error) => return fail(&error, true),
            };
            if let Err(error) =
                validate_inline_upload_cli_config(&selected, &tool, &argument, &mime_type)
            {
                return fail(&error, true);
            }
            let cap = selected
                .inline_files
                .as_ref()
                .expect("preflight verified enabled inline_files")
                .max_inline_bytes
                .min(MAX_INLINE_FILE_BYTES);
            // Install both handlers before touching stdin. `read_inline_stdin`
            // owns only fd 0, polls with a finite deadline, and can observe the
            // cancellation token without changing global descriptor flags.
            let cancel = match cli_cancel_token("mcp-upload") {
                Ok(cancel) => cancel,
                Err(error) => return fail(&error, true),
            };
            let bytes = match read_inline_stdin(cap, &origin, &cancel) {
                Ok(bytes) => bytes,
                Err(error) => return fail(&error, true),
            };
            let approver: Arc<dyn Approver> = if approve_ask {
                Arc::new(ApproveAll)
            } else if ask_tty {
                TtyApprover::new()
            } else {
                Arc::new(DenyAsk)
            };
            let host = match connect_selected_operator_mcp(&loaded, &origin, None, &cancel).await {
                Ok(host) => host,
                Err(error) => return fail(&error, true),
            };
            let cleanup_origin = origin.clone();
            let result = host
                .upload_inline(
                    InlineUploadRequest {
                        origin,
                        tool,
                        argument,
                        mime_type,
                        bytes,
                    },
                    approver,
                    &cancel,
                )
                .await;
            // The selected one-peer host has a bounded shutdown; do not emit a
            // success receipt until it has completed on every post-connect path.
            let cleanup = shutdown_inline_host(&host, &cleanup_origin).await;
            match (result, cleanup) {
                (_, Err(error)) => fail(&error, true),
                (Ok(receipt), Ok(())) => {
                    println!("{}", json!(receipt));
                    ExitCode::SUCCESS
                }
                (Err(error), Ok(())) => fail(&error, true),
            }
        }
        Cmd::McpSkills { cmd } => {
            let cancel = CancellationToken::new();
            let signal_cancel = cancel.clone();
            tokio::spawn(async move {
                let mut term =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending::<()>().await } } => {}
                }
                signal_cancel.cancel();
            });
            let host = match connect_mcp(&loaded, &[], None, &cancel).await {
                Ok(host) => host,
                Err(e) => return fail(&e, true),
            };
            let result = match cmd {
                McpSkillsCmd::List => Ok(json!({
                    "skills": host.remote_skills(),
                    "model_exposure": "none: this inspection command does not activate or offer remote skills to a model run",
                })),
                McpSkillsCmd::Inspect { origin, skill_uri } => host
                    .lookup_remote_skill(&origin, &skill_uri, &cancel)
                    .await
                    .map(|skill| {
                        json!({
                            "skill": skill,
                            "model_exposure": "none: inspect does not activate the skill",
                        })
                    }),
                McpSkillsCmd::Read {
                    origin,
                    skill_uri,
                    resource_uri,
                } => {
                    let resource_uri = resource_uri.as_deref().unwrap_or(&skill_uri);
                    host.read_remote_resource(&origin, &skill_uri, resource_uri, &cancel)
                        .await
                        .map(|resource| {
                            json!({
                                "resource": resource,
                                "model_exposure": "none: read does not activate the skill",
                            })
                        })
                }
            };
            host.shutdown().await;
            match result {
                Ok(value) => {
                    println!("{value}");
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e, true),
            }
        }
        Cmd::Run {
            task,
            resume_goal,
            session,
            wait_for_review,
            recover_once,
            ack,
            allow_instruction_change,
            allow_grants_change,
            approve_ask,
            ask_tty,
            image,
            attach,
            confirm_excerpt,
            skill,
            remote_skill_origin,
            remote_skill_uri,
            sel,
            format,
        } => {
            let task = task.unwrap_or_default();
            if resume_goal
                && !matches!(
                    loaded.config.goal,
                    Some(soulsteads_harness::goal::GoalConfig::LocalArtifact(_))
                )
            {
                return fail(
                    &HarnessError::Config(
                        "--resume-goal requires a configured local artifact goal".into(),
                    ),
                    jsonl,
                );
            }
            if wait_for_review
                && (!task.is_empty()
                    || !loaded
                        .config
                        .goal
                        .as_ref()
                        .and_then(soulsteads_harness::goal::GoalConfig::workboard)
                        .is_some_and(|goal| goal.wait_for_review))
            {
                return fail(
                    &HarnessError::Config(
                        "--wait-for-review requires an empty task and [goal] wait_for_review = true"
                            .into(),
                    ),
                    jsonl,
                );
            }
            // Images are read and validated first: a refusal starts no MCP server,
            // writes no session state and sends nothing.
            let images = {
                let lim = &loaded.config.limits;
                if !image.is_empty() && !loaded.config.provider.vision.unwrap_or(false) {
                    return fail(
                        &HarnessError::UnsupportedMedia(
                            "--image needs provider.vision = true in the config; nothing was written or sent".into(),
                        ),
                        jsonl,
                    );
                }
                if image.len() > lim.max_images_per_message {
                    return fail(
                        &HarnessError::InvalidImage(format!(
                            "{} images attached, above limits.max_images_per_message={}",
                            image.len(),
                            lim.max_images_per_message
                        )),
                        jsonl,
                    );
                }
                let mut v = Vec::with_capacity(image.len());
                let mut wire_bytes = 0;
                for p in &image {
                    match soulsteads_harness::image::read_image_file(p, lim.max_image_bytes) {
                        Ok(i) => {
                            wire_bytes += i.wire_bytes();
                            if let Err(e) = soulsteads_harness::image::check_wire_total(wire_bytes)
                            {
                                return fail(&e, jsonl);
                            }
                            v.push(i);
                        }
                        Err(e) => return fail(&e, jsonl),
                    }
                }
                v
            };
            let task = if task == "-" {
                let mut s = String::new();
                if let Err(e) = std::io::stdin().read_to_string(&mut s) {
                    return fail(&HarnessError::Io(e.to_string()), jsonl);
                }
                s
            } else {
                task
            };
            if skill
                .as_ref()
                .is_some_and(|name| name.trim().is_empty() || task.trim().is_empty())
            {
                return fail(
                    &HarnessError::Config(
                        "--skill requires a skill name and a nonempty task".into(),
                    ),
                    jsonl,
                );
            }
            let task = if let Some(range) = attach {
                let review = match reviewed_excerpt(&loaded, &home, &sel, &range) {
                    Ok(review) => review,
                    Err(error) => return fail(&error, jsonl),
                };
                if Some(&review.confirmation) != confirm_excerpt.as_ref() {
                    return fail(
                        &HarnessError::Config(
                            "excerpt or destination changed, run excerpt again".into(),
                        ),
                        jsonl,
                    );
                }
                format!("{task}\n\n{}", review.attachment)
            } else {
                task
            };
            if recover_once {
                #[cfg(target_os = "linux")]
                let outcome =
                    supervised_goal::supervise(&mut loaded, &home, sel, format, task).await;
                #[cfg(not(target_os = "linux"))]
                let outcome = Err(HarnessError::Config(
                    "--recover-once requires Linux process-tree containment".into(),
                ));
                return outcome.unwrap_or_else(|error| fail(&error, jsonl));
            }
            let sink: Arc<dyn EventSink> = match format {
                Format::Jsonl => Arc::new(JsonlSink),
                Format::Text => Arc::new(TextSink::default()),
            };
            let approver: Option<Arc<dyn Approver>> = if approve_ask {
                Some(Arc::new(ApproveAll))
            } else if ask_tty {
                Some(TtyApprover::new())
            } else {
                None
            };
            let cancel = CancellationToken::new();
            let c2 = cancel.clone();
            tokio::spawn(async move {
                let mut term =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending::<()>().await } } => {}
                }
                c2.cancel();
            });
            let (engine, host) = match prepare(
                &mut loaded,
                &home,
                &sel,
                sink,
                approver,
                &cancel,
                session.as_deref(),
            )
            .await
            {
                Ok(x) => x,
                Err(e) => return fail(&e, jsonl),
            };
            let result = if wait_for_review {
                engine
                    .resume_goal_review(session.expect("clap requires --session"), cancel)
                    .await
            } else {
                let request = RunRequest {
                    task,
                    session_id: session,
                    ack_interrupted: ack,
                    allow_instruction_change,
                    allow_grants_change,
                };
                match (skill, remote_skill_origin, remote_skill_uri) {
                    (Some(name), None, None) => engine.run_with_skill(request, &name, cancel).await,
                    (None, Some(origin), Some(uri)) => {
                        // Clap rejects incompatible run modes. The engine verifies
                        // fresh-session admission before journal or provider work.
                        engine
                            .run_with_remote_skill(request, &origin, &uri, cancel)
                            .await
                    }
                    (None, None, None) => engine.run_with_images(request, images, cancel).await,
                    _ => unreachable!("clap requires one local skill or a remote selector pair"),
                }
            };
            // Every exit path (completed, failed, cancelled, deadline, error)
            // closes MCP connections and kills their process groups.
            if let Some(h) = &host {
                h.shutdown().await;
            }
            match result {
                Ok(o) => {
                    if o.session_id.is_empty() && o.run_id.is_empty() {
                        // A skill preflight can stop before admitting a
                        // session. Report the outcome without inventing IDs.
                        if jsonl {
                            println!(
                                "{}",
                                json!({
                                    "type": "run_preflight_stopped",
                                    "status": o.status,
                                    "reason": o.reason,
                                })
                            );
                        } else if let Some(reason) = &o.reason {
                            eprintln!("Run stopped before starting a session: {reason}");
                        }
                    }
                    ExitCode::from(exit_code(o.status))
                }
                Err(e) => fail(&e, jsonl),
            }
        }
        #[cfg(target_os = "linux")]
        Cmd::GoalOwner {
            session,
            sel,
            format,
        } => {
            let jsonl = matches!(format, Format::Jsonl);
            match supervised_goal::owner(&mut loaded, &home, session, sel, format).await {
                Ok(outcome) => ExitCode::from(exit_code(outcome.status)),
                Err(error) => fail(&error, jsonl),
            }
        }
        Cmd::Chat {
            tui,
            session,
            approve_ask,
            allow_instruction_change,
            allow_grants_change,
            sel,
        } => {
            chat(
                loaded,
                home,
                sel,
                session,
                tui,
                approve_ask,
                allow_instruction_change,
                allow_grants_change,
                first_run,
                create_parent,
                startup_profile,
            )
            .await
        }
        Cmd::Acp {
            listen,
            token_file,
            tls_cert,
            tls_key,
        } => {
            let result = match (listen, token_file) {
                (None, None) => soulsteads_harness::acp::serve_stdio(loaded, home).await,
                (Some(bind), Some(token_file)) if cli.home.is_some() => {
                    soulsteads_harness::acp::serve_remote(
                        loaded,
                        home,
                        bind,
                        token_file,
                        tls_cert.zip(tls_key),
                    )
                    .await
                }
                _ => Err(HarnessError::Config(
                    "acp --listen requires an explicit --home and --token-file".into(),
                )),
            };
            match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(&e, false),
            }
        }
        Cmd::Neovim => match launch_neovim(&loaded, &cfg_path, &home) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => fail(&e, false),
        },
        Cmd::A2a {
            cmd: A2aCmd::ParallelReview(options),
        } => match options.run(loaded, &home).await {
            Ok(code) => ExitCode::from(code),
            Err(error) => fail(&error, true),
        },
        Cmd::A2a {
            cmd:
                cmd @ (A2aCmd::ForkReview { .. }
                | A2aCmd::ReceiveReview { .. }
                | A2aCmd::JoinReview { .. }),
        } => {
            let sel = match &cmd {
                A2aCmd::ForkReview { sel, .. }
                | A2aCmd::ReceiveReview { sel, .. }
                | A2aCmd::JoinReview { sel, .. } => sel,
                _ => unreachable!(),
            };
            let workspace = match apply_selection(&mut loaded, &home, sel) {
                Ok(w) => w,
                Err(e) => return fail(&e, true),
            };
            let engine = match soulsteads_harness::build_offline_engine(&loaded, &home, workspace) {
                Ok(e) => e,
                Err(e) => return fail(&e, true),
            };
            let result = match cmd {
                A2aCmd::ForkReview {
                    session, attempt, ..
                } => engine.fork_review(&loaded.config, &session, &attempt),
                A2aCmd::ReceiveReview {
                    session,
                    attempt,
                    wait,
                    ..
                } => {
                    let cancel = match cli_cancel_token("receive-review") {
                        Ok(cancel) => cancel,
                        Err(e) => return fail(&e, true),
                    };
                    engine
                        .receive_review(&loaded.config, &session, &attempt, wait, &cancel)
                        .await
                }
                A2aCmd::JoinReview {
                    fork,
                    apply,
                    accept_overlap,
                    ..
                } => engine.join_review(&loaded.config, &fork, apply.as_deref(), accept_overlap),
                _ => unreachable!(),
            };
            match result {
                Ok(view) => {
                    println!("{view}");
                    if view["recorded"] == false {
                        ExitCode::from(6)
                    } else {
                        ExitCode::SUCCESS
                    }
                }
                Err(error) => fail(&error, true),
            }
        }
        Cmd::A2a {
            cmd: A2aCmd::Receipts { session },
        } => {
            let store = SessionStore::new(&home, &loaded.config.agent.id);
            match soulsteads_harness::a2a::inspect_send_receipts(&store, &session) {
                Ok(view) => {
                    println!("{view}");
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e, false),
            }
        }
        Cmd::A2a {
            cmd: A2aCmd::Reconcile { session, attempt },
        } => {
            let cancel = CancellationToken::new();
            let signal_cancel = cancel.clone();
            tokio::spawn(async move {
                let mut term =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending::<()>().await } } => {}
                }
                signal_cancel.cancel();
            });
            match soulsteads_harness::a2a::reconcile_peer_task(
                &loaded.config,
                &home,
                &session,
                &attempt,
                &cancel,
            )
            .await
            {
                Ok(snapshot) => {
                    println!("{}", json!(snapshot));
                    ExitCode::from(if snapshot.peer_reported_completed() {
                        0
                    } else {
                        6
                    })
                }
                Err(error) => fail(&error, true),
            }
        }
        Cmd::A2a {
            cmd:
                A2aCmd::GetTask {
                    peer,
                    task_id,
                    wait,
                },
        } => {
            use soulsteads_harness::a2a::{get_peer_task, wait_peer_task, TaskReadOutcome};
            let result = match wait {
                Some(seconds) => wait_peer_task(&loaded.config, &peer, &task_id, seconds).await,
                None => get_peer_task(&loaded.config, &peer, &task_id)
                    .await
                    .map(TaskReadOutcome::Snapshot),
            };
            match result {
                Ok(TaskReadOutcome::Snapshot(snapshot)) => {
                    println!("{snapshot}");
                    ExitCode::SUCCESS
                }
                Ok(TaskReadOutcome::Expired(last)) => {
                    if let Some(snapshot) = last {
                        println!("{snapshot}");
                    }
                    fail(&HarnessError::A2aWaitExpired, false)
                }
                Err(e) => fail(&e, false),
            }
        }
        Cmd::A2a { cmd: A2aCmd::Serve } => {
            let server = match soulsteads_harness::a2a::start(loaded, home).await {
                Ok(s) => s,
                Err(e) => return fail(&e, false),
            };
            let addr = server.local_addr();
            println!(
                "{}",
                json!({"type": "a2a_listening", "addr": addr.to_string(),
                       "card": server.card_url(),
                       "binding": "JSONRPC", "protocol_version": soulsteads_harness::a2a::PROTOCOL_VERSION})
            );
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending::<()>().await } } => {}
            }
            // cancels in-flight runs (each writes its terminal journal record)
            // and reaps their MCP children before the process exits
            server.shutdown().await;
            ExitCode::SUCCESS
        }
        Cmd::Sessions { workspace, cmd } => {
            match session_catalog::cli(&loaded, &home, workspace.as_deref(), cmd) {
                Ok(value) => {
                    println!("{value}");
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e, true),
            }
        }
        Cmd::Stats(args) => match operator_stats::run(&loaded, &home, &args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => fail(&error, jsonl),
        },
        Cmd::Agents {
            session,
            refresh,
            workspace,
            json,
        } => {
            let mut report = match agent_report::inspect(
                &loaded,
                &home,
                workspace.as_deref(),
                session.as_deref(),
            ) {
                Ok(report) => report,
                Err(error) => return fail(&error, json),
            };
            if let Some(attempt) = refresh {
                if let Err(error) = report
                    .refresh(&loaded, &home, &attempt, &CancellationToken::new())
                    .await
                {
                    return fail(&error, json);
                }
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&report).expect("serializable agent report")
                );
            } else {
                println!(
                    "Agent {} · session {}",
                    terminal_safe(&report.agent, false),
                    terminal_safe(report.session.as_deref().unwrap_or("none"), false)
                );
                for note in report.notes() {
                    println!("! {note}");
                }
                if report.entries.is_empty() {
                    println!("No peers or recorded work.");
                }
                for entry in report.entries {
                    let (kind, name, status) = entry.summary();
                    println!(
                        "\n{kind} {} · {}\n{}",
                        terminal_safe(name, false),
                        terminal_safe(status, false),
                        terminal_safe(&entry.detail(), true)
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Cmd::Work {
            workspace,
            limit,
            json,
        } => {
            let result = session_catalog::project(&loaded, workspace.as_deref())
                .and_then(|project| {
                    let project = project.ok_or_else(|| {
                        HarnessError::Config("work requires an exact recorded project".into())
                    })?;
                    soulsteads_harness::operator_work::inspect(
                        &loaded,
                        &home,
                        &project,
                        limit as usize,
                    )
                })
                .and_then(|report| report.print(json));
            match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => fail(&error, jsonl),
            }
        }
        Cmd::Watch {
            session,
            run_id,
            cursor,
            wait_secs,
            include_approvals,
        } => {
            let store = SessionStore::new(&home, &loaded.config.agent.id);
            match operator_watch::run(
                &store,
                &session,
                &run_id,
                cursor.as_deref(),
                wait_secs,
                include_approvals,
            )
            .await
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(&e, false),
            }
        }
        Cmd::Observe {
            session,
            from_offset,
            reconnectable,
            include_approvals,
            cursor,
            event,
            run_id,
            limit,
        } => {
            let kind = event.map(|value| match value {
                ObservedEvent::ToolResult => observation::Kind::ToolResult,
                ObservedEvent::RunFinished => observation::Kind::RunFinished,
            });
            let store = SessionStore::new(&home, &loaded.config.agent.id);
            let observed = if reconnectable {
                let cursor = cursor
                    .as_deref()
                    .map(observation::Cursor::parse)
                    .transpose();
                cursor.and_then(|c| {
                    let run_id = run_id.as_deref().expect("clap requires --run");
                    if include_approvals {
                        store.observe_reconnectable_with_approvals(
                            &session,
                            run_id,
                            limit,
                            c.as_ref(),
                        )
                    } else {
                        store.observe_reconnectable(&session, run_id, limit, c.as_ref())
                    }
                })
            } else {
                store.observe_filtered(&session, from_offset, limit, kind, run_id.as_deref())
            };
            print_observation(observed)
        }
        Cmd::Continue {
            session,
            profile,
            confirm,
            sel,
        } => match transfer_model(&loaded, &home, &sel, &session, &profile, confirm.as_deref()) {
            Ok(choice) => {
                println!(
                    "{}",
                    json!({
                    "status":if confirm.is_some(){"created"}else{"review"},
                    "profile":choice.id,"model":choice.model,"destination":choice.origin,
                    "comparison":choice.comparison,"transfer":choice.transfer,
                    "tools_replayed":false,"provider_contacted":false,
                    })
                );
                ExitCode::SUCCESS
            }
            Err(error) => fail(&error, true),
        },
        Cmd::Fork {
            session,
            at_record,
            sel,
        } => {
            let workspace = match apply_selection(&mut loaded, &home, &sel) {
                Ok(w) => w,
                Err(e) => return fail(&e, true),
            };
            let engine = match soulsteads_harness::build_offline_engine(&loaded, &home, workspace) {
                Ok(e) => e,
                Err(e) => return fail(&e, true),
            };
            match engine.fork_session(&session, at_record) {
                Ok((id, lineage)) => {
                    println!(
                        "{}",
                        json!({"kind":"session_forked","session_id":id,
                        "forked_from":lineage,"tools_replayed":false,"workspace_restored":false})
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e, true),
            }
        }
        Cmd::GoalWorker { cmd } => match worker_cli::exec(&cfg_path, &home, cmd).await {
            Ok(status) => ExitCode::from(exit_code(status)),
            Err(error) => fail(&error, true),
        },
        Cmd::VerifyArtifacts {
            manifest,
            manifest_sha256,
            artifact_paths,
        } => {
            use soulsteads_harness::goal::{verify_local_artifacts, LocalArtifactVerification};
            let Some(workspace) = loaded.config.grants.workspace.as_deref() else {
                return fail(
                    &HarnessError::Config("verify-artifacts requires grants.workspace".into()),
                    true,
                );
            };
            match verify_local_artifacts(workspace, &artifact_paths, &manifest, &manifest_sha256)
                .await
            {
                Ok(LocalArtifactVerification::Matches) => {
                    println!(
                        "{}",
                        json!({"type":"artifact_verification","matches":true,
                        "manifest_sha256":manifest_sha256,"paths":artifact_paths})
                    );
                    ExitCode::SUCCESS
                }
                Ok(LocalArtifactVerification::Blocked(reason)) => {
                    println!(
                        "{}",
                        json!({"type":"artifact_verification","matches":false,"reason":reason})
                    );
                    ExitCode::from(8)
                }
                Err(error) => fail(&error, true),
            }
        }
        Cmd::GoalFollow {
            session,
            wait_seconds,
            task,
        } => match goal_follow::run(&cfg_path, &home, session, wait_seconds, task).await {
            Ok(status) => ExitCode::from(exit_code(status)),
            Err(error) => fail(&error, true),
        },
        Cmd::CancelGoal { session, goal } => {
            let store = SessionStore::new(&home, &loaded.config.agent.id);
            match soulsteads_harness::journal::goals::cancel_inactive(&store, &session, &goal) {
                Ok(progress) => {
                    println!(
                        "{}",
                        json!({
                            "type": "durable_goal_status", "version": 1, "session_id": session,
                            "goal_id": goal, "revision": progress.revision, "disposition": progress.disposition,
                            "reason": "cancelled",
                        })
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e, true),
            }
        }
        Cmd::GoalStatus {
            session,
            format,
            watch_secs,
            human,
        } => {
            use soulsteads_harness::journal::{goals, Record};
            let store = SessionStore::new(&home, &loaded.config.agent.id);
            if !matches!(format, GoalStatusFormat::Json) {
                if watch_secs != 0 && matches!(format, GoalStatusFormat::Html) {
                    return fail(
                        &HarnessError::Config(
                            "goal status watch requires JSON or text output".into(),
                        ),
                        false,
                    );
                }
                let store = store.with_single_link(true);
                let config = loaded
                    .config
                    .goal
                    .as_ref()
                    .and_then(soulsteads_harness::goal::GoalConfig::workboard);
                let result = if watch_secs != 0 {
                    operator_goal::watch_text(
                        &store,
                        &loaded.config.agent.id,
                        &session,
                        config,
                        watch_secs,
                    )
                    .await
                } else {
                    store.inspect_goal(&session, config).and_then(|snapshot| {
                        operator_goal::write(&loaded.config.agent.id, &session, &snapshot, format)
                    })
                };
                return match result {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(error) => fail(&error, false),
                };
            }
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(watch_secs);
            let mut previous = None;
            loop {
                let result = store.records_with_ts(&session).and_then(|records| {
                let goal = goals::progress_iter(records.iter().map(|(_, record)| record))?
                    .ok_or_else(|| HarnessError::SessionInvalid("session has no durable goal".into()))?;
                let mut recorded_open_run_id = None;
                for (_, record) in &records {
                    match record {
                        Record::RunStarted { run_id, .. } => recorded_open_run_id = Some(run_id.as_str()),
                        Record::RunFinished { run_id, .. } if recorded_open_run_id == Some(run_id.as_str()) => {
                            recorded_open_run_id = None;
                        }
                        _ => {}
                    }
                }
                let terminal = goal.disposition.terminal();
                let reviewer_observed_at = goal.reviewer.as_ref().and_then(|reviewer| {
                    records.iter().rev().find_map(|(ts, record)| match record {
                        Record::GoalReviewerObserved { attempt_id, .. }
                            if attempt_id == &reviewer.dispatch.attempt_id => Some(*ts),
                        _ => None,
                    })
                });
                if human {
                    let last_check = records.iter().rev().find_map(|(ts, record)| match record {
                        Record::GoalEvidence { .. } => Some(*ts),
                        Record::GoalDecision { decision, .. } if decision == "readback" => Some(*ts),
                        _ => None,
                    });
                    return Ok((GoalStatusView::Human {
                        goal,
                        last_check,
                        reviewer_observed_at,
                        recorded_open_run: recorded_open_run_id.is_some(),
                    }, terminal));
                }
                let verification = records.iter().position(|(_, record)| {
                    matches!(record, Record::GoalDisposition {
                        disposition: goals::Disposition::Verified, ..
                    })
                });
                let evidence = records[..verification.unwrap_or(records.len())]
                    .iter()
                    .rev()
                    .find_map(|(ts, record)| match record {
                        Record::GoalEvidence { observation } => Some((*ts, observation)),
                        _ => None,
                    });
                let config = loaded.config.goal.as_ref().and_then(soulsteads_harness::goal::GoalConfig::workboard).filter(|config| {
                    soulsteads_harness::instructions::sha256_hex(config.identity().as_bytes())
                        == goal.binding.verifier_sha256
                });
                let reason = if goal.disposition == goals::Disposition::Verified {
                    Some("goal_verified")
                } else if goal.disposition == goals::Disposition::Cancelled {
                    // An owner-only cancellation has no new run outcome. The
                    // previous run's review wait belongs to its own history.
                    let latest_end = records.iter().rev().find_map(|(_, record)| match record {
                        Record::RunFinished { status, reason, .. } => {
                            Some((status.as_str(), reason.as_deref()))
                        }
                        _ => None,
                    });
                    Some(if latest_end == Some(("cancelled", Some("cancelled"))) {
                        "cancelled"
                    } else {
                        "goal_cancelled"
                    })
                } else {
                    records.iter().rev().find_map(|(_, record)| match record {
                    Record::GoalDecision { decision, feedback, .. }
                        if goal.disposition == goals::Disposition::Waiting && decision == "wait" => feedback.as_deref(),
                    Record::GoalDecision { decision, feedback, .. }
                        if decision == "readback" && matches!(goal.disposition, goals::Disposition::Blocked | goals::Disposition::Waiting) => feedback.as_deref(),
                    Record::RunFinished { reason, .. }
                        if goal.disposition != goals::Disposition::Runnable => reason.as_deref(),
                        _ => None,
                    })
                };
                let reason = if goal.disposition == goals::Disposition::Blocked
                    && reason.is_some_and(|reason| {
                        matches!(
                            reason.split(':').next(),
                            Some("goal_awaiting_review" | "goal_no_actionable_work")
                        )
                    })
                {
                    // The previous run's wait no longer describes this stop.
                    // Attribute it to Workboard cancellation only with matching evidence.
                    config
                        .zip(evidence)
                        .and_then(|(config, (_, observation))| observation.recorded_epic(config))
                        .filter(|(_, stage, _)| *stage == "cancelled")
                        .map(|_| "goal_canceled")
                } else {
                    reason
                };
                let context = config.map(|config| config.operator_context(reason.unwrap_or("")));
                let usage = soulsteads_harness::usage::SessionUsage::from_record_iter(
                    records.iter().map(|(_, record)| record),
                );
                let mut snapshot = json!({
                    "type": "durable_goal_status", "version": 1, "session_id": session,
                    "goal_id": goal.binding.goal_id, "disposition": goal.disposition,
                    "revision": goal.revision, "deadline_ms": goal.binding.deadline_ms,
                    "requests_reserved": goal.requests_reserved, "max_requests": goal.binding.max_requests,
                    "tools_reserved": goal.tools_reserved, "max_tools": goal.binding.max_tools,
                    "last_readback_at_ms": evidence.map(|(ts, _)| ts), "reason": reason,
                    "disposition_reason": goal.reason, "owner_live": null,
                    "recorded_open_run_id": recorded_open_run_id,
                    "reported_tokens": usage.known_tokens(),
                    "responses_with_unknown_usage": usage.unknown_requests(),
                    "configured_worker": context.map(|(worker, _)| worker),
                    "next_action": context.map(|(_, action)| action),
                });
                if let Some(reviewer) = &goal.reviewer {
                    snapshot["reviewer"] = json!({
                        "peer": reviewer.dispatch.peer, "attempt_id": reviewer.dispatch.attempt_id,
                        "receipt_recorded": reviewer.receipt.is_some(), "state": reviewer.last_state,
                        "last_observed_at_ms": reviewer_observed_at,
                    });
                }
                Ok((GoalStatusView::Json(snapshot), terminal))
            });
                match result {
                    Ok((snapshot, terminal)) => {
                        if previous.as_ref() != Some(&snapshot) {
                            match &snapshot {
                                GoalStatusView::Json(value) => println!("{value}"),
                                GoalStatusView::Human {
                                    goal,
                                    last_check,
                                    reviewer_observed_at,
                                    recorded_open_run,
                                } => {
                                    println!(
                                        "{}",
                                        human_goal_status(
                                            &session,
                                            goal,
                                            *last_check,
                                            *reviewer_observed_at,
                                            *recorded_open_run,
                                        )
                                    );
                                }
                            }
                            if std::io::Write::flush(&mut std::io::stdout()).is_err() {
                                return ExitCode::from(1);
                            }
                            previous = Some(snapshot);
                        }
                        if terminal || tokio::time::Instant::now() >= deadline {
                            break ExitCode::SUCCESS;
                        }
                        tokio::time::sleep_until(
                            (tokio::time::Instant::now() + std::time::Duration::from_millis(250))
                                .min(deadline),
                        )
                        .await;
                    }
                    Err(e) => break fail(&e, jsonl),
                }
            }
        }
        Cmd::ObserveConsumer {
            declaration,
            cursor,
            limit,
        } => print_observation(soulsteads_harness::journal::consumer::read_page(
            &declaration,
            &home,
            &loaded.config.agent.id,
            limit,
            cursor.as_deref(),
        )),
        Cmd::CancelRun { session, run } => {
            if !loaded.config.limits.local_run_control {
                return fail(
                    &HarnessError::Config(
                        "set limits.local_run_control = true before starting the run".into(),
                    ),
                    true,
                );
            }
            let store = SessionStore::new(&home, &loaded.config.agent.id);
            match soulsteads_harness::journal::cancel_control::request(&store, &session, &run) {
                Ok(()) => {
                    println!(
                        "{}",
                        json!({"type":"run_cancellation_requested", "session_id":session, "run_id":run})
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e, true),
            }
        }
        Cmd::Show { session, human } => {
            let store = SessionStore::new(&home, &loaded.config.agent.id);
            // Read-only: never repairs or creates anything. Repair happens only when a run owns the session.
            let live = match store.writer_live(&session) {
                Ok(l) => l,
                Err(e) => return fail(&e, jsonl),
            };
            let shown = store
                .inspect(&session)
                .and_then(|st| store.records_with_ts(&session).map(|r| (st, r)));
            match shown {
                Ok((st, recs)) => {
                    let runs = derive_runs(&recs, &st.dangling, live);
                    // A live writer may be mid-append: a partial final line is
                    // then NOT a torn tail, only a tail in flux.
                    let in_flux = live && (st.torn_tail.is_some() || st.unterminated_tail);
                    let torn = st.torn_tail.as_ref().filter(|_| !live);
                    let (model_failures, run_failures) =
                        ModelFailureCoverage::session_and_runs(recs.iter().map(|(_, r)| r));
                    let no_failures = ModelFailureCoverage::default();
                    let failures_for = |id: &str| run_failures.get(id).unwrap_or(&no_failures);
                    let run_coverage = RunUsageCoverage::by_run(recs.iter().map(|(_, r)| r));
                    let no_usage_records = RunUsageCoverage::default();
                    let coverage_for = |id: &str| run_coverage.get(id).unwrap_or(&no_usage_records);
                    let u = SessionUsage::from_record_iter(recs.iter().map(|(_, r)| r));
                    let compaction_responses =
                        ResponseCoverage::for_compaction(recs.iter().map(|(_, r)| r));
                    if human {
                        print!(
                            "{}",
                            soulsteads_harness::interactive::show_human(
                                &st,
                                &runs,
                                live,
                                &store.loose_state(Some(&session))
                            )
                        );
                        if let Some(fork) = &st.forked_from {
                            println!(
                                "forked from {} at record {} (no tools replayed or workspace restored)",
                                fork.parent_session_id, fork.parent_record
                            );
                        }
                        for m in &st.messages {
                            if let soulsteads_harness::provider::Message::UserImages {
                                images,
                                ..
                            } = m
                            {
                                for image in images {
                                    println!("{}", image.placeholder());
                                }
                            }
                        }
                        let list = soulsteads_harness::tasks::replay(recs.iter().map(|(_, r)| r));
                        if !list.is_empty() {
                            println!("tasks:");
                            for t in &list {
                                println!(
                                    "  {} [{}] {}{}",
                                    t.id,
                                    t.status,
                                    soulsteads_harness::interactive::terminal_safe(&t.title, false),
                                    if t.evidence.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" (evidence: {})", t.evidence.len())
                                    }
                                );
                            }
                        }
                        println!(
                            "usage (provider-reported, lower bound): {} tokens across worker {} / checker {} / compaction {} / children {} requests; {} request(s) with unknown usage",
                            u.known_tokens(),
                            u.worker.requests,
                            u.checker.requests,
                            u.compaction.requests,
                            u.children.requests,
                            u.unknown_requests()
                        );
                        if !runs.is_empty() {
                            println!(
                                "model usage coverage by run (recorded responses only, total request coverage unknown)"
                            );
                            for (i, run) in runs.iter().enumerate() {
                                let c = coverage_for(&run.run_id);
                                println!(
                                    "  run {}  worker {} observed / {} partial / {} missing | checker {} observed / {} partial / {} missing{}",
                                    i + 1,
                                    c.worker.observed,
                                    c.worker.partial,
                                    c.worker.missing,
                                    c.checker.observed,
                                    c.checker.partial,
                                    c.checker.missing,
                                    if c.unknown_tail {
                                        " (unknown tail)"
                                    } else {
                                        ""
                                    },
                                );
                            }
                        }
                        let coverage = &u.compaction_coverage;
                        if coverage.finished_without_decoded_response != 0
                            || u.compaction.requests != 0
                        {
                            println!(
                                "compaction coverage (session journal): responses {} observed / {} partial / {} missing; {} finished without a decoded response; {} without a recorded result",
                                compaction_responses.observed,
                                compaction_responses.partial,
                                compaction_responses.missing,
                                coverage.finished_without_decoded_response,
                                coverage.reservations_without_result
                            );
                        }
                        if model_failures.terminal_provider_failures_without_usage_record != 0 {
                            println!(
                                "model failure coverage (not billing): {} terminal provider failure(s) without a matching usage record; {} with a recorded HTTP status",
                                model_failures.terminal_provider_failures_without_usage_record,
                                model_failures.with_recorded_http_status,
                            );
                            for (i, run) in runs.iter().enumerate() {
                                if let Some(failures) = run_failures.get(run.run_id.as_str()) {
                                    println!(
                                        "  run {}: {} terminal provider failure(s) without a matching usage record; {} with a recorded HTTP status",
                                        i + 1,
                                        failures.terminal_provider_failures_without_usage_record,
                                        failures.with_recorded_http_status,
                                    );
                                }
                            }
                        }
                        return ExitCode::SUCCESS;
                    }
                    // Add diagnostic coverage here so budget errors keep their existing usage shape.
                    let mut usage = json!(u);
                    usage["compaction_coverage"]["responses"] = json!(compaction_responses);
                    println!(
                        "{}",
                        json!({"agent_id": st.agent_id, "session_id": st.session_id, "provider": st.provider, "model": st.model, "records": st.records,
                               "status": runs.last().map_or("no_runs", |r| r.status),
                               "forked_from": st.forked_from,
                               "runs": runs.iter().map(|r| json!({"run_id": r.run_id, "status": r.status, "engine_status": r.engine_status, "reason": r.reason,
                                   "legacy_no_admission_record": r.legacy_no_admission_record, "unknown_effect_attempts": r.unknown_effect_attempts, "tool_results": r.tool_results,
                                   "tool_outcomes": r.tool_outcomes, "provider_failure": r.provider_failure, "context_limit": r.context_limit,
                                   "model_usage_coverage": coverage_for(&r.run_id),
                                   "model_failure_coverage": failures_for(&r.run_id)})).collect::<Vec<_>>(),
                               "tasks": soulsteads_harness::tasks::replay(recs.iter().map(|(_, r)| r)),
                               "images": recs.iter().filter_map(|(_, r)| match r {
                                   soulsteads_harness::journal::Record::UserMessage { run_id, images, .. } => Some((run_id, images)),
                                   _ => None,
                               }).flat_map(|(run_id, images)| images.iter().map(move |i| json!({"run_id": run_id, "sha256": i.sha256, "mime": i.mime, "bytes": i.bytes}))).collect::<Vec<_>>(),
                               "usage": usage,
                               "model_failure_coverage": model_failures,
                               "usage_note": "provider-reported tokens only. unknown_requests counts responses with missing or partial usage and compaction reservations without a result. Per-run model_usage_coverage counts recorded worker and checker responses with both (observed), one (partial), or neither (missing) token fields. unknown_tail flags an open started run, a reconciled interruption, cancellation, or run deadline. usage.compaction_coverage.responses applies the same token-field counts at session level, separate from unfinished reservations and finishes without a decoded response. Total request coverage is unknown. Journal evidence cannot establish upstream receipt or billing.",
                               "compaction_charges": recs.iter().filter_map(|(_, r)| match r {
                                   soulsteads_harness::journal::Record::CompactionStarted { request } => Some(json!({"reservation": request})),
                                   soulsteads_harness::journal::Record::CompactionFinished { result } => Some(json!({"id":result.id,"status":result.status,"prompt_tokens":result.prompt_tokens,"completion_tokens":result.completion_tokens,"served_model":result.served_model,"summary_sha256":result.summary_sha256,"diagnostic":result.diagnostic.as_ref().map(|d| d.for_output())})),
                                   _ => None,
                               }).collect::<Vec<_>>(),
                               "writer_live": live,
                               "tail_in_flux": in_flux,
                               "note": if live { Some("another process holds this session's lock: a run is in progress, so the tail may be in flux and statuses are as of this read") } else { None },
                               "open_run": st.open_run,
                               "torn_tail": torn.map(|t| json!({"offset": t.offset, "bytes": t.bytes, "possible_tool_attempt": t.possible_tool_attempt})),
                               "unterminated_tail": st.unterminated_tail && !live,
                               "state_permissions_loose": store.loose_state(Some(&session)).iter().map(|(p, m)| json!({"path": p.to_string_lossy(), "mode": format!("{m:04o}")})).collect::<Vec<_>>(),
                               "open_command_jobs": st.open_jobs.iter().map(|j| json!({"job_id": j.job_id, "run_id": j.run_id, "start_attempt": j.start_attempt, "outcome": "unknown"})).collect::<Vec<_>>(),
                               "interrupted_attempts": st.dangling.iter().map(|d| json!({"attempt_id": d.attempt_id, "call_id": d.call_id, "tool": d.name, "run_id": d.run_id, "inferred_from_torn_tail": d.from_torn_tail})).collect::<Vec<_>>()})
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e, jsonl),
            }
        }
        Cmd::Children {
            session,
            child,
            group,
            result,
            max_bytes,
            snapshot_root,
            human,
        } => {
            let Some(policy) = loaded.config.delegation.as_ref() else {
                return fail(
                    &HarnessError::Config(
                        "child inspection requires operator delegation policy".into(),
                    ),
                    jsonl,
                );
            };
            let store = SessionStore::new(&home, &loaded.config.agent.id);
            match soulsteads_harness::journal::children::inspect(
                &store,
                &session,
                policy,
                child.as_deref(),
                group.as_deref(),
                result,
                max_bytes,
                snapshot_root.as_deref(),
            ) {
                Ok(view) => {
                    if human {
                        print!("{}", soulsteads_harness::journal::children::human(&view));
                    } else {
                        println!("{view}");
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e, jsonl),
            }
        }
        Cmd::Jobs {
            session,
            run,
            job,
            output,
            max_bytes,
        } => {
            use soulsteads_harness::journal::jobs;
            let store = SessionStore::new(&home, &loaded.config.agent.id);
            let job = job.as_deref();
            let max_bytes = max_bytes.min(1024 * 1024);
            let view = match run {
                Some(run) => jobs::inspect_run(&store, &session, &run, job, output, max_bytes),
                None => jobs::inspect(&store, &session, job, output, max_bytes),
            };
            match view {
                Ok(v) => {
                    println!("{v}");
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e, jsonl),
            }
        }
        Cmd::Evidence {
            session,
            tool,
            arguments,
            allow_instruction_change,
            allow_grants_change,
        } => {
            if arguments.len() > 4096 {
                return fail(
                    &HarnessError::Config("evidence input exceeds 4096 bytes".into()),
                    jsonl,
                );
            }
            let args = match serde_json::from_str(&arguments) {
                Ok(v) => v,
                Err(_) => {
                    return fail(
                        &HarnessError::Config("invalid evidence JSON arguments".into()),
                        jsonl,
                    );
                }
            };
            let engine = match soulsteads_harness::build_offline_engine(&loaded, &home, None) {
                Ok(e) => e,
                Err(e) => return fail(&e, jsonl),
            };
            match engine
                .inspect_evidence(
                    &RunRequest {
                        task: String::new(),
                        session_id: Some(session),
                        ack_interrupted: vec![],
                        allow_instruction_change,
                        allow_grants_change,
                    },
                    &tool,
                    &args,
                )
                .await
            {
                Ok(text) => {
                    println!("{text}");
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e, jsonl),
            }
        }
        Cmd::Context {
            cmd:
                ContextCmd::Compact {
                    session,
                    allow_instruction_change,
                    allow_grants_change,
                    sel,
                },
        } => {
            let workspace = match apply_selection(&mut loaded, &home, &sel) {
                Ok(w) => w,
                Err(e) => return fail(&e, jsonl),
            };
            // No MCP connection/tool server startup for summarization.
            let engine = match build_engine_with(
                &loaded,
                &home,
                Arc::new(JsonlSink),
                EngineOptions {
                    workspace,
                    ..Default::default()
                },
            ) {
                Ok(e) => e,
                Err(e) => return fail(&e, jsonl),
            };
            let cancel = CancellationToken::new();
            let c = cancel.clone();
            tokio::spawn(async move {
                let mut term =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {},
                    _ = async { match term.as_mut() { Some(t) => { t.recv().await; }, None => std::future::pending::<()>().await } } => {},
                }
                c.cancel();
            });
            match engine
                .compact(
                    RunRequest {
                        task: String::new(),
                        session_id: Some(session),
                        ack_interrupted: vec![],
                        allow_instruction_change,
                        allow_grants_change,
                    },
                    cancel,
                )
                .await
            {
                Ok(s) => {
                    println!(
                        "{}",
                        json!({"kind":"semantic_summary_completed", "task_completed":false, "selection":s})
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e, jsonl),
            }
        }
        Cmd::Context {
            cmd:
                ContextCmd::Preview {
                    input,
                    session,
                    ack,
                    allow_instruction_change,
                    allow_grants_change,
                    sel,
                    destination,
                    format,
                },
        } => {
            let input = if input == "-" {
                let mut s = String::new();
                if let Err(e) = std::io::stdin().read_to_string(&mut s) {
                    return fail(
                        &HarnessError::Io(format!("reading the input from stdin: {e}")),
                        jsonl,
                    );
                }
                s
            } else {
                input
            };
            if input.is_empty() {
                return fail(
                    &HarnessError::Config("context preview: the input is empty (give the next message, or `-` for stdin)".into()),
                    jsonl,
                );
            }
            let workspace = match apply_selection(&mut loaded, &home, &sel) {
                Ok(w) => w,
                Err(e) => return fail(&e, jsonl),
            };
            let engine = match soulsteads_harness::build_offline_engine(&loaded, &home, workspace) {
                Ok(e) => e,
                Err(e) => return fail(&e, jsonl),
            };
            let p = match engine.preview_next(&RunRequest {
                task: input,
                session_id: session,
                ack_interrupted: ack,
                allow_instruction_change,
                allow_grants_change,
            }) {
                Ok(p) => p,
                Err(e) => return fail(&e, jsonl),
            };
            let destination = destination.then(|| {
                PreviewDestination::new(&loaded.config.provider, engine.provider.capabilities())
            });
            match format {
                PreviewFormat::Json => {
                    #[derive(serde::Serialize)]
                    struct Report<'a> {
                        #[serde(flatten)]
                        preview: &'a soulsteads_harness::engine::ContextPreview,
                        #[serde(skip_serializing_if = "Option::is_none")]
                        destination: Option<PreviewDestination>,
                    }
                    let report = Report {
                        preview: &p,
                        destination,
                    };
                    println!("{}", serde_json::to_string(&report).unwrap_or_default())
                }
                PreviewFormat::Text => print!("{}", preview_text(&p, destination.as_ref())),
            }
            ExitCode::from(if p.verdict == "would_refuse" { 6 } else { 0 })
        }
        Cmd::Steer {
            session,
            text,
            child,
        } => {
            use soulsteads_harness::followup as fu;
            let store = SessionStore::new(&home, &loaded.config.agent.id);
            let body = if text == "-" {
                let mut b = String::new();
                match std::io::Read::read_to_string(
                    &mut std::io::Read::take(std::io::stdin(), fu::MAX_FOLLOWUP_BYTES as u64 + 1),
                    &mut b,
                ) {
                    Ok(_) => b,
                    Err(_) => return steer_rejected("invalid_input", "stdin is not valid UTF-8"),
                }
            } else {
                text
            };
            let result = if let Some(handle) = child {
                match loaded.config.delegation.as_ref() {
                    Some(policy) => fu::enqueue_child(&store, &session, policy, &handle, &body),
                    None => Err(no_child_policy()),
                }
            } else {
                // Follow-ups are delivered only to a live run (a resume rejects
                // what a dead owner left), so an idle session is refused up front.
                match store.writer_live(&session) {
                    Ok(false)
                        if store
                            .path(&session)
                            .is_ok_and(|p| soulsteads_harness::private::is_file(&home, &p)) =>
                    {
                        return steer_rejected(
                            "session_not_running",
                            "no run holds the session; a follow-up is delivered only to a live run",
                        );
                    }
                    Err(e) => return steer_rejected(fu::reject_code(&e), &e.to_string()),
                    _ => {}
                }
                fu::enqueue(&store, &session, &body, None)
            };
            match result {
                Ok(q) => {
                    println!(
                        "{}",
                        json!({"followup_id": q.followup_id, "seq": q.seq, "state": q.state, "reason": null})
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => steer_rejected(fu::reject_code(&e), &e.to_string()),
            }
        }
        Cmd::SteerStatus {
            session,
            followup_id,
            child,
        } => {
            use soulsteads_harness::followup as fu;
            let store = SessionStore::new(&home, &loaded.config.agent.id);
            let result = if let Some(handle) = child {
                resolve_child(&store, &session, loaded.config.delegation.as_ref(), &handle)
                    .and_then(|target| fu::child_status(&target, &followup_id))
            } else {
                fu::status(&store, &session, &followup_id)
            };
            match result {
                Ok(Some(mut v)) => {
                    v["followup_id"] = json!(followup_id);
                    println!("{v}");
                    ExitCode::SUCCESS
                }
                Ok(None) => {
                    println!(
                        "{}",
                        json!({"followup_id": followup_id, "state": "unknown", "reason": "no journal record and no queued file"})
                    );
                    ExitCode::from(2)
                }
                Err(e) => fail(&e, true),
            }
        }
        Cmd::Doctor(_) => unreachable!("handled before regular profile loading"),
        Cmd::Capabilities => match build_engine(&loaded, &home, Arc::new(JsonlSink)) {
            Ok(e) => {
                let provider = e.provider.capabilities();
                let image_wire = if provider.provider == "openai-responses" {
                    "OpenAI Responses input_image data URLs"
                } else {
                    "openai-compatible image_url data URIs"
                };
                let mut report = json!({"provider": provider, "granted_tools": e.policy.granted_tools,
                "limits": {"max_turns": e.policy.limits.max_turns, "max_tool_calls": e.policy.limits.max_tool_calls, "deadline_secs": e.policy.limits.deadline_secs},
                "approval": e.policy.approval.iter().map(|(k, v)| (k.clone(), v.as_str())).collect::<std::collections::BTreeMap<_, _>>(),

                "protocols": {"acp": true, "acp_note": "ACP v1 over stdio or WebSocket and Streamable HTTP via acp --listen; see docs/PROTOCOLS.md", "mcp": {"client": true, "server": false, "servers_configured": e.grants.tools.iter().filter(|t| t.starts_with("mcp_server:")).collect::<Vec<_>>(), "matrix": soulsteads_harness::mcp::client_matrix()}, "a2a": {"server": "A2A server (declared subset): JSON-RPC binding, spec 1.0; `a2a serve`, off unless [a2a] enabled = true", "enabled": loaded.config.a2a.enabled, "client": loaded.config.grants_a2a_send(), "read_client": {"get": loaded.config.grants_a2a_get(), "wait": loaded.config.grants_a2a_wait()}, "push_notifications": false, "other_bindings": false}, "agent_skills": {"supported": true, "spec": "agentskills.io specification (see docs/PROTOCOLS.md)", "roots_configured": loaded.config.skills.roots.len(), "skills_found": e.skills.as_ref().map_or(0, |s| s.skills.len()), "skipped_packages": e.skills.as_ref().map_or(0, |s| s.diagnostics.len()), "script_execution": false, "allowed_tools_is_a_grant": false, "remote_install": false}},
                "followups": {
                    "jobs": e.jobs.is_some(),
                    "job_notification_injection": e.jobs.is_some(),
                    "steering": {"supported": true, "delivery": if loaded.config.acp.steering { "CLI and same-connection ACP inbox" } else { "cli-inbox only; not via ACP/A2A" }, "commands": ["steer", "steer-status"], "acp_enabled": loaded.config.acp.steering, "max_bytes": soulsteads_harness::followup::MAX_FOLLOWUP_BYTES, "max_queued": soulsteads_harness::followup::MAX_QUEUE_DEPTH, "target": "a live run only", "owned_child_option": "--child HANDLE selects the active owned child of a parent session"}
                },
                "sandbox": "none: workspace path checks only, not an OS sandbox",
                "known_tools": soulsteads_harness::config::KNOWN_TOOLS,
                "context": {"max_context_bytes": e.policy.limits.max_context_bytes, "unit": "message_content_bytes", "applies_to": "working-agent turn requests (before_stop checker requests are not measured)", "strategy": "older images and tool results, then older text, may be elided from the request; newest user message is protected; serialized image parts count", "semantic_compaction": "explicit context compact; validated summary + original user anchors with image placeholders + recent tail; compacted sessions enforce the context ceiling without text elision", "auto_compact_bytes": e.policy.limits.auto_compact_bytes, "auto_compaction": "opt-in before a resumed run and after eligible tool rounds; excluded for A2A and delegated sessions"},
                "images": {"vision": provider.vision, "source": "operator declaration; provider acceptance is unprobed", "types": ["image/png", "image/jpeg", "image/gif", "image/webp"], "max_image_bytes": e.policy.limits.max_image_bytes, "max_images_per_message": e.policy.limits.max_images_per_message, "max_provider_image_part_bytes": soulsteads_harness::image::MAX_REQUEST_IMAGE_BYTES, "max_acp_frame_bytes": soulsteads_harness::acp::MAX_FRAME_BYTES, "ingress": ["run --image PATH", "acp inline base64 image blocks"], "uri_fetch": false, "storage": "content-addressed private sidecar <session>.images/<sha256>; the journal records references only", "wire": image_wire},
                "usage": {"journaled": "per successful model response (working agent and before_stop checker), plus compaction and delegation-child responses", "unit": "provider-reported tokens; missing usage is unknown, never zero; not a currency", "report": "show (json: usage, usage_note)", "max_session_tokens": e.policy.limits.max_session_tokens, "ceiling": "checked before each request on recorded usage; the crossing request finishes (one-request overshoot); unknown usage makes it unverifiable and refuses the next request; children are counted but not stopped mid-flight"},
                "commands": {
                    "granted": e.policy.granted_tools.contains("run_command"),
                    "sandbox": loaded.config.commands.as_ref().map(|c| c.mode().as_str()),
                    "landlock_abi": soulsteads_harness::sandbox::landlock_abi(),
                    "allow": loaded.config.commands.as_ref().map(|c| c.allow.clone()),
                    "approval": e.policy.granted_tools.contains("run_command").then(|| e.policy.effective_approval("run_command", soulsteads_harness::tools::Effect::Mutating).as_str()),
                    "note": "the workspace is only the working directory: `none` = UNCONFINED (full operator privileges); `landlock` = writes only beneath the workspace + declared paths, TCP denied unless network = true; reads and UDP are NOT confined; no shell",
                    "jobs": {
                        "granted": e.jobs.is_some(),
                        "policy": e.jobs.as_ref().map(|j| &j.cfg),
                        "identity": e.jobs.as_ref().map(|j| j.cfg.identity()),
                        "approval": e.jobs.as_ref().map(|_| e.policy.effective_approval("job_start", soulsteads_harness::tools::Effect::Mutating).as_str()),
                        "note": "run-owned background jobs: same argv/sandbox/env/cwd rules; killed and reaped when the run ends; never relaunched; lost jobs need --ack-interrupted; inspect with `jobs`"
                    }
                }});
                let before_tool = loaded.config.hooks.before_tool;
                let formats = loaded.config.skills.root_formats();
                if let Some(set) = e.skills.as_ref().filter(|_| {
                    formats
                        .iter()
                        .any(|format| *format != soulsteads_harness::skills::SkillFormat::Portable)
                }) {
                    let skills = &mut report["protocols"]["agent_skills"];
                    let mixed = formats.windows(2).any(|pair| pair[0] != pair[1]);
                    if mixed {
                        skills["format"] = json!("mixed");
                        skills["root_formats"] = json!(formats);
                    } else {
                        skills["format"] = json!(formats[0]);
                    }
                    skills["packages"] = json!(set.skills.iter().map(|s| {
                        let mut package = json!({
                            "name": s.name, "path": s.dir_name, "user_invocable": s.user_invocable, "model_invocable": s.model_invocable
                        });
                        if mixed {
                            package["format"] = json!(s.format);
                        }
                        package
                    }).collect::<Vec<_>>());
                    skills["diagnostics"] = json!(set.diagnostics);
                }
                if before_tool.is_configured() {
                    report["hooks"] = json!({"before_tool": before_tool});
                }
                println!("{report}");
                ExitCode::SUCCESS
            }
            Err(e) => fail(&e, true),
        },
    }
}

fn edit_output(result: std::io::Result<serde_json::Value>) -> ExitCode {
    match result {
        Ok(value) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&value).expect("edit output serializes")
            );
            if value["status"] == "incomplete" {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(error) => {
            eprintln!(
                "Workspace edit: {}",
                terminal_safe(&error.to_string(), false)
            );
            ExitCode::FAILURE
        }
    }
}

async fn execute_workspace_edit(
    loaded: &soulsteads_harness::config::Loaded,
    home: &std::path::Path,
    command: WorkspaceEditCmd,
) -> ExitCode {
    use soulsteads_harness::workspace_edit;
    let result = async {
        enum Source {
            Edits(PathBuf),
            Revert(String),
            History { session: String, run: Option<String> },
            Turn { session: String, run: String, edit: String },
        }
        let (source, workspace, confirm) = match command {
            WorkspaceEditCmd::Preview { edits, workspace } => (Source::Edits(edits), workspace, None),
            WorkspaceEditCmd::Apply { edits, workspace, confirm } => (Source::Edits(edits), workspace, Some(confirm)),
            WorkspaceEditCmd::Revert { id, workspace, confirm } => (Source::Revert(id), workspace, confirm),
            WorkspaceEditCmd::History { session, run, workspace } => (Source::History { session, run }, workspace, None),
            WorkspaceEditCmd::Turn { session, run, edit, workspace, confirm } => (Source::Turn { session, run, edit }, workspace, confirm),
            WorkspaceEditCmd::Recover { .. } => unreachable!("handled without the agent config"),
        };
        let policy = soulsteads_harness::policy::Policy::new(&loaded.config.grants, &loaded.config.limits);
        policy.authorize_tool(workspace_edit::TOOL).map_err(std::io::Error::other)?;
        if policy.approval_mode(workspace_edit::TOOL) == soulsteads_harness::policy::ApprovalMode::Deny
            || matches!(loaded.config.hooks.before_tool.mutating, Some(soulsteads_harness::config::ApprovalFloor::Deny))
        {
            return Err(std::io::Error::other("edit_files is denied by operator policy"));
        }
        let allowed = loaded.config.grants.workspace.as_deref().ok_or_else(|| std::io::Error::other("edit_files requires grants.workspace"))?;
        let workspace = soulsteads_harness::permitted_workspace(loaded, workspace.as_deref().unwrap_or(allowed))
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        soulsteads_harness::check_workspace_edit_authority(loaded, home, &workspace)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let store = SessionStore::new(home, &loaded.config.agent.id).with_single_link(true);
        if let Source::History { session, run } = &source {
            return workspace_edit::history::list(&store, session, &workspace, run.as_deref());
        }
        let _turn_lock = match (&source, &confirm) {
            (Source::Turn { session, .. }, Some(_)) => {
                Some(store.lock_existing_for_read(session).map_err(std::io::Error::other)?)
            }
            _ => None,
        };
        let cancel = CancellationToken::new();
        let cap = loaded.config.limits.max_write_bytes;
        let (review, next) = match &source {
            Source::Edits(edits) => {
                let request = if edits == std::path::Path::new("-") {
                    workspace_edit::read_edits(std::io::stdin().lock())?
                } else {
                    workspace_edit::read_edits(std::fs::File::open(edits)?)?
                };
                (workspace_edit::preview(&workspace, request, cap, &cancel)?,
                    "Use workspace-edit apply with the same profile, home, request and --confirm.")
            }
            Source::Revert(id) => (workspace_edit::preview_revert(home, &workspace, id, cap, &cancel)?,
                "Repeat workspace-edit revert with the same profile, home, workspace and --confirm."),
            Source::Turn { session, run, edit } => (
                workspace_edit::history::preview(&store, session, run, edit, &workspace, cap, &cancel)?,
                "Repeat workspace-edit turn with the same session, run, edit ID, profile, home, workspace and --confirm.",
            ),
            Source::History { .. } => unreachable!("handled as an offline listing"),
        };
        let selection = review.cli_confirmation(loaded, home)?;
        if let Some(expected) = confirm {
            if expected != selection.code { return Err(std::io::Error::other("The files, edit request, profile or recovery home changed. Preview again.")); }
            let home = selection.home;
            let stop = cancel.clone();
            let mut worker = tokio::task::spawn_blocking(move || workspace_edit::apply(&home, review, &stop));
            let report = tokio::select! {
                report = &mut worker => report,
                _ = tokio::signal::ctrl_c() => {
                    cancel.cancel();
                    worker.await
                }
            }.map_err(std::io::Error::other)??;
            Ok(serde_json::to_value(report)?)
        } else {
            let mut output = serde_json::json!({"status": "review", "workspace": workspace, "confirmation": selection.code,
                "agent": loaded.config.agent.id, "profile": selection.profile, "home": selection.home,
                "files": review.changes(), "next": next});
            if let Source::Turn { session, run, edit } = source {
                output["turn"] = serde_json::json!({"session": session, "run": run, "reverts": edit});
            }
            Ok(output)
        }
    }.await;
    edit_output(result)
}

fn resolve_child(
    store: &SessionStore,
    session: &str,
    policy: Option<&soulsteads_harness::engine::delegation::DelegationConfig>,
    handle: &str,
) -> Result<soulsteads_harness::journal::children::SteeringTarget, HarnessError> {
    let policy = policy.ok_or_else(no_child_policy)?;
    soulsteads_harness::journal::children::steering_target(store, session, policy, handle)
}

fn no_child_policy() -> HarnessError {
    HarnessError::Config("child steering requires operator delegation policy".into())
}

fn steer_rejected(code: &str, why: &str) -> ExitCode {
    println!(
        "{}",
        json!({"followup_id": null, "seq": null, "state": "rejected", "reason": code, "detail": why})
    );
    ExitCode::from(2)
}

#[derive(serde::Serialize)]
struct PreviewDestination {
    provider: &'static str,
    model: Option<String>,
    origin: Option<String>,
    declared_streaming: bool,
    declared_vision: bool,
    declared_tool_calls: bool,
    probed: bool,
}

impl PreviewDestination {
    fn new(
        cfg: &soulsteads_harness::config::ProviderConfig,
        caps: soulsteads_harness::provider::Capabilities,
    ) -> Self {
        let origin = cfg
            .resolve_base_url()
            .ok()
            .and_then(|base| terminal_config::display_origin(&base));
        // Keep namespace/model:tag IDs, but omit URLs and local path prefixes.
        let displayable = terminal_config::model_id(&caps.model)
            && caps
                .model
                .split('/')
                .all(|part| !matches!(part, "" | "." | ".."));
        Self {
            provider: caps.provider,
            model: displayable.then_some(caps.model),
            origin,
            declared_streaming: caps.streaming,
            declared_vision: caps.vision,
            declared_tool_calls: caps.tool_calls,
            probed: false,
        }
    }
}

fn preview_text(
    p: &soulsteads_harness::engine::ContextPreview,
    destination: Option<&PreviewDestination>,
) -> String {
    let b = &p.protected;
    let verdict = match p.verdict {
        "fits" => "FITS",
        "would_refuse" => "WOULD BE REFUSED (not sent)",
        _ => "BOUND DISABLED (max_context_bytes = 0)",
    };
    let target = match &p.session {
        Some(s) => format!("session {}", s.session_id),
        None => "new session".to_string(),
    };
    let mut out = format!("context preview: {verdict}\n");
    if let Some(s) = &p.semantic_compaction {
        out.push_str(&format!("semantic summary {}: original records 1..={}, {} retained user/state anchors, {} tail messages; no byte elision\n", s.id, s.covered_records, s.retained_user_messages, s.tail_messages));
    }

    out += &format!("  request     first model request of the next run ({target})\n");
    if let Some(d) = destination {
        let origin = d.origin.as_deref().unwrap_or("(hidden)");
        let model = d.model.as_deref().unwrap_or("(hidden)");
        out += &format!(
            "  destination {} · {model} · {origin} (path omitted)\n",
            d.provider
        );
        out += &format!(
            "  declared    streaming {} · vision {} · tool calls {} (no server probe)\n",
            d.declared_streaming, d.declared_vision, d.declared_tool_calls
        );
    }
    out += &format!(
        "  limit       {} bytes of message content{}\n",
        p.max_context_bytes,
        if p.max_context_bytes == 0 {
            " (off)"
        } else {
            ""
        }
    );
    out += &format!(
        "  size        {} bytes before elision, {} after ({} older message(s), {} bytes elided)\n",
        p.before_bytes, p.after_bytes, p.elided_messages, p.elided_bytes
    );
    out += &format!(
        "  protected   system {} | newest user {} | unanswered tool results {} ({} bytes) | other {}\n",
        b.system_bytes,
        b.latest_user_bytes,
        b.trailing_tool_results,
        b.trailing_tool_bytes,
        b.other_bytes
    );
    out += &format!("  input       {} bytes\n", p.input_bytes);
    if let Some(window) = &p.model_window {
        out += &format!(
            "  model       ~{} of {} input tokens ({} tool schemas, {} framing; {})\n",
            window.estimated_input_tokens,
            window.input_budget_tokens,
            window.estimated_schema_tokens,
            window.estimated_framing_tokens,
            if window.exceeds_estimated_budget {
                "over estimate"
            } else {
                "within estimate"
            }
        );
    }

    if let Some(s) = &p.session {
        let mut notes = vec![];
        if s.interrupted_run_to_close {
            notes.push("its unfinished run would first be recorded as interrupted".to_string());
        }
        if s.torn_tail_to_repair {
            notes.push("a torn journal tail would first be repaired".to_string());
        }
        if s.acknowledged_uncertain_results + s.not_executed_results > 0 {
            notes.push(format!(
                "{} uncertain and {} not-executed result(s) would be recorded",
                s.acknowledged_uncertain_results, s.not_executed_results
            ));
        }
        out += &format!(
            "  session     {} records, {} history messages{}\n",
            s.records,
            s.history_messages,
            if notes.is_empty() {
                String::new()
            } else {
                format!("; {}", notes.join("; "))
            }
        );
    }
    out += &format!("  remedy      {}\n", p.remedy);
    out += &format!("  scope       {}\n", p.scope);
    out
}

fn exit_code(s: RunStatus) -> u8 {
    match s {
        RunStatus::Completed => 0,
        RunStatus::Failed => 3,
        RunStatus::Cancelled => 4,
        RunStatus::TimedOut => 5,
        RunStatus::LimitExceeded => 6,
        RunStatus::Uncertain => 7,
        RunStatus::Blocked => 8,
    }
}

/// Apply `--model`/`--workspace` (they can only narrow the config) and check
/// command authority. Shared by `run`/`chat` and `context preview`.
fn apply_selection(
    loaded: &mut soulsteads_harness::config::Loaded,
    home: &std::path::Path,
    sel: &Selection,
) -> Result<Option<PathBuf>, HarnessError> {
    if let Some(m) = &sel.model {
        if m.trim().is_empty() {
            return Err(HarnessError::MissingModel);
        }
        loaded.config.provider.model = Some(m.clone());
    }
    check_workspace_selection(loaded, home, sel.workspace.as_deref())
}

// Also used by the TUI wizard to validate the prospective profile without
// changing what it grants or starting a runtime.
fn check_workspace_selection(
    loaded: &soulsteads_harness::config::Loaded,
    home: &std::path::Path,
    requested: Option<&std::path::Path>,
) -> Result<Option<PathBuf>, HarnessError> {
    let workspace = match requested {
        Some(w) => {
            if loaded.config.grants.workspace.is_none() {
                return Err(HarnessError::Config(
                    "--workspace needs grants.workspace in the config (it can only narrow it)"
                        .into(),
                ));
            }
            Some(permitted_workspace(loaded, w)?)
        }
        None => None,
    };
    // Refuse before any effect (MCP servers are started next).
    soulsteads_harness::check_command_authority(loaded, home, workspace.as_deref())?;
    Ok(workspace)
}

/// Apply the explicit selection, connect MCP servers and build the engine.
/// The caller owns the returned MCP host and must shut it down.
async fn prepare(
    loaded: &mut soulsteads_harness::config::Loaded,
    home: &std::path::Path,
    sel: &Selection,
    sink: Arc<dyn EventSink>,
    approver: Option<Arc<dyn Approver>>,
    cancel: &CancellationToken,
    session: Option<&str>,
) -> Result<(Engine, Option<Arc<soulsteads_harness::mcp::McpHost>>), HarnessError> {
    let workspace = apply_selection(loaded, home, sel)?;
    if session.is_none() && loaded.config.skills.sync.is_some() {
        loaded.config.provider.resolve_model()?;
        loaded.config.provider.resolve_base_url()?;
        loaded.config.provider.resolve_api_key()?;
        soulsteads_harness::skill_sync::on_start(loaded, cancel).await?;
    }
    let host = if loaded.config.mcp_servers.is_empty() {
        None
    } else {
        Some(Arc::new(
            connect_mcp(loaded, &[], workspace.as_deref(), cancel).await?,
        ))
    };
    match build_engine_with(
        loaded,
        home,
        sink,
        EngineOptions {
            workspace,
            approver,
            client_mcp: vec![],
            mcp: host.clone(),
        },
    ) {
        Ok(e) => Ok((e, host)),
        Err(e) => {
            if let Some(h) = &host {
                h.shutdown().await;
            }
            Err(e)
        }
    }
}

const CHAT_HELP: &str = r"Chat commands

  /config               Set up a new local LLM profile or use /config start (TUI)
  /model                Review saved model profiles (TUI only)
  /storage              Review terminal preferences storage (TUI only)
  /status               Show the model, workspace, session and last turn
  /session              Print the session ID
  /agents                      Inspect peers and session evidence (TUI, F10)
  /sessions [all] [archived]   Browse project conversations (TUI only)
  /history <text>        Find saved project conversations (TUI only)
  /rename <title>         Give the current conversation a title (TUI only)
  /archive · /restore     Hide or return the current conversation (TUI only)
  /parent · /branches     Navigate conversation forks (TUI only)
  /timeline             Fork from a completed turn (TUI only)
  /resume <session>     Open a saved session (TUI only)
  /new                  Start a fresh chat with the current profile (TUI only)
  /compact              Summarize older context
  /skill <name> <task>   Use a configured skill for one turn
  /retry                Reattach to this session's Workboard goal
  /ack <attempt_id>     Acknowledge an uncertain tool attempt without replaying it
  /help                 Show this guide
  /exit                 Leave chat

During a turn or compaction, /stop or Ctrl-C cancels the work.
At the prompt, Ctrl-C exits (130). SIGTERM cancels work and exits (143).
End a line with a backslash to continue on the next line.";

fn unknown_tui_command(command: &str) -> String {
    // A full guide appended to the diagnostic can scroll the error itself
    // out of view. The terminal already has a scrollable /help panel.
    let command = terminal_safe(command, false);
    let end = command.floor_char_boundary(command.len().min(64));
    format!("unknown command {}. Use /help.", &command[..end])
}

fn queue_chat_ack(arguments: &str, ack: &mut Vec<String>) -> String {
    let ids: Vec<String> = arguments.split_whitespace().map(str::to_string).collect();
    if ids.is_empty() {
        return "usage: /ack <attempt_id> ... (see `show <session>`)".into();
    }
    let note = format!(
        "will acknowledge {} on the next turn",
        terminal_safe(&format!("{ids:?}"), false)
    );
    ack.extend(ids);
    note
}

fn reviewed_excerpt(
    loaded: &soulsteads_harness::config::Loaded,
    home: &std::path::Path,
    selection: &Selection,
    spec: &str,
) -> Result<soulsteads_harness::excerpt::Review, HarnessError> {
    let mut config = loaded.clone();
    let workspace = apply_selection(&mut config, home, selection)?;
    soulsteads_harness::excerpt::review(&config, home, workspace.as_deref(), spec)
}

fn is_session_navigation(command: &str) -> bool {
    matches!(
        command,
        "/sessions"
            | "/history"
            | "/resume"
            | "/new"
            | "/timeline"
            | "/fork"
            | "\0fork"
            | "/rename"
            | "/archive"
            | "/restore"
            | "/parent"
            | "/branches"
    )
}

async fn navigate_chat(
    ui: &Arc<terminal_ui::View>,
    store: &SessionStore,
    session: &mut Option<String>,
    command: &str,
    arguments: &str,
    loaded: &soulsteads_harness::config::Loaded,
    selection: &Selection,
) -> bool {
    let arguments = arguments.trim();
    if command == "/history" {
        if arguments.is_empty() {
            ui.notice("Use /history <text> to find saved project conversations.".into());
            return false;
        }
        let store = store.clone();
        let query = arguments.to_owned();
        let project = session_catalog::project(loaded, selection.workspace.as_deref());
        match tokio::task::spawn_blocking(move || {
            store.search_conversations(project?.as_deref(), &query, false, false, 32, true)
        })
        .await
        {
            Ok(Ok(found)) => ui.show_search(found, session.as_deref()),
            Ok(Err(error)) => ui.notice(format!("Could not search conversations: {error}")),
            Err(_) => ui.notice("Conversation search interrupted.".into()),
        }
        return false;
    }
    if command == "/attach" {
        let (config, selection, home, spec) = (
            loaded.clone(),
            selection.clone(),
            store.home().to_owned(),
            arguments.to_owned(),
        );
        match tokio::task::spawn_blocking(move || {
            reviewed_excerpt(&config, &home, &selection, &spec)
        })
        .await
        {
            Ok(Ok(review)) => ui.show_excerpt(review),
            Ok(Err(error)) => ui.notice(format!("Cannot attach: {error}")),
            Err(_) => ui.notice("Excerpt review interrupted.".into()),
        }
        return false;
    }
    if matches!(command, "/timeline" | "/fork") {
        if !arguments.is_empty() {
            ui.notice("usage: /timeline".into());
            return false;
        }
        let Some(parent) = session.clone() else {
            ui.notice("Open a session with a completed turn first.".into());
            return false;
        };
        let store = store.clone();
        match tokio::task::spawn_blocking(move || store.fork_turns(&parent)).await {
            Ok(Ok(turns)) => ui.show_timeline(turns),
            Ok(Err(error)) => ui.notice(format!("Could not open timeline: {error}")),
            Err(_) => ui.notice("Opening the timeline was interrupted.".into()),
        }
        return false;
    }
    if command == "\0fork" {
        let Some(turn) = ui.take_reviewed_turn() else {
            ui.notice("Open /timeline and review a turn first.".into());
            return false;
        };
        let mut config = loaded.clone();
        let selection = selection.clone();
        let home = store.home().to_owned();
        let result = tokio::task::spawn_blocking(move || {
            let workspace = apply_selection(&mut config, &home, &selection)?;
            let engine = soulsteads_harness::build_offline_engine(&config, &home, workspace)?;
            engine.fork_reviewed_turn(&turn)
        })
        .await;
        match result {
            Ok(Ok((id, source))) => {
                if let Err(error) = ui.switch_history(store, Some(&id)) {
                    ui.notice(format!("Created fork {id} but could not open it: {error}"));
                    return false;
                }
                ui.notice(format!(
                    "Opened fork {id} through record {}. Files unchanged.",
                    source.parent_record
                ));
                *session = Some(id);
                return true;
            }
            Ok(Err(error)) => ui.notice(format!("Could not fork: {error}")),
            Err(_) => ui.notice("Fork interrupted. Check /sessions.".into()),
        }
        return false;
    }
    if matches!(
        command,
        "/sessions" | "/rename" | "/archive" | "/restore" | "/branches"
    ) {
        let result = session_catalog::chat_command(command, arguments, session.as_deref());
        let cmd = match result {
            Ok(cmd) => cmd,
            Err(usage) => {
                ui.notice(usage.into());
                return false;
            }
        };
        let project = match session_catalog::project(loaded, selection.workspace.as_deref()) {
            Ok(path) => path,
            Err(error) => {
                ui.notice(format!("Could not open project: {error}"));
                return false;
            }
        };
        let store = store.clone();
        match tokio::task::spawn_blocking(move || cmd.run(&store, project.as_deref())).await {
            Ok(Ok(session_catalog::ResultView::Catalog(recent))) => {
                ui.show_sessions(recent, session.as_deref())
            }
            Ok(Ok(session_catalog::ResultView::Changed { id, action })) => {
                ui.notice(format!("{action} session {id}"))
            }
            Ok(Err(error)) => ui.notice(format!("Could not manage session: {error}")),
            Err(_) => ui.notice("Session operation interrupted.".into()),
        }
        return false;
    }
    let next = match command {
        "/parent" => {
            let Some(current) = session.clone().filter(|_| arguments.is_empty()) else {
                ui.notice("Use /parent in an open fork.".into());
                return false;
            };
            let parent = (|| {
                let project = session_catalog::project(loaded, selection.workspace.as_deref())?;
                let child = store.project_session(&current, project.as_deref())?;
                let origin = child.forked_from.ok_or_else(|| {
                    HarnessError::SessionInvalid("this session has no parent conversation".into())
                })?;
                store.project_session(&origin.parent_session_id, project.as_deref())?;
                Ok::<_, HarnessError>(origin.parent_session_id)
            })();
            match parent {
                Ok(id) => Some(id),
                Err(error) => {
                    ui.notice(format!("Could not open parent: {error}"));
                    return false;
                }
            }
        }
        "/resume" if soulsteads_harness::journal::valid_session_id(arguments) => {
            if session.as_deref() == Some(arguments) {
                ui.notice("This session is already open.".into());
                return false;
            }
            Some(arguments.to_owned())
        }
        "/new" if arguments.is_empty() => None,
        "/resume" => {
            ui.notice("usage: /resume <session-id>".into());
            return false;
        }
        _ => {
            ui.notice("usage: /new".into());
            return false;
        }
    };
    let store = store.clone();
    let target = next.clone();
    let view = ui.clone();
    match tokio::task::spawn_blocking(move || view.switch_history(&store, target.as_deref())).await
    {
        Ok(Ok(())) => {
            let message = next.as_ref().map_or_else(
                || "New chat. Type a message to begin.".to_owned(),
                |id| format!("Opened saved session {id}"),
            );
            *session = next;
            ui.notice(message);
            true
        }
        Ok(Err(error)) => {
            ui.notice(format!("Could not open saved session: {error}"));
            false
        }
        Err(_) => {
            ui.notice("Opening the saved session was interrupted.".into());
            false
        }
    }
}

fn reset_session_input(
    ui: &terminal_ui::View,
    input: &mut chat_input::ChatInput,
    acknowledgements: &mut Vec<String>,
) {
    let queued = input.discard_typeahead();
    if queued > 0 || !acknowledgements.is_empty() {
        ui.notice("Cleared queued input and acknowledgements from the previous chat.".into());
    }
    acknowledgements.clear();
}

fn transfer_model(
    loaded: &soulsteads_harness::config::Loaded,
    home: &std::path::Path,
    selection: &Selection,
    parent: &str,
    profile: &str,
    confirmation: Option<&str>,
) -> Result<terminal_config::ProfileChoice, HarnessError> {
    let mut choice = terminal_config::profiles(loaded, None, selection.model.as_deref())
        .map_err(|reason| HarnessError::Config(reason.into()))?
        .into_iter()
        .find(|candidate| candidate.id == profile)
        .ok_or_else(|| {
            HarnessError::Config(
                "Choose a compatible private sibling profile listed by /model.".into(),
            )
        })?;
    let mut config = loaded.clone();
    let workspace = apply_selection(&mut config, home, selection)?;
    let source = soulsteads_harness::build_offline_engine(&config, home, workspace.clone())?;
    config.config.provider = choice.configured_provider.clone();
    let target = soulsteads_harness::build_offline_engine(&config, home, workspace)?;
    let pin = format!("{}:{}", choice.id, choice.source_sha256);
    let review = source.continue_on_model(parent, &target, &pin, confirmation)?;
    choice.comparison.push(format!(
        "Source: {} through record {}",
        parent, review.forked_from.parent_record
    ));
    choice.comparison.push(format!(
        "{} messages including {} tool results · {} images ({} bytes)",
        review.messages, review.tool_results, review.images, review.image_bytes
    ));
    if review.forked_from.checkpoint.is_some() {
        choice
            .comparison
            .push("Includes a context checkpoint.".into());
    }
    choice
        .comparison
        .push("The next prompt sends this history. No tool replay.".into());
    choice.transfer = Some(review);
    Ok(choice)
}

#[allow(clippy::too_many_arguments)]
fn select_chat_profile(
    ui: &terminal_ui::View,
    loaded: &soulsteads_harness::config::Loaded,
    current: Option<&str>,
    selection: &Selection,
    session: &mut Option<String>,
    store: &SessionStore,
    choices: &mut Vec<terminal_config::ProfileChoice>,
    line: &str,
) -> Option<terminal_config::ProfileChoice> {
    if line.split_whitespace().next() == Some("/continue") {
        choices.clear();
        let Some(parent) = session.as_deref() else {
            ui.notice("Open a completed conversation first.".into());
            return None;
        };
        let Some(profile) = line
            .split_once(char::is_whitespace)
            .map(|(_, name)| name.trim())
            .filter(|name| !name.is_empty())
        else {
            ui.notice("Use /continue PROFILE.toml with a saved profile listed by /model.".into());
            return None;
        };
        match transfer_model(loaded, store.home(), selection, parent, profile, None) {
            Ok(choice) => {
                choices.push(choice);
                ui.show_profiles(choices);
            }
            Err(error) => ui.notice(format!("Cannot continue: {error}")),
        }
        return None;
    }
    if line.starts_with('/') {
        if !matches!(line, "/model" | "/profiles") {
            ui.notice("Use /model to review the saved profiles.".into());
            return None;
        }
        match terminal_config::profiles(loaded, current, selection.model.as_deref()) {
            Ok(mut profiles) => {
                ui.show_profiles(&mut profiles);
                *choices = profiles;
            }
            Err(error) => ui.notice(error.into()),
        }
        return None;
    }
    let index = line
        .strip_prefix("\0profile:")
        .and_then(|index| index.parse::<usize>().ok())
        .and_then(|index| index.checked_sub(1));
    let Some(index) = index.filter(|&index| index < choices.len()) else {
        ui.notice("Open /model and review a saved profile first.".into());
        return None;
    };
    let selected = choices.swap_remove(index);
    choices.clear();
    if let Some(review) = selected.transfer {
        let parent = &review.forked_from.parent_session_id;
        if session.as_ref() != Some(parent) {
            ui.notice("The active session changed. Review again.".into());
            return None;
        }
        match transfer_model(
            loaded,
            store.home(),
            selection,
            parent,
            &selected.id,
            Some(&review.confirmation),
        ) {
            Ok(mut confirmed) => {
                let id = confirmed.transfer.take()?.session_id?;
                if let Err(error) = ui.switch_history(store, Some(&id)) {
                    ui.notice(format!("Created child {id} but could not open it: {error}"));
                    return None;
                }
                ui.notice(format!("Opened child {id}. Send a prompt to continue."));
                *session = Some(id);
                confirmed.resume = true;
                return Some(confirmed);
            }
            Err(error) => ui.notice(format!("Cannot continue: {error}")),
        }
        return None;
    }
    Some(selected)
}

fn is_model_navigation(command: &str) -> bool {
    matches!(command, "/model" | "/profiles" | "/continue") || command.starts_with("\0profile:")
}

async fn review_chat_storage(
    ui: &terminal_ui::View,
    home: &std::path::Path,
    operation: &str,
    ctl: &std::sync::Mutex<ChatCtl>,
    wake: &CancellationToken,
) {
    let operation = operation.trim();
    if operation.is_empty() {
        let message = settings_storage::summary(home)
            .await
            .unwrap_or_else(|error| error.to_string());
        ui.show_storage_menu(message);
        return;
    }
    if !matches!(
        operation,
        "sqlite" | "postgres" | "sync" | "pull" | "publish"
    ) {
        ui.notice("Use /storage, /storage sqlite, /storage postgres, /storage sync, /storage pull or /storage publish.".into());
        return;
    }
    ctl.lock().unwrap().external_terminal = true;
    ui.close();
    let result = settings_storage::terminal_review(home, operation, wake).await;
    ctl.lock().unwrap().external_terminal = false;
    if wake.is_cancelled() {
        return;
    }
    if let Err(error) = ui.reopen() {
        eprintln!("Could not reopen the terminal: {error}");
        wake.cancel();
        return;
    }
    if !result.is_ok_and(|status| status.success()) {
        ui.notice("Settings review ended without a confirmed save. Use F8 or /storage to check the current storage.".into());
        return;
    }
    if let Ok(display) = settings_storage::display(home) {
        ui.set_display(display);
    }
    ui.notice(
        settings_storage::summary(home)
            .await
            .unwrap_or_else(|error| error.to_string()),
    );
}

async fn edit_chat_draft(
    ui: &terminal_ui::View,
    ctl: &std::sync::Mutex<ChatCtl>,
    wake: &CancellationToken,
) {
    ctl.lock().unwrap().external_terminal = true;
    let outcome = ui.edit_draft(wake).await;
    ctl.lock().unwrap().external_terminal = false;
    if let Err(error) = outcome {
        eprintln!("Could not reopen the terminal: {error}");
        wake.cancel();
    }
}

#[allow(clippy::too_many_arguments)]
async fn chat(
    mut loaded: soulsteads_harness::config::Loaded,
    home: PathBuf,
    mut sel: Selection,
    mut session: Option<String>,
    tui: bool,
    approve_ask: bool,
    mut allow_instruction_change: bool,
    mut allow_grants_change: bool,
    mut first_run: bool,
    create_parent: bool,
    mut startup_profile: Option<terminal_config::PendingFirstProfile>,
) -> ExitCode {
    if tui && !terminal_ui::View::supported() {
        return fail(
            &HarnessError::Io(
                "chat --tui needs an interactive terminal; use chat without --tui for pipes".into(),
            ),
            false,
        );
    }
    let view = tui.then(terminal_ui::View::new);
    if let Some(ui) = &view {
        match settings_storage::display(&home) {
            Ok(display) => ui.set_display(display),
            Err(error) => ui.notice(format!(
                "Using default terminal display preferences. {error}"
            )),
        }
    }
    macro_rules! notice {
        ($($arg:tt)*) => {
            if let Some(ui) = &view { ui.notice(format!($($arg)*)); } else { eprintln!($($arg)*); }
        };
    }
    let input_gate: chat_input::InputGate = Arc::default();
    let mut input = chat_input::ChatInput::new(input_gate.clone(), view.clone());
    let approver: Arc<dyn Approver> = if approve_ask {
        Arc::new(ApproveAll)
    } else if let Some(ui) = &view {
        ui.clone()
    } else {
        TtyApprover::with_chat_input_gate(input_gate)
    };
    // Signals, ONE handler for the whole chat, installed BEFORE anything
    // owned (an MCP child) can start: both streams are created (and so
    // registered with the kernel) synchronously here, not lazily when a task
    // first polls them. The task never exits the process (that would skip
    // cleanup): it records the condition and cancels; the code below stops,
    // shuts owned resources down and exits.
    // * during startup: SIGTERM -> 143, Ctrl-C -> 130; setup is cancelled
    //   (MCP connect aborts and kills what it started) and no turn starts;
    // * Ctrl-C during a turn: cancel that turn only; the chat continues;
    // * SIGTERM during a turn (incl. an approval wait): cancel it, start no
    //   further turn, exit 143; at the prompt: SIGTERM 143, Ctrl-C 130.
    use tokio::signal::unix::{signal, SignalKind};
    let (mut term, mut int) = match (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) {
        (Ok(t), Ok(i)) => (t, i),
        (Err(e), _) | (_, Err(e)) => {
            return fail(
                &HarnessError::Io(format!("cannot install signal handlers: {e}")),
                false,
            );
        }
    };
    let setup_cancel = CancellationToken::new();
    let ctl: Arc<std::sync::Mutex<ChatCtl>> = Arc::default();
    let wake = CancellationToken::new();
    let (ctl2, wake2, setup2) = (ctl.clone(), wake.clone(), setup_cancel.clone());
    let signal_view = view.clone();
    tokio::spawn(async move {
        loop {
            let is_term = tokio::select! {
                _ = int.recv() => false,
                _ = term.recv() => true,
            };
            let mut c = ctl2.lock().unwrap();
            if c.terminating.is_some() {
                continue;
            }
            if c.external_terminal && !is_term {
                // The foreground child receives the terminal interrupt directly.
                continue;
            }
            match (&c.current, is_term) {
                (Some(tok), false) => {
                    if let Some(ui) = &signal_view {
                        ui.notice("Cancelling the current turn".into());
                    } else {
                        eprintln!("\n[cancelling the current turn]");
                    }
                    tok.cancel();
                }
                (cur, _) => {
                    if let Some(tok) = cur {
                        if let Some(ui) = &signal_view {
                            ui.notice("Terminating: cancelling the current turn".into());
                        } else {
                            eprintln!("\n[terminating: cancelling the current turn]");
                        }
                        tok.cancel();
                    } else if signal_view.is_none() {
                        eprintln!();
                    }
                    c.terminating = Some(if is_term { 143 } else { 130 });
                    setup2.cancel();
                    wake2.cancel();
                }
            }
        }
    });
    let mut ack: Vec<String> = vec![];
    let session_store = SessionStore::new(&home, &loaded.config.agent.id);
    let mut profile_choices = Vec::new();
    let mut active_profile: Option<String> = None;
    let mut last_status = RunStatus::Completed;
    let mut last_turn: Option<RunStatus> = None;
    let exit = 'runtime: loop {
        let mut config_wizard = terminal_config::Wizard::new(
            first_run && active_profile.is_none(),
            create_parent,
            sel.workspace.clone(),
        );
        let needs_model_setup =
            terminal_config::needs_setup(&loaded.config.provider, sel.model.as_deref());
        let profile = active_profile
            .as_deref()
            .or_else(|| {
                loaded
                    .config_file
                    .file_name()
                    .and_then(|name| name.to_str())
            })
            .unwrap_or("(unnamed)");
        let profile = if sel.model.is_some() {
            format!("{profile} (model override)")
        } else {
            profile.to_owned()
        };
        // Opening a TUI, including configuration, is an inspect-only action.
        // Don't initialize the engine or start MCP until the operator submits work.
        if let Some(ui) = view.as_ref() {
            ui.set_draft_scope(
                &home,
                &loaded.config.agent.id,
                session_catalog::project(&loaded, sel.workspace.as_deref()),
            );
            let mut configured = loaded.config.provider.clone();
            if let Some(model) = &sel.model {
                configured.model = Some(model.clone());
            }
            let identity = OfflineIdentity::from_config(&configured).ok();
            ui.set_model(
                identity
                    .as_ref()
                    .map(|provider| provider as &dyn soulsteads_harness::provider::Provider),
                &profile,
            );
            let mut summary = if let Some(id) = session.as_deref() {
                ui.restore_history(&session_store, id)
            } else if needs_model_setup {
                "LLM setup is needed. Use /config to create an endpoint profile.".into()
            } else {
                format!(
                    "Agent: {} · Active model: {} · no session yet",
                    terminal_safe(&loaded.config.agent.id, false),
                    terminal_safe(
                        sel.model
                            .as_deref()
                            .or(loaded.config.provider.model.as_deref())
                            .unwrap_or("(not set)"),
                        false
                    )
                )
            };
            let label = loaded.config.agent.id.clone();
            if let Err(e) = ui.open(
                &label,
                if session.is_some() {
                    "Saved session · no work started"
                } else if needs_model_setup {
                    "LLM setup · no work started"
                } else {
                    "New chat · no work started"
                },
                session.as_deref(),
            ) {
                return fail(
                    &HarnessError::Io(format!("cannot open terminal UI: {e}")),
                    false,
                );
            }
            if needs_model_setup {
                ui.notice("LLM setup is needed. Use /config to create an endpoint profile.".into());
            }
            if first_run {
                ui.notice(
                    "First profile: no tools, workspace grants or MCP servers will be enabled."
                        .into(),
                );
            }
            if let Some(profile) = &startup_profile {
                ui.notice(profile.description());
            }
            loop {
                let next = tokio::select! {
                    biased;
                    _ = wake.cancelled() => {
                        ui.close();
                        std::process::exit(ctl.lock().unwrap().terminating.unwrap_or(130));
                    }
                    r = input.next() => r,
                };
                let line = match next {
                    Ok(Some(line)) => line,
                    Ok(None) => {
                        ui.close();
                        return ExitCode::SUCCESS;
                    }
                    Err(e) => {
                        ui.close();
                        return fail(
                            &HarnessError::Io(format!("cannot read terminal input: {e}")),
                            false,
                        );
                    }
                };
                let t = line.text.trim();
                let (command, arguments) = line.command();
                if command == terminal_ui::EDIT_DRAFT {
                    edit_chat_draft(ui, &ctl, &wake).await;
                    continue;
                }
                if config_wizard.active() && !matches!(command, "/config" | "/exit" | "/quit") {
                    ui.notice("Finish with /config save or /config cancel first.".into());
                    continue;
                }
                if first_run && command == "/config" && !config_wizard.active() {
                    match arguments.trim() {
                        "start" => {
                            let Some(profile) = startup_profile.take() else {
                                ui.notice("Use /config review to review the saved first profile before starting a chat.".into());
                                continue;
                            };
                            match profile.confirm(sel.model.as_deref()) {
                                Ok(config) => {
                                    if let Err(error) = check_workspace_selection(
                                        &config,
                                        &home,
                                        sel.workspace.as_deref(),
                                    ) {
                                        ui.notice(terminal_safe(&error.to_string(), false));
                                        continue;
                                    }
                                    let _ = ui.switch_history(&session_store, None);
                                    reset_session_input(ui, &mut input, &mut ack);
                                    loaded = config;
                                    session = None;
                                    allow_instruction_change = false;
                                    allow_grants_change = false;
                                    first_run = false;
                                    ui.notice(
                                        "Profile ready. Type a message to start your chat.".into(),
                                    );
                                    continue 'runtime;
                                }
                                Err(error) => ui.notice(error.into()),
                            }
                            continue;
                        }
                        "review" => {
                            startup_profile = match terminal_config::PendingFirstProfile::load(
                                &loaded.config_file,
                                create_parent,
                                sel.model.as_deref(),
                            ) {
                                Ok(profile) => {
                                    ui.notice(profile.description());
                                    Some(profile)
                                }
                                Err(error) => {
                                    ui.notice(error.into());
                                    None
                                }
                            };
                            continue;
                        }
                        "cancel" if startup_profile.is_some() => {
                            startup_profile = None;
                            ui.notice(
                                "Profile selection canceled. Use /config review to see it again."
                                    .into(),
                            );
                            continue;
                        }
                        _ => {}
                    }
                }
                if command == "/agents" {
                    ui.agents(
                        &loaded,
                        &home,
                        sel.workspace.as_deref(),
                        session.as_deref(),
                        arguments,
                        &wake,
                    )
                    .await;
                    continue;
                }
                if command == "/storage" {
                    review_chat_storage(ui, &home, arguments, &ctl, &wake).await;
                    continue;
                }
                if is_model_navigation(command) {
                    if let Some(choice) = select_chat_profile(
                        ui,
                        &loaded,
                        active_profile.as_deref(),
                        &sel,
                        &mut session,
                        &session_store,
                        &mut profile_choices,
                        t,
                    ) {
                        if !choice.resume {
                            let _ = ui.switch_history(&session_store, None);
                            session = None;
                        }
                        reset_session_input(ui, &mut input, &mut ack);
                        loaded.config.provider = choice.configured_provider;
                        active_profile = Some(choice.id);
                        sel.model = None;
                        allow_instruction_change = false;
                        allow_grants_change = false;
                        last_status = RunStatus::Completed;
                        last_turn = None;
                        continue 'runtime;
                    }
                    continue;
                }
                if command == "/attach" || is_session_navigation(command) {
                    if navigate_chat(
                        ui,
                        &session_store,
                        &mut session,
                        command,
                        arguments,
                        &loaded,
                        &sel,
                    )
                    .await
                    {
                        reset_session_input(ui, &mut input, &mut ack);
                        allow_instruction_change = false;
                        allow_grants_change = false;
                        summary = if let Some(id) = &session {
                            format!("Saved session {id}")
                        } else {
                            "New chat".into()
                        };
                        let _ = ui.open(&label, &summary, session.as_deref());
                    }
                    continue;
                }
                match command {
                    _ if t.is_empty() => {}
                    "/config" => {
                        ui.notice(config_wizard.command(arguments, &loaded, &home, sel.model.as_deref()));
                        if let Some((path, digest)) = config_wizard.take_first_saved() {
                            startup_profile = match terminal_config::PendingFirstProfile::load(&path, create_parent, sel.model.as_deref()) {
                                Ok(profile) if profile.matches_saved(&digest) => {
                                    ui.notice(profile.description());
                                    Some(profile)
                                }
                                Ok(_) => {
                                    ui.notice("The saved profile changed. Use /config review to review it again.".into());
                                    None
                                }
                                Err(error) => {
                                    ui.notice(error.into());
                                    None
                                }
                            };
                        }
                    }
                    "/exit" | "/quit" => {
                        ui.close();
                        return ExitCode::SUCCESS;
                    }
                    "/help" => ui.notice(format!(
                        "{CHAT_HELP}\nF2 toggles selected activity; F3/F4 choose a turn. Ctrl-P/Ctrl-N recall prompts."
                    )),
                    "/status" if arguments.is_empty() => {
                        ui.notice(format!("{summary}\nProfile: {}\nNo turn started in this chat.", terminal_safe(&profile, false)));
                    }
                    "/status" => ui.notice("usage: /status".into()),
                    "/session" => ui.notice(format!("Session: {}", terminal_safe(session.as_deref().unwrap_or("(none yet)"), false))),
                    "/stop" if arguments.is_empty() => {
                        ui.notice("No turn is running in this chat.".into());
                    }
                    "/stop" => ui.notice("usage: /stop".into()),
                    "/ack" => ui.notice(queue_chat_ack(arguments, &mut ack)),
                    "/retry" if !arguments.is_empty() => {
                        ui.notice("usage: /retry (uses the current session)".into());
                    }
                    "/retry" if approve_ask => {
                        ui.notice(
                            "[retry] reopen chat without --approve-ask to keep the original approval checks.".into()
                        );
                    }
                    "/compact" if !arguments.is_empty() => ui.notice("usage: /compact".into()),
                    "/skill" if arguments.trim_start().split_once(char::is_whitespace).is_none() => {
                        ui.notice("usage: /skill <name> <task>".into());
                    }
                    "/retry" | "/compact" | "/skill" if needs_model_setup && first_run => ui.notice("Set up a first profile with /config, then use /config start.".into()),
                    "/retry" | "/compact" | "/skill" if needs_model_setup => ui.notice("Configure the LLM, then reopen with the saved profile.".into()),
                    "/retry" | "/compact" | "/skill" => {
                        input.restore_next(line);
                        break;
                    }
                    c if c.starts_with('/') => ui.notice(unknown_tui_command(c)),
                    _ if needs_model_setup && first_run => ui.notice("Review the first profile with /config review or start setup with /config.".into()),
                    _ if needs_model_setup => ui.notice("Configure the LLM, then reopen with the saved profile.".into()),
                    _ => {
                        input.restore_next(line);
                        break;
                    }
                }
            }
        }
        let sink: Arc<dyn EventSink> = if let Some(ui) = &view {
            ui.clone()
        } else {
            Arc::new(TextSink::default())
        };
        let prepare_work = prepare(
            &mut loaded,
            &home,
            &sel,
            sink,
            Some(approver.clone()),
            &setup_cancel,
            session.as_deref(),
        );
        let prepared = if let Some(ui) = &view {
            ui.notice("Starting the runtime on request…".into());
            input.during(prepare_work, &setup_cancel).await
        } else {
            prepare_work.await
        };
        // Preparation can finish with a /stop already buffered in the terminal.
        let input_error = if prepared.is_ok() && !setup_cancel.is_cancelled() {
            input.poll_tui_startup_input(&setup_cancel).err()
        } else {
            None
        };
        // A startup /stop must discard the queued prompt even if MCP setup just
        // completed. Preserve the signal-specific exit codes when a signal won.
        let stop_code = ctl.lock().unwrap().terminating.or_else(|| {
            setup_cancel
                .is_cancelled()
                .then_some(i32::from(exit_code(RunStatus::Cancelled)))
        });
        let (mut engine, host) = match (prepared, stop_code) {
            (Ok(x), None) if input_error.is_none() => x,
            (Ok((engine, host)), code) => {
                // Drop the owners after bounded shutdown so any remaining process
                // group guards run even if graceful shutdown timed out.
                drop(engine);
                if let Some(h) = &host {
                    shutdown_bounded(h).await;
                }
                drop(host);
                if let Some(ui) = &view {
                    ui.close();
                }
                if let Some(code) = code {
                    std::process::exit(code);
                }
                let error = input_error.expect("startup input failed");
                return fail(&HarnessError::Io(format!("terminal input: {error}")), false);
            }
            // A cancelled connect already shut down what it had started.
            (Err(_), Some(code)) => {
                if let Some(ui) = &view {
                    ui.close();
                }
                std::process::exit(code);
            }
            (Err(e), None) => {
                if let Some(ui) = &view {
                    ui.close();
                }
                return fail(&e, false);
            }
        };
        let caps = engine.provider.capabilities();
        // Keep the human prompt off redirected stderr and preserve plain logs
        // for piped sessions, even when the other descriptor is a terminal.
        // SAFETY: isatty on standard descriptors.
        let interactive = unsafe { libc::isatty(0) == 1 && libc::isatty(2) == 1 };
        let workspace = terminal_safe(
            engine.grants.workspace.as_deref().unwrap_or("(none)"),
            false,
        );
        let agent = terminal_safe(&loaded.config.agent.id, false);
        let provider = terminal_safe(caps.provider, false);
        let model = terminal_safe(&caps.model, false);
        let banner = if interactive {
            format!(
                "Agent Harness · {agent} · {provider} / {model}\n  Workspace: {workspace}\n  /help for commands · /status for session details"
            )
        } else {
            format!(
                "soulsteads-harness chat: agent={agent} provider={} model={} workspace={workspace} tools={:?}",
                caps.provider, caps.model, engine.policy.granted_tools
            )
        };
        if let Some(ui) = &view {
            ui.set_model(Some(engine.provider.as_ref()), &profile);
            let workspace_label = engine
                .grants
                .workspace
                .as_deref()
                .unwrap_or("No workspace granted");
            if let Err(e) = ui.open(&agent, workspace_label, session.as_deref()) {
                if let Some(h) = &host {
                    shutdown_bounded(h).await;
                }
                return fail(
                    &HarnessError::Io(format!("cannot open terminal UI: {e}")),
                    false,
                );
            }
        } else {
            eprintln!("{}", terminal_safe(&banner, true));
            if let Some(s) = &session {
                eprintln!("continuing session {}", terminal_safe(s, false));
            }
        }
        // The process exit status also reflects invalid local commands and retry
        // outcomes. Do not present either as the result of a submitted chat turn.
        loop {
            if ctl.lock().unwrap().terminating.is_some() {
                break;
            }
            if interactive && view.is_none() {
                use std::io::Write as _;
                eprint!("you> ");
                let _ = std::io::stderr().flush();
            }
            let line = tokio::select! {
                r = input.next() => match r {
                    Ok(Some(line)) => line,
                    Ok(None) => break,
                    Err(error) => {
                        notice!("[input] {}", terminal_safe(&error.to_string(), false));
                        last_status = RunStatus::Failed;
                        break;
                    }
                },
                _ = wake.cancelled() => break,
            };
            let t = line.text.trim();
            if t.is_empty() {
                continue;
            }
            let (command, arguments) = line.command();
            if command == terminal_ui::EDIT_DRAFT {
                if let Some(ui) = &view {
                    edit_chat_draft(ui, &ctl, &wake).await;
                }
                continue;
            }
            if config_wizard.active() && !matches!(command, "/config" | "/exit" | "/quit") {
                notice!("Finish with /config save or /config cancel first.");
                continue;
            }
            if command == "/agents" {
                if let Some(ui) = &view {
                    ui.agents(
                        &loaded,
                        &home,
                        sel.workspace.as_deref(),
                        session.as_deref(),
                        arguments,
                        &wake,
                    )
                    .await;
                } else {
                    notice!("Use agents [SESSION] or chat --tui to inspect agent evidence.");
                }
                continue;
            }
            if command == "/storage" {
                if let Some(ui) = &view {
                    review_chat_storage(ui, &home, arguments, &ctl, &wake).await;
                } else {
                    notice!("Use settings storage or chat --tui to review terminal preferences storage.");
                }
                continue;
            }
            if is_model_navigation(command) {
                if let Some(ui) = &view {
                    if let Some(choice) = select_chat_profile(
                        ui,
                        &loaded,
                        active_profile.as_deref(),
                        &sel,
                        &mut session,
                        &session_store,
                        &mut profile_choices,
                        t,
                    ) {
                        if !choice.resume {
                            let _ = ui.switch_history(&session_store, None);
                            session = None;
                        }
                        reset_session_input(ui, &mut input, &mut ack);
                        drop(engine);
                        if let Some(host) = &host {
                            shutdown_bounded(host).await;
                        }
                        drop(host);
                        loaded.config.provider = choice.configured_provider;
                        active_profile = Some(choice.id);
                        sel.model = None;
                        allow_instruction_change = false;
                        allow_grants_change = false;
                        last_status = RunStatus::Completed;
                        last_turn = None;
                        continue 'runtime;
                    }
                } else {
                    notice!("Use chat --tui to review saved model profiles.");
                }
                continue;
            }
            if command == "/attach" || is_session_navigation(command) {
                if let Some(ui) = &view {
                    if navigate_chat(
                        ui,
                        &session_store,
                        &mut session,
                        command,
                        arguments,
                        &loaded,
                        &sel,
                    )
                    .await
                    {
                        reset_session_input(ui, &mut input, &mut ack);
                        allow_instruction_change = false;
                        allow_grants_change = false;
                        last_turn = None;
                    }
                } else {
                    notice!("Use chat --tui to switch sessions.");
                }
                continue;
            }
            let mut skill = None;
            let mut retry = None;
            let mut task = line.text.as_str();
            let compact = match command {
                "/exit" | "/quit" => break,
                "/help" => {
                    notice!("{CHAT_HELP}");
                    continue;
                }
                "/config" => {
                    if view.is_some() {
                        notice!(
                            "{}",
                            config_wizard.command(arguments, &loaded, &home, sel.model.as_deref())
                        );
                    } else {
                        notice!("Use chat --tui for local LLM profile setup.");
                    }
                    continue;
                }
                "/status" => {
                    if !arguments.is_empty() {
                        notice!("usage: /status");
                        continue;
                    }
                    let id = terminal_safe(session.as_deref().unwrap_or("(not started)"), false);
                    let status = last_turn.map_or("(none in this chat)", RunStatus::as_str);
                    notice!(
                        "Chat status\n  Agent: {agent}\n  Active model: {model} ({provider})\n  Profile: {}\n  Workspace: {workspace}\n  Session: {id}\n  Last turn: {status}",
                        terminal_safe(&profile, false)
                    );
                    continue;
                }
                "/session" => {
                    notice!("session: {}", session.as_deref().unwrap_or("(none yet)"));
                    continue;
                }
                "/stop" => {
                    if t == "/stop" {
                        notice!("[stop] no turn is running");
                    } else {
                        notice!("usage: /stop");
                    }
                    continue;
                }
                "/retry" => {
                    if !arguments.is_empty() {
                        notice!("usage: /retry (uses the current session)");
                        last_status = RunStatus::Failed;
                        continue;
                    }
                    let Some(id) = &session else {
                        notice!(
                            "[retry] no current session. Open the original session with chat --session SESSION."
                        );
                        last_status = RunStatus::Failed;
                        continue;
                    };
                    if approve_ask {
                        notice!(
                            "[retry] reopen chat without --approve-ask to keep the original approval checks."
                        );
                        last_status = RunStatus::Failed;
                        continue;
                    }
                    retry = Some(id.clone());
                    false
                }
                "/compact" => {
                    if t != "/compact" {
                        notice!("usage: /compact");
                        continue;
                    }
                    if session.is_none() {
                        notice!("[context] no session yet; run a turn first");
                        continue;
                    }
                    true
                }
                "/ack" => {
                    notice!("{}", queue_chat_ack(arguments, &mut ack));
                    continue;
                }
                "/skill" => {
                    let Some((name, prompt)) =
                        arguments.trim_start().split_once(char::is_whitespace)
                    else {
                        notice!("usage: /skill <name> <task>");
                        last_status = RunStatus::Failed;
                        continue;
                    };
                    skill = Some(name);
                    task = prompt.trim_start();
                    false
                }
                c if c.starts_with('/') => {
                    if let Some(ui) = &view {
                        ui.notice(unknown_tui_command(c));
                    } else {
                        notice!("unknown command {}; {CHAT_HELP}", terminal_safe(c, false));
                    }
                    continue;
                }
                _ => false,
            };
            let tok = CancellationToken::new();
            {
                // Checked and armed in one critical section with the signal task:
                // a SIGTERM that already arrived prevents this turn from starting.
                let mut c = ctl.lock().unwrap();
                if c.terminating.is_some() {
                    break;
                }
                c.current = Some(tok.clone());
            }
            if compact {
                notice!("[context] compacting older history");
                // Use the same manual checkpoint operation as `context compact`.
                // Neither pending acknowledgements nor permission to change session
                // pins are consumed by chat commands; those belong to the next turn.
                let work = engine.compact(
                    RunRequest {
                        task: String::new(),
                        session_id: session.clone(),
                        ack_interrupted: vec![],
                        allow_instruction_change: false,
                        allow_grants_change: false,
                    },
                    tok.clone(),
                );
                let result = input.during(work, &tok).await;
                ctl.lock().unwrap().current = None;
                match result {
                    Ok(s) => notice!(
                        "[context] compacted {} messages (checkpoint {}); no task completed",
                        s.covered_messages,
                        terminal_safe(&s.id, false),
                    ),
                    Err(e) => notice!(
                        "[context] {}: {}",
                        e.code(),
                        terminal_safe(&e.to_string(), false)
                    ),
                }
                continue;
            }
            if let Some(id) = retry {
                if let Some(ui) = &view {
                    ui.begin_turn("/retry");
                }
                notice!("[retry] checking the current Workboard goal");
                let work = engine.retry_goal_review(id, tok.clone());
                let result = input.during(work, &tok).await;
                ctl.lock().unwrap().current = None;
                if let Some(ui) = &view {
                    ui.end_turn(result.as_ref().map_or("Failed", |o| o.status.as_str()));
                }
                match result {
                    Ok(outcome) => {
                        last_status = outcome.status;
                        if outcome.run_id.is_empty() {
                            let reason = outcome.reason.as_deref().unwrap_or_default();
                            notice!(
                                "[retry] {}: {}",
                                last_status.as_str(),
                                terminal_safe(reason, false)
                            );
                            if let Some(goal) = loaded
                                .config
                                .goal
                                .as_ref()
                                .and_then(soulsteads_harness::goal::GoalConfig::workboard)
                            {
                                notice!("{}", goal.operator_context(reason).1);
                            }
                        }
                    }
                    Err(e) => {
                        last_status = RunStatus::Failed;
                        notice!(
                            "[retry] {}: {}",
                            e.code(),
                            terminal_safe(&e.to_string(), false)
                        );
                    }
                }
                continue;
            }
            let request = RunRequest {
                task: task.to_owned(),
                session_id: session.clone(),
                // A refused skill must leave the queued acknowledgements available.
                ack_interrupted: if skill.is_some() {
                    ack.clone()
                } else {
                    std::mem::take(&mut ack)
                },
                allow_instruction_change,
                allow_grants_change,
            };
            if let Some(ui) = &view {
                soulsteads_harness::interactive::install_terminal_questions(
                    &mut engine,
                    &loaded,
                    &home,
                    ui.clone(),
                );
                ui.begin_turn(task);
            }
            let turn = async {
                if let Some(name) = skill {
                    notice!("[skill] requested {}", terminal_safe(name, false));
                    engine.run_with_skill(request, name, tok.clone()).await
                } else {
                    engine.run(request, tok.clone()).await
                }
            };
            let r = input.during(turn, &tok).await;
            ctl.lock().unwrap().current = None;
            if let Some(ui) = &view {
                ui.end_turn(r.as_ref().map_or("Failed", |o| o.status.as_str()));
            }
            match r {
                Ok(o) if o.run_id.is_empty() => {
                    // A stopped skill read never consumed this chat's session,
                    // pending acknowledgements or reviewed changes.
                    last_status = o.status;
                    last_turn = Some(o.status);
                    notice!("[skill] {}", o.status.as_str());
                }
                Ok(o) => {
                    session = Some(o.session_id);
                    last_status = o.status;
                    last_turn = Some(o.status);
                    ack.clear();
                    // A recorded change is decided once per chat.
                    allow_instruction_change = false;
                    if skill.is_none() {
                        allow_grants_change = false;
                    }
                }
                Err(e) => {
                    notice!(
                        "[error] {}: {}",
                        e.code(),
                        terminal_safe(&e.to_string(), false)
                    );
                    if let HarnessError::InterruptedEffect(ids) = &e {
                        notice!(
                            "inspect the real state, then `/ack {}` to continue (the attempt is recorded as uncertain and NOT replayed)",
                            ids.join(" ")
                        );
                    }
                    last_status = RunStatus::Failed;
                    last_turn = Some(RunStatus::Failed);
                }
            }
        }
        if let Some(ui) = &view {
            ui.close();
        }
        // Owned shutdown on every exit path (end of input, /exit, SIGTERM,
        // Ctrl-C at the prompt), bounded so a stuck server cannot hold the exit.
        // Drop both owners before a signal exit can bypass their destructors.
        drop(engine);
        if let Some(h) = &host {
            shutdown_bounded(h).await;
        }
        drop(host);
        if let Some(s) = &session {
            eprintln!("session: {s}");
        }
        let terminating = ctl.lock().unwrap().terminating;
        if let Some(code) = terminating {
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            // Explicit signal exit after owned resource cleanup.
            std::process::exit(code);
        }
        break 'runtime ExitCode::from(exit_code(last_status));
    };
    exit
}

async fn shutdown_bounded(h: &soulsteads_harness::mcp::McpHost) {
    if tokio::time::timeout(std::time::Duration::from_secs(10), h.shutdown())
        .await
        .is_err()
    {
        eprintln!("[warning] MCP shutdown did not finish within 10s");
    }
}

/// Chat control state shared with the signal task (one mutex: arming a turn
/// and observing termination are atomic with respect to each other).
#[derive(Default)]
struct ChatCtl {
    current: Option<CancellationToken>,
    terminating: Option<i32>,
    external_terminal: bool,
}
