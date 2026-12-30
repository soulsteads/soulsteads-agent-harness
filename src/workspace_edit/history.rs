//! Attribute reviewed edits to a recorded user turn using private local state.
use super::{
    preview_revert, read_manifest, read_manifest_bounded, read_result, refuse, save, state, Review,
    TOOL,
};
use crate::journal::{Record, SessionStore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    io::{self, Read},
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const JOURNAL_BYTES: u64 = 16 * 1024 * 1024;
const REVIEW_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TURNS: usize = 24;
const MAX_BATCHES: usize = 64;
const MAX_REVISIONS: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TurnOrigin {
    agent: String,
    session: String,
    run: String,
    attempt: Uuid,
    pub(super) original: Uuid,
}

impl TurnOrigin {
    pub(crate) fn new(agent: &str, session: &str, run: &str, attempt: &str) -> io::Result<Self> {
        let attempt = Uuid::parse_str(attempt).map_err(|_| refuse("invalid edit attempt ID"))?;
        Ok(Self {
            agent: agent.into(),
            session: session.into(),
            run: run.into(),
            attempt,
            original: attempt,
        })
    }
}

struct Attempt {
    id: Uuid,
    call: String,
    // Older versions returned a separately generated ID in a complete tool result.
    reported: Option<Uuid>,
}

struct Turn {
    ordinal: usize,
    run: String,
    status: String,
    finished_record: usize,
    attempts: Vec<Attempt>,
}

fn journal_turns(
    store: &SessionStore,
    session: &str,
    workspace: &Path,
    selected: Option<&str>,
) -> io::Result<(VecDeque<Turn>, bool, bool)> {
    let (snapshot, records, _) = store
        .closed_source(session, JOURNAL_BYTES)
        .map_err(io::Error::other)?;
    let blocked = snapshot.effects_unknown() || snapshot.pending_check.is_some();
    let mut turns = VecDeque::new();
    let mut limited = false;
    let mut granted = false;
    let mut current = None::<Turn>;
    let mut ordinal = 0;
    for (offset, record) in records.into_iter().enumerate() {
        match record {
            Record::SessionStarted {
                workspace: root, ..
            }
            | Record::GrantsChanged {
                new_workspace: root,
                ..
            } => {
                granted = root.as_deref().map(Path::new) == Some(workspace);
            }
            Record::UserMessage { run_id, .. } => {
                ordinal += 1;
                current = (granted && selected.is_none_or(|selected| selected == run_id))
                    .then_some(Turn {
                        ordinal,
                        run: run_id,
                        status: String::new(),
                        finished_record: 0,
                        attempts: Vec::new(),
                    });
            }
            Record::ToolAttempt {
                run_id,
                attempt_id,
                call_id,
                name,
                check_id: None,
                ..
            } if name == TOOL => {
                if let Some(turn) = current.as_mut().filter(|turn| turn.run == run_id) {
                    let id = Uuid::parse_str(&attempt_id)
                        .map_err(|_| refuse("invalid reviewed edit attempt in journal"))?;
                    if turn.attempts.iter().any(|attempt| attempt.id == id) {
                        return Err(refuse("duplicate reviewed edit attempt in journal"));
                    }
                    if turn.attempts.len() == MAX_BATCHES {
                        return Err(refuse("turn has too many reviewed edits"));
                    }
                    turn.attempts.push(Attempt {
                        id,
                        call: call_id,
                        reported: None,
                    });
                }
            }
            Record::ToolResult {
                run_id,
                attempt_id,
                call_id,
                status,
                content,
                truncated: false,
                check_id: None,
            } if matches!(status.as_str(), "ok" | "error" | "cancelled") => {
                if let Some(turn) = current.as_mut().filter(|turn| turn.run == run_id) {
                    let id = Uuid::parse_str(&attempt_id).ok();
                    if let Some(item) = turn
                        .attempts
                        .iter_mut()
                        .find(|a| Some(a.id) == id && a.call == call_id)
                    {
                        let json = content.strip_prefix("ERROR: ").unwrap_or(&content);
                        item.reported = serde_json::from_str::<super::PriorResult>(json)
                            .ok()
                            .map(|result| result.recovery);
                    }
                }
            }
            Record::RunFinished { run_id, status, .. } => {
                if current.as_ref().is_some_and(|turn| turn.run == run_id) {
                    let mut turn = current.take().expect("matched current turn");
                    turn.status = status;
                    turn.finished_record = offset + 1;
                    if selected.is_some() || !turn.attempts.is_empty() {
                        turns.push_front(turn);
                        if turns.len() > MAX_TURNS {
                            turns.pop_back();
                            limited = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if selected.is_some() && turns.len() != 1 {
        return Err(refuse(
            "turn is unavailable in the selected session and workspace",
        ));
    }
    Ok((turns, limited, blocked))
}

fn original(
    store: &SessionStore,
    session: &str,
    run: &str,
    workspace: &Path,
    attempt: &Attempt,
    budget: &mut u64,
) -> io::Result<Option<(TurnOrigin, Review)>> {
    let id = attempt.reported.unwrap_or(attempt.id);
    let review = match read_manifest_bounded(store.home(), id, budget) {
        Ok(manifest) => manifest.review,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let origin = TurnOrigin {
        agent: store.agent_id().into(),
        session: session.into(),
        run: run.into(),
        attempt: attempt.id,
        original: id,
    };
    let trusted = match &review.turn {
        Some(saved) => saved == &origin && id == attempt.id,
        None => attempt.reported == Some(id),
    };
    if !trusted || review.reverts.is_some() || review.root != workspace {
        return Err(refuse("edit recovery does not match the selected turn"));
    }
    Ok(Some((origin, review)))
}

#[derive(Serialize, Deserialize)]
struct Revision {
    recovery: Uuid,
    reverts: Uuid,
}

fn revision_dir(home: &Path, original: Uuid) -> PathBuf {
    state(home, original).join("turn-revisions")
}

pub(super) fn record_revision(
    home: &Path,
    original: Uuid,
    id: Uuid,
    source: Uuid,
) -> io::Result<()> {
    let directory = revision_dir(home, original);
    crate::private::ensure_dirs(home, &directory)?;
    save(
        home,
        &directory,
        &format!("{id}.json"),
        &Revision {
            recovery: id,
            reverts: source,
        },
    )?;
    crate::private::sync_dir(home, &state(home, original))
}

fn revisions(home: &Path, original: Uuid) -> io::Result<Vec<Revision>> {
    let directory = revision_dir(home, original);
    let mut names = match crate::private::list_names_bounded(home, &directory, MAX_REVISIONS) {
        Ok(names) => names,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    names.sort_unstable();
    names
        .into_iter()
        .filter_map(|name| {
            let id = Uuid::parse_str(name.strip_suffix(".json")?).ok()?;
            Some((name, id))
        })
        .map(|(name, id)| {
            let file = crate::private::open_read(home, &directory.join(name))?;
            if file.metadata()?.len() > 512 {
                return Err(refuse("turn revision record exceeds budget"));
            }
            let revision: Revision = serde_json::from_reader(file.take(512))?;
            if revision.recovery != id {
                return Err(refuse(
                    "turn revision record does not match its recovery ID",
                ));
            }
            Ok(revision)
        })
        .collect()
}

fn outcome(home: &Path, id: Uuid) -> io::Result<Value> {
    match read_result(home, id) {
        Ok(result) => Ok(
            json!({"files":result.files,"has_confirmed_files":result.files.iter().any(|f| f.status == "applied")}),
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Value::Null),
        Err(error) => Err(error),
    }
}

/// A fresh comparison to one applied file. No file contents leave this module.
#[derive(Serialize)]
pub struct FileObservation {
    pub run_id: String,
    pub attempt_id: Uuid,
    pub recovery_id: Uuid,
    pub path: String,
    pub current: &'static str,
}

/// Check the same manifest that was attributed to the original turn, without
/// exporting the before/after bytes or trusting arbitrary paths in tool output.
pub fn observe_applied(
    store: &SessionStore,
    session: &str,
    workspace: &Path,
) -> io::Result<(Vec<FileObservation>, bool)> {
    let _lock = store
        .lock_existing_for_read(session)
        .map_err(io::Error::other)?;
    let (turns, mut limited, blocked) = journal_turns(store, session, workspace, None)?;
    if blocked {
        return Err(refuse("session effects are unresolved"));
    }
    let mut budget = REVIEW_BYTES;
    let mut files = Vec::new();
    let mut batches = 0;
    for turn in turns {
        for attempt in &turn.attempts {
            if batches == MAX_BATCHES {
                return Ok((files, true));
            }
            batches += 1;
            let Some((origin, review)) =
                original(store, session, &turn.run, workspace, attempt, &mut budget)?
            else {
                limited = true;
                continue;
            };
            let result = read_result(store.home(), origin.original)?;
            let base = review.current_base();
            for file in &review.files {
                if !result
                    .files
                    .iter()
                    .any(|r| r.path == file.path() && r.status == "applied")
                {
                    limited = true;
                    continue;
                }
                let current = match base
                    .as_ref()
                    .ok()
                    .and_then(|dir| file.current_parent(dir).ok())
                    .and_then(|(parent, name)| file.current_version(&parent, name).ok())
                {
                    Some("proposed") => "matches_edit",
                    Some("original") => "original",
                    Some("changed") => "changed",
                    _ => "unavailable",
                };
                files.push(FileObservation {
                    run_id: turn.run.clone(),
                    attempt_id: attempt.id,
                    recovery_id: origin.original,
                    path: file.path().to_owned(),
                    current,
                });
            }
        }
    }
    Ok((files, limited))
}

/// Show only local journal attribution, file paths, and recorded outcomes.
pub fn list(
    store: &SessionStore,
    session: &str,
    workspace: &Path,
    run: Option<&str>,
) -> io::Result<Value> {
    if store.writer_live(session).map_err(io::Error::other)? {
        return Err(refuse("session is in use"));
    }
    let (turns, mut limited, blocked) = journal_turns(store, session, workspace, run)?;
    let mut shown = 0;
    let mut budget = REVIEW_BYTES;
    let mut rows = Vec::new();
    for turn in turns {
        if shown + turn.attempts.len() > MAX_BATCHES {
            limited = true;
            break;
        }
        shown += turn.attempts.len();
        let mut edits = Vec::new();
        for attempt in &turn.attempts {
            let Some((origin, _)) =
                original(store, session, &turn.run, workspace, attempt, &mut budget)?
            else {
                edits.push(json!({"attempt":attempt.id,"recovery":null,"recorded":null}));
                continue;
            };
            let history = revisions(store.home(), origin.original)?
                .into_iter()
                .map(|revision| {
                    Ok(
                        json!({"recovery":revision.recovery,"reverts":revision.reverts,
                        "recorded":outcome(store.home(), revision.recovery)?}),
                    )
                })
                .collect::<io::Result<Vec<_>>>()?;
            edits.push(json!({"attempt":attempt.id,"recovery":origin.original,
                "recorded":outcome(store.home(), origin.original)?, "revisions":history}));
        }
        rows.push(
            json!({"turn":turn.ordinal,"run":turn.run,"finished_record":turn.finished_record,
            "status":turn.status,"edits":edits}),
        );
    }
    Ok(
        json!({"session":session,"workspace":workspace,"limited":limited,
        "unresolved_session_effects":blocked,"turns":rows}),
    )
}

/// Review one original batch or a recorded reversal belonging to the turn.
pub fn preview(
    store: &SessionStore,
    session: &str,
    run: &str,
    recovery: &str,
    workspace: &Path,
    cap: usize,
    cancel: &CancellationToken,
) -> io::Result<Review> {
    let id = Uuid::parse_str(recovery).map_err(|_| refuse("invalid edit recovery ID"))?;
    let (turns, _, blocked) = journal_turns(store, session, workspace, Some(run))?;
    if blocked {
        return Err(refuse(
            "session has unresolved effects; inspect and reconcile it first",
        ));
    }
    let mut budget = REVIEW_BYTES;
    let turn = turns.front().expect("a selected turn was required");
    for attempt in &turn.attempts {
        let Some((origin, _)) = original(store, session, run, workspace, attempt, &mut budget)?
        else {
            continue;
        };
        if id != origin.original {
            let Some(revision) = revisions(store.home(), origin.original)?
                .into_iter()
                .find(|revision| revision.recovery == id)
            else {
                continue;
            };
            let recorded = read_manifest(store.home(), id)?.review;
            if recorded.turn.as_ref() != Some(&origin) || recorded.reverts != Some(revision.reverts)
            {
                return Err(refuse("revision does not match the selected turn"));
            }
        }
        let mut review = preview_revert(store.home(), workspace, recovery, cap, cancel)?;
        review.turn = Some(origin);
        return Ok(review);
    }
    Err(refuse("edit recovery is absent from the selected turn"))
}
