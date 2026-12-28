//! Operator-only local session management. No engine or provider required.
use clap::Subcommand;
use serde_json::{json, Value};
use soulsteads_harness::{
    config::Loaded,
    error::HarnessError,
    journal::{catalog::Change, RecentSessions, SessionStore},
    permitted_workspace,
};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub(crate) enum Command {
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
    // The engine resolves a configured root from the invoking directory.
    // Only an explicit --workspace override must already be absolute.
    loaded
        .config
        .grants
        .workspace
        .as_deref()
        .map(|root| {
            let path = std::path::absolute(root)
                .map_err(|e| HarnessError::Config(format!("grants.workspace: {e}")))?;
            permitted_workspace(loaded, &path)
        })
        .transpose()
}

pub(crate) enum ResultView {
    Catalog(RecentSessions),
    Changed { id: String, action: &'static str },
}

impl Command {
    pub(crate) fn run(
        self,
        store: &SessionStore,
        project: Option<&Path>,
    ) -> Result<ResultView, HarnessError> {
        let (id, action, change) = match &self {
            Command::List {
                all_projects,
                archived,
                branches_of,
            } => {
                return store
                    .session_catalog(project, *all_projects, *archived, branches_of.as_deref())
                    .map(ResultView::Catalog);
            }
            Command::Rename { session, title } => (session, "Renamed", Change::Rename(title)),
            Command::Archive { session } => (session, "Archived", Change::Archive),
            Command::Restore { session } => (session, "Restored", Change::Restore),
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
    let project = project(loaded, workspace)?;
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
) -> Result<Command, &'static str> {
    if command == "/sessions" {
        let (all_projects, archived) = match arguments {
            "" => (false, false),
            "archived" => (false, true),
            "all" => (true, false),
            "all archived" => (true, true),
            _ => return Err("usage: /sessions [all] [archived]"),
        };
        return Ok(Command::List {
            all_projects,
            archived,
            branches_of: None,
        });
    }
    let session = session.ok_or("Open a saved session first.")?.to_owned();
    match (command, arguments) {
        ("/rename", "") => Err("usage: /rename <title>"),
        ("/rename", title) => Ok(Command::Rename {
            session,
            title: title.into(),
        }),
        ("/archive", "") => Ok(Command::Archive { session }),
        ("/restore", "") => Ok(Command::Restore { session }),
        ("/branches", "" | "archived") => Ok(Command::List {
            all_projects: false,
            archived: arguments == "archived",
            branches_of: Some(session),
        }),
        _ => Err("Use /archive, /restore or /branches [archived]."),
    }
}
