//! Workspace edit commands, confirmation and operator output.
use clap::Subcommand;
use soulsteads_harness::interactive::terminal_safe;
use soulsteads_harness::journal::SessionStore;
use soulsteads_harness::workspace_edit;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use tokio_util::sync::CancellationToken;

#[derive(clap::Args)]
pub(super) struct VerifyPatch {
    /// JSON edit request file, or - for stdin.
    #[arg(long, required_unless_present = "session", conflicts_with = "session")]
    edits: Option<PathBuf>,
    /// Take a declined proposal from a closed author session.
    #[arg(long, requires = "attempt")]
    session: Option<String>,
    /// Exact Harness attempt ID of the proposed edit_files call.
    #[arg(long, requires = "session")]
    attempt: Option<String>,
    /// A distinct, tool-free agent profile outside the workspace.
    #[arg(long)]
    reviewer: PathBuf,
    /// What this change must accomplish.
    #[arg(long)]
    criteria: String,
    /// Narrow the configured workspace to this directory.
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Authorize sending the previewed file pairs for one review.
    #[arg(long, conflicts_with = "accept")]
    confirm: Option<String>,
    /// Apply an approved review locally without contacting the reviewer again.
    #[arg(long)]
    accept: Option<String>,
}

#[derive(Subcommand)]
pub(super) enum WorkspaceEditCmd {
    /// Preview a tool-free second opinion, request it, or accept an approved patch.
    Verify(VerifyPatch),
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

pub(super) fn recover(home: &Path, id: Option<&str>, original: Option<&str>) -> ExitCode {
    edit_output(match id {
        Some(id) => workspace_edit::inspect(home, id, original),
        None => workspace_edit::list_recovery(home),
    })
}

fn edit_output(result: std::io::Result<serde_json::Value>) -> ExitCode {
    match result {
        Ok(value) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&value).expect("edit output serializes")
            );
            if value["status"] == "incomplete" || value["status"] == "changes_requested" {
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

pub(super) async fn execute(
    loaded: &soulsteads_harness::config::Loaded,
    home: &Path,
    command: WorkspaceEditCmd,
) -> ExitCode {
    edit_output(run(loaded, home, command).await)
}

fn edit_request(
    path: &std::path::Path,
) -> std::io::Result<soulsteads_harness::workspace_edit::Edits> {
    use soulsteads_harness::workspace_edit::read_edits;
    if path == std::path::Path::new("-") {
        read_edits(std::io::stdin().lock())
    } else {
        read_edits(std::fs::File::open(path)?)
    }
}

async fn verify_patch(
    loaded: &soulsteads_harness::config::Loaded,
    home: &std::path::Path,
    args: VerifyPatch,
) -> std::io::Result<serde_json::Value> {
    use soulsteads_harness::workspace_edit::verification::{Action, Proposal, Verification};
    let workspace = args
        .workspace
        .as_deref()
        .or(loaded.config.grants.workspace.as_deref())
        .ok_or_else(|| std::io::Error::other("edit_files requires grants.workspace"))?;
    let proposal = match (&args.edits, &args.session, &args.attempt) {
        (Some(path), None, None) => Proposal::Request(edit_request(path)?),
        (None, Some(session), Some(attempt)) => Proposal::Recorded { session, attempt },
        _ => {
            return Err(std::io::Error::other(
                "use --edits or --session with --attempt",
            ))
        }
    };
    let action = match (&args.confirm, &args.accept) {
        (Some(code), _) => Action::Confirm(code),
        (_, Some(code)) => Action::Accept(code),
        _ => Action::Preview,
    };
    let verification = Verification {
        author: loaded,
        home,
        reviewer: &args.reviewer,
        criteria: &args.criteria,
        workspace,
    };
    let cancel = CancellationToken::new();
    let work = verification.run(proposal, action, &cancel);
    tokio::pin!(work);
    tokio::select! {
        value = &mut work => value,
        _ = tokio::signal::ctrl_c() => {
            cancel.cancel();
            work.await
        }
    }
}

async fn run(
    loaded: &soulsteads_harness::config::Loaded,
    home: &Path,
    command: WorkspaceEditCmd,
) -> std::io::Result<serde_json::Value> {
    enum Source {
        Edits(PathBuf),
        Revert(String),
        History {
            session: String,
            run: Option<String>,
        },
        Turn {
            session: String,
            run: String,
            edit: String,
        },
    }
    let (source, workspace, confirm) = match command {
        WorkspaceEditCmd::Verify(args) => return verify_patch(loaded, home, args).await,
        WorkspaceEditCmd::Preview { edits, workspace } => (Source::Edits(edits), workspace, None),
        WorkspaceEditCmd::Apply {
            edits,
            workspace,
            confirm,
        } => (Source::Edits(edits), workspace, Some(confirm)),
        WorkspaceEditCmd::Revert {
            id,
            workspace,
            confirm,
        } => (Source::Revert(id), workspace, confirm),
        WorkspaceEditCmd::History {
            session,
            run,
            workspace,
        } => (Source::History { session, run }, workspace, None),
        WorkspaceEditCmd::Turn {
            session,
            run,
            edit,
            workspace,
            confirm,
        } => (Source::Turn { session, run, edit }, workspace, confirm),
        WorkspaceEditCmd::Recover { .. } => unreachable!("handled without the agent config"),
    };
    let policy =
        soulsteads_harness::policy::Policy::new(&loaded.config.grants, &loaded.config.limits);
    policy
        .authorize_tool(workspace_edit::TOOL)
        .map_err(std::io::Error::other)?;
    if policy.approval_mode(workspace_edit::TOOL) == soulsteads_harness::policy::ApprovalMode::Deny
        || matches!(
            loaded.config.hooks.before_tool.mutating,
            Some(soulsteads_harness::config::ApprovalFloor::Deny)
        )
    {
        return Err(std::io::Error::other(
            "edit_files is denied by operator policy",
        ));
    }
    let allowed = loaded
        .config
        .grants
        .workspace
        .as_deref()
        .ok_or_else(|| std::io::Error::other("edit_files requires grants.workspace"))?;
    let workspace =
        soulsteads_harness::permitted_workspace(loaded, workspace.as_deref().unwrap_or(allowed))
            .map_err(|e| std::io::Error::other(e.to_string()))?;
    soulsteads_harness::check_workspace_edit_authority(loaded, home, &workspace)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let store = SessionStore::new(home, &loaded.config.agent.id).with_single_link(true);
    if let Source::History { session, run } = &source {
        return workspace_edit::history::list(&store, session, &workspace, run.as_deref());
    }
    let _turn_lock = match (&source, &confirm) {
        (Source::Turn { session, .. }, Some(_)) => Some(
            store
                .lock_existing_for_read(session)
                .map_err(std::io::Error::other)?,
        ),
        _ => None,
    };
    let cancel = CancellationToken::new();
    let cap = loaded.config.limits.max_write_bytes;
    let (review, next) = match &source {
            Source::Edits(edits) => {
                let request = edit_request(edits)?;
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
        if expected != selection.code {
            return Err(std::io::Error::other(
                "The files, edit request, profile or recovery home changed. Preview again.",
            ));
        }
        let home = selection.home;
        let stop = cancel.clone();
        let mut worker =
            tokio::task::spawn_blocking(move || workspace_edit::apply(&home, review, &stop));
        let report = tokio::select! {
            report = &mut worker => report,
            _ = tokio::signal::ctrl_c() => {
                cancel.cancel();
                worker.await
            }
        }
        .map_err(std::io::Error::other)??;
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
}
