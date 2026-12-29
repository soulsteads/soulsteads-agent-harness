//! Operator-only local session management. Handoffs use offline identity.
use clap::Subcommand;
use serde_json::{json, Value};
use soulsteads_harness::{
    config::Loaded,
    engine::handoff::{self, Action},
    error::HarnessError,
    journal::{catalog::Change, RecentSessions, SessionStore},
    permitted_workspace,
};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub(crate) enum Command {
    #[command(flatten)]
    Manage(Manage),
    /// Search titles and completed conversations without contacting a model.
    Search {
        /// Literal text, or - to read one bounded line on stdin.
        query: String,
        /// Include other projects owned by this agent.
        #[arg(long)]
        all_projects: bool,
        /// Search archived sessions only.
        #[arg(long)]
        archived: bool,
        /// Include a short excerpt from each match. May contain private data.
        #[arg(long)]
        snippets: bool,
        /// Maximum number of matching sessions.
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=64))]
        limit: u32,
    },
    /// Preview and confirm a new private handoff file. Metadata only by default.
    Export {
        session: String,
        /// New file in an existing operator-owned directory.
        #[arg(long)]
        output: PathBuf,
        /// Include visible prompts and final replies. Text may be sensitive.
        #[arg(long)]
        include_chat: bool,
        /// Digest returned by the preceding review of this source and file.
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Preview a local handoff and confirm a fresh session with untrusted text.
    Import {
        file: PathBuf,
        /// Digest returned by the preceding review of this file and destination.
        #[arg(long)]
        confirm: Option<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum Manage {
    /// List recent project conversations with titles and fork lineage.
    List {
        /// Include other projects owned by this local agent.
        #[arg(long, conflicts_with = "branches_of")]
        all_projects: bool,
        /// Show archived conversations instead of active ones.
        #[arg(long)]
        archived: bool,
        /// Show immediate conversation forks of this project session.
        #[arg(long)]
        branches_of: Option<String>,
    },
    /// Set a private, single-line title.
    Rename { session: String, title: String },
    /// Hide a conversation from the default picker. Keep all records.
    Archive { session: String },
    /// Return a conversation to the default picker.
    Restore { session: String },
}

pub(crate) fn project(
    loaded: &Loaded,
    workspace: Option<&Path>,
) -> Result<Option<PathBuf>, HarnessError> {
    if let Some(path) = workspace {
        if loaded.config.grants.workspace.is_none() {
            return Err(HarnessError::Config(
                "--workspace requires grants.workspace".into(),
            ));
        }
        return permitted_workspace(loaded, path).map(Some);
    }
    let Some(root) = &loaded.config.grants.workspace else {
        return loaded.context_project();
    };
    // The engine resolves a configured root from the invoking directory.
    // Only an explicit --workspace override must already be absolute.
    let path = std::path::absolute(root)
        .map_err(|e| HarnessError::Config(format!("grants.workspace: {e}")))?;
    permitted_workspace(loaded, &path).map(Some)
}

pub(crate) enum ResultView {
    Catalog(RecentSessions),
    Changed { id: String, action: &'static str },
}

impl Manage {
    pub(crate) fn run(
        self,
        store: &SessionStore,
        project: Option<&Path>,
    ) -> Result<ResultView, HarnessError> {
        let (id, action, change) = match &self {
            Manage::List {
                all_projects,
                archived,
                branches_of,
            } => {
                return store
                    .session_catalog(project, *all_projects, *archived, branches_of.as_deref())
                    .map(ResultView::Catalog);
            }
            Manage::Rename { session, title } => (session, "Renamed", Change::Rename(title)),
            Manage::Archive { session } => (session, "Archived", Change::Archive),
            Manage::Restore { session } => (session, "Restored", Change::Restore),
        };
        store.change_session(id, project, change)?;
        Ok(ResultView::Changed {
            id: id.clone(),
            action,
        })
    }
}

pub(crate) fn cli(
    loaded: &Loaded,
    home: &Path,
    workspace: Option<&Path>,
    cmd: Option<Command>,
) -> Result<Value, HarnessError> {
    let agent = &loaded.config.agent.id;
    let store = SessionStore::new(home, agent);
    let Some(cmd) = cmd else {
        // Preserve the original machine-readable agent-wide ID inventory.
        if workspace.is_some() {
            return Err(HarnessError::Config(
                "use sessions list --workspace PATH".into(),
            ));
        }
        return Ok(json!({"agent_id": agent,"sessions":store.list()?}));
    };
    // An ACP client supplies a project directory even with no workspace
    // grant. Permit that same selector for local metadata management only.
    // Preserve configured project scope and all handoff admission checks.
    let project = match (&cmd, workspace) {
        (Command::Manage(_) | Command::Search { .. }, Some(path))
            if loaded.config.grants.workspace.is_none() && loaded.context_project()?.is_none() =>
        {
            Some(permitted_workspace(loaded, path)?)
        }
        _ => project(loaded, workspace)?,
    };
    let cmd = match cmd {
        Command::Manage(command) => command,
        Command::Search {
            mut query,
            all_projects,
            archived,
            snippets,
            limit,
        } => {
            if query == "-" {
                use std::io::{BufRead, Read};
                query.clear();
                std::io::stdin().lock().take(259).read_line(&mut query)?;
                if query.ends_with('\n') {
                    query.pop();
                    if query.ends_with('\r') {
                        query.pop();
                    }
                }
            }
            let result = store.search_conversations(
                project.as_deref(),
                &query,
                all_projects,
                archived,
                limit as usize,
                snippets,
            )?;
            return Ok(json!(result));
        }
        Command::Export {
            session,
            output,
            include_chat,
            confirm,
        } => {
            return handoff::review(
                loaded,
                home,
                // Preserve an explicit alias for the export path check.
                // The handoff revalidates and resolves the selected workspace.
                workspace.or(project.as_deref()),
                Action::Export {
                    session: &session,
                    include_chat,
                },
                &output,
                confirm.as_deref(),
            );
        }
        Command::Import { file, confirm } => {
            return handoff::review(
                loaded,
                home,
                project.as_deref(),
                Action::Import,
                &file,
                confirm.as_deref(),
            );
        }
    };
    match cmd.run(&store, project.as_deref())? {
        ResultView::Catalog(recent) => {
            let rows: Vec<_> = recent.sessions.into_iter().map(|entry| json!({
                "session_id":entry.id,"model":entry.model,"title":entry.title,
                "project":entry.project,"parent_session_id":entry.parent,"archived":entry.archived
            })).collect();
            Ok(json!({"agent_id":agent,"sessions":rows,"limited":recent.limited}))
        }
        ResultView::Changed { id, action } => {
            Ok(json!({"session_id":id,"status":action.to_lowercase()}))
        }
    }
}

pub(crate) fn chat_command(
    command: &str,
    arguments: &str,
    session: Option<&str>,
) -> Result<Manage, &'static str> {
    if command == "/sessions" {
        let (all_projects, archived) = match arguments {
            "" => (false, false),
            "archived" => (false, true),
            "all" => (true, false),
            "all archived" => (true, true),
            _ => return Err("usage: /sessions [all] [archived]"),
        };
        return Ok(Manage::List {
            all_projects,
            archived,
            branches_of: None,
        });
    }
    let session = session.ok_or("Open a saved session first.")?.to_owned();
    match (command, arguments) {
        ("/rename", "") => Err("usage: /rename <title>"),
        ("/rename", title) => Ok(Manage::Rename {
            session,
            title: title.into(),
        }),
        ("/archive", "") => Ok(Manage::Archive { session }),
        ("/restore", "") => Ok(Manage::Restore { session }),
        ("/branches", "" | "archived") => Ok(Manage::List {
            all_projects: false,
            archived: arguments == "archived",
            branches_of: Some(session),
        }),
        _ => Err("Use /archive, /restore or /branches [archived]."),
    }
}
