//! Local conversation inventory. Never use project labels as tool authority.
use super::*;

pub enum Change<'a> {
    Rename(&'a str),
    Archive,
    Restore,
}

impl SessionState {
    pub fn project(&self) -> Option<&Path> {
        self.acp_workspace()
            .or(self.local_project.as_deref())
            .map(Path::new)
    }
}

impl SessionStore {
    pub(crate) fn with_local_project(mut self, project: Option<&Path>) -> Self {
        self.local_project = project
            .and_then(|path| path.canonicalize().ok())
            .and_then(|path| path.to_str().map(str::to_owned));
        self
    }

    pub(crate) fn check_local_project(
        &self,
        state: &SessionState,
        next_workspace: Option<&str>,
    ) -> Result<(), HarnessError> {
        // An explicit workspace-to-workspace grant change can move a
        // session. Dropping file authority cannot move it to another project.
        if state.grants_workspace.is_some() && next_workspace.is_some() {
            return Ok(());
        }
        if state
            .project()
            .is_some_and(|source| Some(source) != self.local_project.as_deref().map(Path::new))
        {
            return Err(HarnessError::SessionInvalid(
                "local session belongs to another project".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn archived(&self, id: &str) -> Result<bool, HarnessError> {
        let path = self.path(id)?.with_extension("archive");
        let file = match crate::private::open_read(&self.home, &path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        crate::config::require_single_link(&file.metadata()?, "session archive marker")
            .map_err(HarnessError::SessionInvalid)?;
        let mut status = String::new();
        file.take(16).read_to_string(&mut status)?;
        match status.as_str() {
            "archived" => Ok(true),
            "active" => Ok(false),
            _ => Err(HarnessError::SessionInvalid(
                "invalid session archive marker".into(),
            )),
        }
    }

    /// Use one identity-checked snapshot to avoid trusting a stale header
    /// after a recorded change of workspace grants.
    pub fn project_session(
        &self,
        id: &str,
        project: Option<&Path>,
    ) -> Result<SessionState, HarnessError> {
        let state = self.display_snapshot(id)?.state;
        if !state.grants_recorded || state.project() != project {
            return Err(HarnessError::SessionInvalid(
                "session does not belong to this project".into(),
            ));
        }
        Ok(state)
    }

    /// Keep conversation metadata separate from the immutable record stream.
    pub fn change_session(
        &self,
        id: &str,
        project: Option<&Path>,
        change: Change<'_>,
    ) -> Result<(), HarnessError> {
        self.project_session(id, project)?;
        let _lock = self.lock(id)?;
        let state = self.project_session(id, project)?;
        if state.open_run.is_some()
            || state.torn_tail.is_some()
            || state.unterminated_tail
            || state.pending_check.is_some()
        {
            return Err(HarnessError::SessionInvalid(
                "session has unfinished work or an incomplete journal".into(),
            ));
        }
        match change {
            Change::Rename(title) => {
                validate_title(title)?;
                if self.title(id)?.as_deref() == Some(title) {
                    return Ok(());
                }
                self.write_metadata(&self.path(id)?.with_extension("title"), title)
            }
            Change::Archive | Change::Restore => {
                let archive = matches!(change, Change::Archive);
                if archive && (state.effects_unknown() || !state.unattempted.is_empty()) {
                    return Err(HarnessError::SessionInvalid(
                        "cannot archive a session with unresolved work".into(),
                    ));
                }
                if self.archived(id)? == archive {
                    return Ok(());
                }
                self.write_metadata(
                    &self.path(id)?.with_extension("archive"),
                    if archive { "archived" } else { "active" },
                )
            }
        }
    }

    pub fn recent_sessions(&self) -> Result<RecentSessions, HarnessError> {
        self.session_catalog(None, true, false, None)
    }

    /// Local browsing is bounded even if a directory contains thousands of
    /// old journals. Full resume and identity checks still run before work.
    pub fn session_catalog(
        &self,
        project: Option<&Path>,
        all_projects: bool,
        archived: bool,
        parent: Option<&str>,
    ) -> Result<RecentSessions, HarnessError> {
        if let Some(parent) = parent {
            self.project_session(parent, project)?;
        }
        const MAX_ENTRIES: usize = 4096;
        const MAX_SESSIONS: usize = 64;
        const MAX_PREVIEWS: usize = 128;
        let mut bytes_left = 64 * 1024 * 1024u64;
        let names = match crate::private::list_names_bounded(&self.home, &self.dir, MAX_ENTRIES + 1)
        {
            Ok(names) => names,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e.into()),
        };
        let mut candidates = Vec::new();
        let mut limited = names.len() > MAX_ENTRIES;
        for name in names.into_iter().take(MAX_ENTRIES) {
            let Some(id) = name
                .strip_suffix(".jsonl")
                .filter(|id| valid_session_id(id))
            else {
                continue;
            };
            let Ok(file) = crate::private::open_read(&self.home, &self.path(id)?) else {
                continue;
            };
            let Ok(metadata) = file.metadata() else {
                continue;
            };
            if crate::config::require_single_link(&metadata, "session journal").is_err() {
                continue;
            }
            let modified = metadata.modified().unwrap_or(std::time::UNIX_EPOCH);
            candidates.push((modified, id.to_owned(), metadata.len()));
        }
        candidates.sort_unstable_by(|a, b| b.cmp(a));
        limited |= candidates.len() > MAX_PREVIEWS;
        let mut sessions = Vec::new();
        for (modified, id, size) in candidates.into_iter().take(MAX_PREVIEWS) {
            if sessions.len() == MAX_SESSIONS {
                limited = true;
                break;
            }
            if size > bytes_left || size > 16 * 1024 * 1024 {
                limited = true;
                continue;
            }
            if !matches!(self.archived(&id), Ok(value) if value == archived) {
                continue;
            }
            bytes_left -= size;
            let Ok(snapshot) = self.display_snapshot(&id) else {
                continue;
            };
            let state = snapshot.state;
            if !state.grants_recorded
                || state.torn_tail.is_some()
                || (!all_projects && state.project() != project)
            {
                continue;
            }
            let origin = state
                .forked_from
                .as_ref()
                .map(|source| source.parent_session_id.clone());
            if parent.is_some() && (origin.as_deref() != parent || state.project() != project) {
                continue;
            }
            let Ok(stored_title) = self.title(&id) else {
                continue;
            };
            let title = stored_title
                .or_else(|| {
                    snapshot.records.iter().find_map(|(_, record)| {
                        if let Record::UserMessage { content, .. } = record {
                            let line = content.lines().find(|line| !line.trim().is_empty())?.trim();
                            Some(line[..line.floor_char_boundary(line.len().min(240))].to_string())
                        } else {
                            None
                        }
                    })
                })
                .or_else(|| origin.as_deref().map(|id| format!("Fork of {id}")));
            sessions.push(RecentSession {
                id,
                project: state.project().map(|p| p.display().to_string()),
                parent: origin,
                archived,
                model: state.model,
                title,
                modified,
            });
        }
        Ok(RecentSessions {
            sessions,
            limited,
            archived,
            branches: parent.is_some(),
            all_projects,
        })
    }
}
