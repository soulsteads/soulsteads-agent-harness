//! A shared operator view for the CLI and TUI. Reading this view never starts
//! a runtime. Only refresh() can contact a peer, and only via reconciliation.
use serde::{Deserialize, Serialize};
use soulsteads_harness::{
    a2a,
    config::Loaded,
    journal::{children, derive_runs, Record, SessionStore},
    policy::{ApprovalMode, Policy},
    tools::Effect,
    workspace_edit::{self, history::FileObservation},
    HarnessError,
};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

#[derive(Serialize)]
pub struct Report {
    pub version: u8,
    pub agent: String,
    pub session: Option<String>,
    #[serde(skip)]
    project: Option<PathBuf>,
    pub writer_live: bool,
    pub effects_unknown: bool,
    pub warnings: Vec<&'static str>,
    pub entries: Vec<Entry>,
}

// Only project metadata. In particular, never print the peer response, draft,
// tool arguments, tool output, credential names or configured endpoints.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    Peer {
        alias: String,
        transport: &'static str,
        purposes: Vec<String>,
        can_send: bool,
    },
    Handoff {
        #[serde(flatten)]
        receipt: Receipt,
        refreshed_state: Option<String>,
        peer_reported_truncated: bool,
    },
    Child(Child),
    Run {
        run_id: String,
        status: &'static str,
        tools: usize,
        commands_ok: usize,
        commands_other: usize,
        denied: usize,
        errors: usize,
        unknown_attempts: usize,
        last_check: Option<Check>,
    },
    File(FileObservation),
}

#[derive(Serialize)]
pub struct Check {
    check_id: String,
    decision: String,
    citations: Vec<Citation>,
}

#[derive(Serialize)]
struct Citation {
    source: &'static str,
    attempt_id: Option<String>,
    tool: Option<String>,
    status: Option<String>,
}

fn last_check(
    records: &[(u128, Record)],
    run: &soulsteads_harness::journal::RunView,
) -> Option<Check> {
    records.iter().rev().find_map(|(_, record)| {
        let Record::BeforeStopDecision {
            run_id,
            check_id,
            decision,
            evidence,
            ..
        } = record
        else {
            return None;
        };
        if run_id != &run.run_id {
            return None;
        }
        let citations = evidence
            .iter()
            .map(|item| {
                let result = run
                    .tool_outcomes
                    .iter()
                    .find(|r| r.attempt_id == item.reference);
                let source = match result {
                    Some(r) if r.check_id.is_some() => "checker",
                    Some(_) => "worker",
                    None if item.source.as_deref() == Some("final_message") => "final_message",
                    None => "unresolved",
                };
                Citation {
                    source,
                    attempt_id: result.map(|r| r.attempt_id.clone()),
                    tool: result.map(|r| r.tool.clone()),
                    status: result.map(|r| r.status.clone()),
                }
            })
            .collect();
        Some(Check {
            check_id: check_id.clone(),
            decision: decision.clone(),
            citations,
        })
    })
}

#[derive(Deserialize, Serialize)]
pub struct Receipt {
    pub peer: String,
    pub run_id: String,
    pub attempt_id: String,
    pub outcome: String,
    pub task_id: Option<String>,
    pub state: Option<String>,
    result: Option<Source>,
}

#[derive(Deserialize, Serialize)]
struct Source {
    record_offset: usize,
    record_sha256: String,
}

#[derive(Deserialize, Serialize)]
pub struct Child {
    parent_attempt: String,
    #[serde(default)]
    parent_run: Option<String>,
    child_agent: String,
    task_id: String,
    child_session: String,
    role: String,
    status: String,
    effects_unknown: bool,
    writer_live: bool,
}

#[derive(Deserialize)]
struct Receipts {
    attempts: Vec<Receipt>,
    omitted_attempts: usize,
    omitted_tail_bytes: usize,
}

fn invalid() -> HarnessError {
    HarnessError::SessionInvalid("incomplete agent evidence".into())
}

pub fn inspect(
    loaded: &Loaded,
    home: &Path,
    workspace: Option<&Path>,
    session: Option<&str>,
) -> Result<Report, HarnessError> {
    let cfg = &loaded.config;
    let mut report = Report {
        version: 1,
        agent: cfg.agent.id.clone(),
        session: session.map(str::to_owned),
        project: None,
        writer_live: false,
        effects_unknown: false,
        warnings: Vec::new(),
        entries: Vec::new(),
    };
    let policy = Policy::from_config(cfg);
    if let Some(id) = session {
        let project = crate::session_catalog::project(loaded, workspace)?;
        let store = SessionStore::new(home, &cfg.agent.id).with_single_link(true);
        // Keep independently read evidence in the same stopped coordinator
        // scope. If a writer owns the journal, use only the initial bounded
        // snapshot, never additional separately timed journal reads.
        let source_lock = store.lock_existing_for_read(id).ok();
        let snapshot = store.display_snapshot(id)?;
        if !snapshot.state.grants_recorded || snapshot.state.project() != project.as_deref() {
            return Err(HarnessError::SessionInvalid(
                "session does not belong to this project".into(),
            ));
        }
        report.project = project.clone();
        report.writer_live = snapshot.writer_live;
        report.effects_unknown = snapshot.state.effects_unknown();
        if snapshot.state.torn_tail.is_some() || snapshot.state.unterminated_tail {
            report.warnings.push("Incomplete journal tail");
        }
        match source_lock.as_ref().map(|_| a2a::inspect_send_receipts(&store, id)) {
            Some(Ok(value)) => {
                let receipts: Receipts = serde_json::from_value(value).map_err(|_| invalid())?;
                if receipts.omitted_attempts != 0 || receipts.omitted_tail_bytes != 0 {
                    report.warnings.push("Partial handoff history");
                }
                report
                    .entries
                    .extend(
                        receipts
                            .attempts
                            .into_iter()
                            .rev()
                            .map(|receipt| Entry::Handoff {
                                receipt,
                                refreshed_state: None,
                                peer_reported_truncated: false,
                            }),
                    );
            }
            Some(Err(_)) => report.warnings.push("Handoff evidence unavailable"),
            None if snapshot.writer_live || snapshot.records.iter().any(|(_, record)| {
                matches!(record, Record::ToolAttempt { name, .. } if name == "a2a_send")
            }) => report.warnings.push("Handoff evidence needs a stopped session lock"),
            None => (),
        }
        if snapshot
            .records
            .iter()
            .any(|(_, r)| matches!(r, Record::ChildStarted { .. }))
        {
            let view = cfg
                .delegation
                .as_ref()
                .filter(|p| p.enabled && source_lock.is_some())
                .and_then(|policy| {
                    children::inspect(&store, id, policy, None, None, false, 1, None).ok()
                });
            if let Some(view) = view {
                if view["charges"]["complete"] != true {
                    report.warnings.push("Partial child history");
                }
                let mut children: Vec<Child> =
                    serde_json::from_value(view["children"].clone()).map_err(|_| invalid())?;
                for child in &mut children {
                    child.parent_run =
                        snapshot
                            .records
                            .iter()
                            .find_map(|(_, record)| match record {
                                Record::ToolAttempt {
                                    run_id, attempt_id, ..
                                } if attempt_id == &child.parent_attempt => Some(run_id.clone()),
                                _ => None,
                            });
                }
                report
                    .entries
                    .extend(children.into_iter().map(Entry::Child));
            } else {
                report
                    .warnings
                    .push("Child evidence unavailable under current policy");
            }
        }
        let runs = derive_runs(
            &snapshot.records,
            &snapshot.state.dangling,
            snapshot.writer_live,
        );
        if runs.len() > 24 {
            report.warnings.push("Showing the latest 24 runs");
        }
        for run in runs.into_iter().rev().take(24) {
            let commands = run.tool_outcomes.iter().filter(|t| t.tool == "run_command");
            let commands_ok = commands.clone().filter(|t| t.status == "ok").count();
            report.entries.push(Entry::Run {
                last_check: last_check(&snapshot.records, &run),
                run_id: run.run_id,
                status: run.status,
                tools: run.tool_outcomes.len(),
                commands_ok,
                commands_other: commands.count() - commands_ok,
                denied: run
                    .tool_outcomes
                    .iter()
                    .filter(|t| t.status == "denied")
                    .count(),
                errors: run
                    .tool_outcomes
                    .iter()
                    .filter(|t| t.status == "error")
                    .count(),
                unknown_attempts: run.unknown_effect_attempts.len(),
            });
        }
        if snapshot.records.iter().any(
            |(_, r)| matches!(r, Record::ToolAttempt { name, .. } if name == workspace_edit::TOOL),
        ) {
            let root = project.as_deref().filter(|root| {
                source_lock.is_some()
                    && !snapshot.writer_live
                    && !report.effects_unknown
                    && cfg.grants.workspace.is_some()
                    && policy.authorize_tool(workspace_edit::TOOL).is_ok()
                    && policy.effective_approval(workspace_edit::TOOL, Effect::Mutating)
                        != ApprovalMode::Deny
                    && policy.authorize_tool("read_file").is_ok()
                    && policy.effective_approval("read_file", Effect::ReadOnly)
                        == ApprovalMode::Allow
                    && soulsteads_harness::check_workspace_edit_authority(loaded, home, root)
                        .is_ok()
            });
            match root
                .and_then(|root| workspace_edit::history::observe_applied(&store, id, root).ok())
            {
                Some((files, partial)) => {
                    report.entries.extend(files.into_iter().map(Entry::File));
                    if partial {
                        report.warnings.push("Partial file evidence");
                    }
                }
                None => report
                    .warnings
                    .push("File checks unavailable or disallowed"),
            }
        }
    }
    let can_send = policy.authorize_tool("a2a_send").is_ok()
        && policy.effective_approval("a2a_send", Effect::Unknown) != ApprovalMode::Deny;
    for (alias, peer) in &cfg.a2a_peers {
        let purposes = cfg
            .a2a_preferences
            .iter()
            .filter(|(_, name)| *name == alias)
            .map(|(purpose, _)| purpose.clone())
            .collect();
        report.entries.push(Entry::Peer {
            alias: alias.clone(),
            transport: peer.transport(),
            purposes,
            can_send,
        });
    }
    Ok(report)
}

impl Report {
    /// Follow the run identity, never a name or a peer-supplied task ID.
    pub fn related(&self, index: usize) -> Option<usize> {
        let run = self.entries.get(index)?.run_id()?;
        (index + 1..self.entries.len())
            .chain(0..index)
            .find(|&i| self.entries[i].run_id() == Some(run))
    }

    pub async fn refresh(
        &mut self,
        loaded: &Loaded,
        home: &Path,
        attempt: &str,
        cancel: &CancellationToken,
    ) -> Result<(), HarnessError> {
        let session = self.session.as_deref().ok_or_else(invalid)?;
        let Some(Entry::Handoff {
            receipt,
            refreshed_state,
            peer_reported_truncated,
        }) = self
            .entries
            .iter_mut()
            .find(|row| row.attempt() == Some(attempt))
        else {
            return Err(HarnessError::A2aReadback(
                "select a recorded handoff with a receipt",
            ));
        };
        *refreshed_state = None;
        *peer_reported_truncated = false;
        let source = receipt.result.as_ref().ok_or_else(invalid)?;
        let pin = a2a::ReceiptPin {
            project: self.project.as_deref(),
            peer: &receipt.peer,
            run_id: &receipt.run_id,
            task_id: receipt.task_id.as_deref().ok_or_else(invalid)?,
            receipt_sha256: &source.record_sha256,
            receipt_offset: source.record_offset,
        };
        let observed =
            a2a::reconcile_selected_task(&loaded.config, home, session, attempt, Some(pin), cancel)
                .await?;
        *peer_reported_truncated = observed.observation["peer_reported_truncated"] == true;
        *refreshed_state = Some(
            observed.observation["state"]
                .as_str()
                .ok_or_else(invalid)?
                .to_owned(),
        );
        Ok(())
    }

    pub fn notes(&self) -> Vec<&str> {
        let mut notes = self.warnings.clone();
        if self.effects_unknown {
            notes.insert(0, "Unresolved effects");
        }
        if self.writer_live {
            notes.push("Writer observed");
        }
        notes
    }
}

impl Entry {
    fn run_id(&self) -> Option<&str> {
        match self {
            Self::Peer { .. } => None,
            Self::Child(child) => child.parent_run.as_deref(),
            Self::Handoff { receipt, .. } => Some(&receipt.run_id),
            Self::File(file) => Some(&file.run_id),
            Self::Run { run_id, .. } => Some(run_id),
        }
    }

    pub fn attempt(&self) -> Option<&str> {
        match self {
            Self::Handoff { receipt, .. } if receipt.outcome == "receipt" => {
                Some(&receipt.attempt_id)
            }
            _ => None,
        }
    }

    pub fn summary(&self) -> (&'static str, &str, &str) {
        match self {
            Self::Peer { alias, .. } => ("Peer", alias, "configured"),
            Self::Handoff {
                receipt,
                refreshed_state,
                ..
            } => {
                let state = refreshed_state
                    .as_ref()
                    .or(receipt.state.as_ref())
                    .map_or("unknown", |s| s.trim_start_matches("TASK_STATE_"));
                ("A2A", &receipt.peer, state)
            }
            Self::Run { run_id, status, .. } => ("Run", run_id, status),
            Self::Child(c) => ("Child", &c.child_agent, &c.status),
            Self::File(f) => ("File", &f.path, f.current),
        }
    }

    pub fn detail(&self) -> String {
        match self {
            Self::Peer {
                transport,
                purposes,
                can_send,
                ..
            } => {
                let routes = if purposes.is_empty() {
                    "no routing hints".into()
                } else {
                    purposes.join(", ")
                };
                format!("{transport} · {routes}\nSend granted · {can_send}\nConfiguration only. Reachability unknown.")
            }
            Self::Handoff {
                receipt: r,
                refreshed_state, peer_reported_truncated,
            } => {
                let state = match (&r.task_id, &r.state) {
                    (Some(task), Some(state)) => format!("Task {task}\nAt send · {state}\nLast check · {}\nPeer report only. Work unverified.", refreshed_state.as_deref().unwrap_or("not checked")),
                    _ => "No confirmed receipt. Inspect before retrying.".into(),
                };
                let warning = if *peer_reported_truncated { "Peer output truncated\n" } else { "" };
                format!("{warning}{state}\nAttempt {}\nRun {}", r.attempt_id, r.run_id)
            }
            Self::Child(c) => format!(
                "Role {} · Writer observed {} · Unknown effects {}\nTask {}\nChild session {}\nParent run {}\nAttempt {}",
                c.role, c.writer_live, c.effects_unknown, c.task_id, c.child_session, c.parent_run.as_deref().unwrap_or("unknown"), c.parent_attempt
            ),
            Self::Run {
                tools,
                commands_ok,
                commands_other,
                denied,
                errors,
                unknown_attempts,
                last_check,
                ..
            } => {
                let mut detail = format!("{tools} tool results · {denied} denied · {errors} errors\n{commands_ok} commands OK · {commands_other} other command outcomes\n{unknown_attempts} unanswered attempts · Journal evidence only");
                if let Some(check) = last_check {
                    detail.push_str(&format!(
                        "\nLast stop check · {}\nCheck {}",
                        check.decision, check.check_id
                    ));
                    for citation in &check.citations {
                        detail.push_str(&format!("\nCited {} result", citation.source));
                        if let (Some(tool), Some(status), Some(id)) =
                            (&citation.tool, &citation.status, &citation.attempt_id)
                        {
                            detail.push_str(&format!(" · {tool} · {status}\nAttempt {id}"));
                        }
                    }
                } else {
                    detail.push_str("\nNo stop decision recorded");
                }
                detail
            }
            Self::File(f) => format!(
                "Local comparison with the applied edit\nRun {}\nAttempt {}\nRecovery {}",
                f.run_id, f.attempt_id, f.recovery_id
            ),
        }
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    use soulsteads_harness::{config::Config, journal::SessionIdentity};

    #[test]
    fn report_keeps_project_private_and_uses_only_snapshot_while_writer_is_live() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("private-synthetic-project");
        std::fs::create_dir(&project).unwrap();
        let project = project.canonicalize().unwrap();
        let home = root.path().join("home");
        let config = root.path().join("agent.toml");
        std::fs::write(
            &config,
            format!(
                "[agent]\nid='tester'\ninstructions='Fixture'\n[provider]\nbase_url='http://127.0.0.1:1/v1'\nmodel='fixture'\n[grants]\nworkspace='{}'\ntools=[]\n",
                project.display()
            ),
        )
        .unwrap();
        let loaded = Config::load(&config).unwrap();
        let store = SessionStore::new(&home, "tester").with_single_link(true);
        let session = "session-0001";
        let identity = SessionIdentity {
            provider: "synthetic".into(),
            endpoint_sha256: "fixture-endpoint".into(),
            model: "fixture".into(),
            system_sha256: "fixture-system".into(),
            instructions: vec![],
            workspace: Some(project.to_str().unwrap().into()),
            tools: vec![],
        };
        let writer = store.lock(session).unwrap();
        drop(store.create(session, &identity).unwrap());
        let journal = store.path(session).unwrap();
        let marker = journal.with_extension("lock");
        let before = std::fs::read(&journal).unwrap();
        let marker_before = std::fs::read(&marker).unwrap();
        let live = inspect(&loaded, &home, None, Some(session)).unwrap();
        assert!(live.writer_live);
        assert!(live
            .warnings
            .contains(&"Handoff evidence needs a stopped session lock"));
        assert!(live.entries.is_empty());
        drop(writer);
        let stopped = inspect(&loaded, &home, None, Some(session)).unwrap();
        assert!(!stopped.writer_live);
        assert!(stopped.warnings.is_empty());
        assert_eq!(stopped.project.as_deref(), Some(project.as_path()));
        assert!(!serde_json::to_string(&stopped)
            .unwrap()
            .contains("private-synthetic-project"));
        assert_eq!(std::fs::read(journal).unwrap(), before);
        assert_eq!(std::fs::read(marker).unwrap(), marker_before);
    }
}
