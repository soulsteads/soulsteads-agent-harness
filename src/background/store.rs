//! Small, private operator receipts for one detached invocation. The session
//! journal remains the source of truth for all model and tool effects.
use super::{invalid, now, question::PENDING_QUESTION, Offer, Progress, Receipt, Terminal};
use crate::{config::Loaded, private, HarnessError};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{ErrorKind, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Clone)]
pub struct Store {
    home: PathBuf,
    root: PathBuf,
    agent: String,
    source_sha256: String,
}

pub(crate) struct WorkReceipt {
    pub(crate) receipt: Receipt,
    pub(crate) wait: Option<WorkWait>,
}

pub(crate) enum WorkWait {
    Approval(String),
    Question(String),
}

impl Store {
    pub fn new(home: &Path, loaded: &Loaded) -> Result<Self, HarnessError> {
        let agent = &loaded.config.agent.id;
        if agent.is_empty() || agent == "." || agent == ".." || agent.contains('/') {
            return Err(invalid("invalid agent identifier"));
        }
        Ok(Self {
            home: home.to_owned(),
            root: home.join("agents").join(agent).join("background"),
            agent: agent.clone(),
            source_sha256: loaded.source_sha256.clone(),
        })
    }

    pub fn task(&self, id: Uuid) -> Task {
        Task {
            home: self.home.clone(),
            dir: self.root.join(id.to_string()),
            agent: self.agent.clone(),
            source_sha256: self.source_sha256.clone(),
            id,
        }
    }

    pub fn list(&self, limit: usize) -> Result<Vec<Receipt>, HarnessError> {
        let names = match private::list_names_bounded(&self.home, &self.root, 16384) {
            Ok(names) => names,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        let mut rows = Vec::new();
        for id in names.iter().filter_map(|s| Uuid::parse_str(s).ok()) {
            let task = self.task(id);
            if let Some(start) = task.read::<Started>("started.json")? {
                rows.push((start.started_ms, id));
            }
        }
        rows.sort_unstable_by(|a, b| b.cmp(a));
        rows.into_iter()
            .take(limit)
            .map(|(_, id)| self.task(id).status(false, false))
            .collect()
    }

    /// Join receipts only after their session has been proven to belong to
    /// the selected project. A receipt's own label cannot establish scope.
    pub(crate) fn work_receipts(
        &self,
        sessions: &BTreeSet<Uuid>,
    ) -> Result<(Vec<WorkReceipt>, bool), HarnessError> {
        if sessions.is_empty() {
            return Ok((vec![], false));
        }
        const MAX_ENTRIES: usize = 512;
        let names = match private::list_names_bounded(&self.home, &self.root, MAX_ENTRIES + 1) {
            Ok(names) => names,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok((vec![], false)),
            Err(e) => return Err(e.into()),
        };
        let mut limited = names.len() > MAX_ENTRIES;
        let mut receipts = Vec::new();
        let in_project = |progress: &Progress| {
            progress
                .session_id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok())
                .is_some_and(|id| sessions.contains(&id))
        };
        for id in names
            .iter()
            .take(MAX_ENTRIES)
            .filter_map(|name| Uuid::parse_str(name).ok())
        {
            let task = self.task(id);
            match task.read::<Progress>("progress.json") {
                Ok(Some(progress)) if in_project(&progress) => {
                    match task.status_with_wait(false, false) {
                        Ok((receipt, wait)) if in_project(&receipt.progress) => {
                            receipts.push(WorkReceipt { receipt, wait });
                        }
                        Ok(_) => {}
                        Err(_) => limited = true,
                    }
                }
                Ok(_) => {}
                Err(_) => limited = true,
            }
        }
        Ok((receipts, limited))
    }
}

#[derive(Clone)]
pub struct Task {
    pub(super) home: PathBuf,
    pub(super) dir: PathBuf,
    pub(super) id: Uuid,
    pub(super) agent: String,
    pub(super) source_sha256: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Started {
    version: u32,
    id: Uuid,
    started_ms: u64,
    label: Option<String>,
}

fn verified(file: &File, may_have_been_replaced: bool) -> Result<(), HarnessError> {
    let meta = file.metadata()?;
    // SAFETY: geteuid has no arguments or memory preconditions.
    let owner = unsafe { libc::geteuid() };
    // Progress is atomically replaced. A pending review disappears as
    // soon as it settles. Either may be unlinked just after we open it.
    if meta.uid() != owner
        || meta.nlink() > 1
        || (!may_have_been_replaced && meta.nlink() != 1)
        || meta.mode() & 0o077 != 0
    {
        return Err(invalid("expected a private, single-link worker file"));
    }
    Ok(())
}

impl Task {
    pub(super) fn begin(&self, label: Option<String>) -> Result<File, HarnessError> {
        super::validate_label(label.as_deref())?;
        private::ensure_dirs(&self.home, &self.dir)?;
        // The task ID is single use. Never reopen an old task to retry it.
        let owner = private::create_new(&self.home, &self.dir.join("owner.lock"), false)?;
        verified(&owner, false)?;
        owner
            .try_lock()
            .map_err(|_| invalid("could not acquire background lease"))?;
        self.publish(
            "started.json",
            &Started {
                version: 1,
                id: self.id,
                started_ms: now(),
                label,
            },
        )?;
        private::sync_dir(&self.home, self.dir.parent().unwrap())?;
        Ok(owner)
    }

    fn alive(&self) -> Result<bool, HarnessError> {
        let file = private::open_read(&self.home, &self.dir.join("owner.lock"))?;
        verified(&file, false)?;
        match file.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    pub(super) fn read<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>, HarnessError> {
        let path = self.dir.join(name);
        let file = match private::open_read(&self.home, &path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        verified(
            &file,
            matches!(name, "progress.json" | "pending.json" | PENDING_QUESTION),
        )?;
        let mut bytes = Vec::new();
        file.take(256 * 1024 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > 256 * 1024 {
            return Err(invalid("oversized worker receipt"));
        }
        let record =
            serde_json::from_slice(&bytes).map_err(|_| invalid("invalid worker receipt"))?;
        Ok(Some(record))
    }

    pub(super) fn publish(&self, name: &str, value: &impl Serialize) -> Result<(), HarnessError> {
        // Only the advisory progress view can be replaced. Keep durable
        // approvals, decisions, lifecycle receipts and the engine journal
        // independent of how often we update the view.
        let snapshot = name == "progress.json";
        let tmp = self.dir.join(format!(".tmp-{}", Uuid::new_v4()));
        let dest = self.dir.join(name);
        let mut file = private::create_new(&self.home, &tmp, false)?;
        let result = (|| {
            serde_json::to_writer(&mut file, value)
                .map_err(|_| invalid("could not publish worker receipt"))?;
            file.write_all(b"\n")?;
            if snapshot {
                private::rename_replace(&self.home, &tmp, &dest)?;
            } else {
                file.sync_all()?;
                private::rename_new(&self.home, &tmp, &dest)?;
                private::sync_dir(&self.home, &self.dir)?;
            }
            Ok::<_, HarnessError>(())
        })();
        if result.is_err() {
            private::remove_quiet(&self.home, &tmp);
        }
        result
    }

    fn started(&self) -> Result<Started, HarnessError> {
        self.read::<Started>("started.json")?
            .filter(|s| s.version == 1 && s.id == self.id)
            .ok_or_else(|| invalid("unknown background task"))
    }

    pub(super) fn cancelled(&self) -> Result<bool, HarnessError> {
        match self.read::<Uuid>("cancel.json")? {
            None => Ok(false),
            Some(id) if id == self.id => Ok(true),
            _ => Err(invalid("wrong cancellation receipt")),
        }
    }

    pub fn status(&self, review: bool, result: bool) -> Result<Receipt, HarnessError> {
        self.status_with_wait(review, result)
            .map(|(report, _)| report)
    }

    fn status_with_wait(
        &self,
        review: bool,
        result: bool,
    ) -> Result<(Receipt, Option<WorkWait>), HarnessError> {
        let start = self.started()?;
        let alive = self.alive()?;
        let finished = self.read::<Terminal>("finished.json")?;
        let mut report = Receipt {
            version: 1,
            id: self.id,
            started_ms: start.started_ms,
            label: start.label,
            status: "running".into(),
            terminal: false,
            progress: Default::default(),
            review: None,
            result: None,
            result_truncated: false,
            error_code: None,
            finished_ms: None,
        };
        if let Some(end) = finished {
            if end.id != self.id {
                return Err(invalid("wrong completion receipt"));
            }
            report.terminal = true;
            report.finished_ms = Some(end.finished_ms);
            report.status = end.status;
            report.error_code = end.error_code;
            if result {
                report.result = end.result;
                report.result_truncated = end.result_truncated;
            }
            report.progress = end.progress;
            return Ok((report, None));
        }
        let progress = self.read::<Progress>("progress.json")?.unwrap_or_default();
        let mut wait = None;
        if !alive {
            // A vanished owner is never completion or authorization to replay.
            report.status = "interrupted".into();
            report.terminal = true;
        } else if self.cancelled()? {
            report.status = "cancel_requested".into();
        } else if let Some(offer) = self.read::<Offer>("pending.json")? {
            if offer.task_id != self.id
                || offer.request != offer.review_id()
                || progress.session_id.as_deref() != Some(&offer.session_id)
                || progress.run_id.as_deref() != Some(&offer.run_id)
            {
                return Err(invalid("approval does not belong to this run"));
            }
            wait = Some(WorkWait::Approval(offer.attempt_id.clone()));
            if self
                .read::<super::Decision>(&offer.response_file())?
                .is_some()
            {
                report.status = "decision_submitted".into();
            } else {
                report.status = "needs_approval".into();
                if review {
                    report.review = Some(offer);
                }
            }
        } else if let Some(question) = self.pending_question(&progress)? {
            report.status = question.pending_status(self)?.into();
            wait = Some(WorkWait::Question(question.attempt_id));
        }
        report.progress = progress;
        Ok((report, wait))
    }

    /// Submit a cooperative cancellation, never signal a PID from disk.
    pub fn cancel(&self) -> Result<(), HarnessError> {
        // A broken progress view or unreadable offer must not leave the
        // operator unable to stop an otherwise live run.
        self.started()?;
        if !self.alive()? || self.read::<Terminal>("finished.json")?.is_some() {
            return Err(invalid("task is no longer active"));
        }
        if self.cancelled()? {
            return Ok(());
        }
        match self.publish("cancel.json", &self.id) {
            Err(_) if self.cancelled()? => Ok(()),
            result => result,
        }
    }

    pub fn decide(&self, request: Uuid, allow: bool) -> Result<(), HarnessError> {
        let offer = self
            .status(true, false)?
            .review
            .filter(|s| s.request == request)
            .ok_or_else(|| invalid("no matching live approval request"))?;
        self.publish(&offer.response_file(), &super::Decision::new(&offer, allow))
    }

    /// The durable inbox checks the exact journal owner under its admission
    /// lock. A delayed command cannot steer a later run in this session.
    pub fn steer(&self, text: &str) -> Result<crate::followup::Queued, HarnessError> {
        let current = self.status(false, false)?;
        if current.terminal || current.status == "cancel_requested" {
            return Err(invalid("task is no longer accepting corrections"));
        }
        let (Some(sid), Some(run)) = (current.progress.session_id, current.progress.run_id) else {
            return Err(invalid("wait for the run to start before steering"));
        };
        let store = crate::journal::SessionStore::new(&self.home, &self.agent);
        crate::followup::enqueue_turn(&store, &sid, &run, &Uuid::new_v4().to_string(), text)
    }

    /// Check a specific correction after the worker or launcher has exited.
    /// A leftover inbox file alone cannot confirm delivery after a crash.
    pub fn steer_status(&self, id: Uuid) -> Result<serde_json::Value, HarnessError> {
        let current = self.status(false, false)?;
        let (Some(sid), Some(run)) = (current.progress.session_id, current.progress.run_id) else {
            return Err(invalid("task has no associated run"));
        };
        let store = crate::journal::SessionStore::new(&self.home, &self.agent);
        let mut status = crate::followup::status_turn(&store, &sid, &id.to_string(), &run)?
            .ok_or_else(|| invalid("unknown correction for this task"))?;
        if current.terminal && status["state"] == "queued" {
            status["state"] = "undelivered".into();
        }
        Ok(status)
    }
}
