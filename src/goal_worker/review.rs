//! Operator decisions for one explicitly reviewed, live goal worker.
//! The journal remains authoritative; private sidecars are only a handoff.
use super::{check_policy, invalid, Gate, Mode, WorkerPolicy};
use crate::{
    config::Config,
    interactive::{approval_details, terminal_safe},
    policy::{ApprovalDecision, ApprovalRequest, Approver},
    private, HarnessError,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Offer {
    version: u8,
    request: Uuid,
    runner: Uuid,
    session_id: String,
    goal_id: String,
    run_id: String,
    attempt_id: String,
    tool: String,
    effect: String,
    details: String,
    source_sha256: String,
}

impl Offer {
    fn review_id(&self) -> Uuid {
        let mut hash = Sha256::new();
        hash.update([self.version]);
        hash.update(self.runner.as_bytes());
        for field in [
            &self.session_id,
            &self.goal_id,
            &self.run_id,
            &self.attempt_id,
            &self.tool,
            &self.effect,
            &self.details,
            &self.source_sha256,
        ] {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field.as_bytes());
        }
        let bytes: [u8; 16] = hash.finalize()[..16].try_into().unwrap();
        uuid::Builder::from_custom_bytes(bytes).into_uuid()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    version: u8,
    request: Uuid,
    runner: Uuid,
    allow: bool,
}

#[derive(Clone)]
pub struct Review {
    gate: Gate,
    policy: WorkerPolicy,
    config: PathBuf,
    source_sha256: String,
    runner: Uuid,
}

impl Review {
    pub fn new(gate: Gate, policy: WorkerPolicy, config: PathBuf, source_sha256: String) -> Self {
        Self {
            gate,
            policy,
            config,
            source_sha256,
            runner: Uuid::new_v4(),
        }
    }

    fn pending(&self) -> PathBuf {
        self.gate.marker.with_extension("review.json")
    }
    fn decision(&self, id: Uuid) -> PathBuf {
        self.gate.marker.with_extension(format!("review.{id}.json"))
    }
    fn read<T: DeserializeOwned>(&self, path: &Path) -> Result<Option<T>, HarnessError> {
        let file = match private::open_read(self.gate.store.home(), path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        self.gate.verified_file(&file)?;
        let mut bytes = Vec::new();
        file.take(256 * 1024 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > 256 * 1024 {
            return Err(invalid("review is too large"));
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| invalid("invalid review receipt"))
    }
    fn publish<T: Serialize>(&self, path: &Path, value: &T) -> Result<(), HarnessError> {
        let dir = path
            .parent()
            .ok_or_else(|| invalid("invalid review path"))?;
        let tmp = dir.join(format!(".worker-review-{}.tmp", Uuid::new_v4()));
        let mut file = private::create_new(self.gate.store.home(), &tmp, false)?;
        let mut installed = false;
        let result = (|| {
            serde_json::to_writer(&mut file, value).map_err(|_| invalid("cannot encode review"))?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            private::rename_new(self.gate.store.home(), &tmp, path)?;
            installed = true;
            private::sync_dir(self.gate.store.home(), dir)?;
            Ok(())
        })();
        if result.is_err() {
            private::remove_quiet(self.gate.store.home(), &tmp);
            if installed {
                private::remove_quiet(self.gate.store.home(), path);
            }
        }
        result
    }
    // Called only after the caller owns the exclusive worker lease. A crash
    // may leave a pending sidecar; it must never authorize the next worker.
    pub fn clear_stale(&self) -> Result<(), HarnessError> {
        if let Some(offer) = self.read::<Offer>(&self.pending())? {
            private::remove_quiet(self.gate.store.home(), &self.decision(offer.request));
            private::remove_quiet(self.gate.store.home(), &self.pending());
            if self.read::<Offer>(&self.pending())?.is_some() {
                return Err(invalid("cannot clear stale review"));
            }
        }
        Ok(())
    }
    fn check_live(&self, offer: &Offer) -> Result<(), HarnessError> {
        if offer.version != 1
            || offer.request != offer.review_id()
            || offer.session_id != self.gate.session
            || offer.source_sha256 != self.source_sha256
            || !self.gate.runner_alive()?
        {
            return Err(invalid("no matching live review"));
        }
        let loaded = Config::load_for_home(&self.config, self.gate.store.home())?;
        if loaded.source_sha256 != offer.source_sha256
            || check_policy(&loaded, self.gate.store.home())? != self.policy
        {
            return Err(invalid("worker configuration or workspace changed"));
        }
        let enrollment = self.gate.snapshot(&self.policy)?;
        if enrollment.mode == Mode::Cancelled || enrollment.goal_id != offer.goal_id {
            return Err(invalid("review goal is no longer active"));
        }
        let state = self.gate.store.inspect(&self.gate.session)?;
        let records = self.gate.store.records(&self.gate.session)?;
        let goal = crate::journal::goals::progress(&records)?
            .ok_or_else(|| invalid("review journal has no goal"))?;
        if goal.binding.goal_id != offer.goal_id {
            return Err(invalid("review does not match the journal goal"));
        }
        if state.open_run.as_deref() != Some(offer.run_id.as_str())
            || state.torn_tail.is_some()
            || state.unterminated_tail
        {
            return Err(invalid("review run is no longer active"));
        }
        Ok(())
    }
    fn current(&self) -> Result<Offer, HarnessError> {
        let offer: Offer = self
            .read(&self.pending())?
            .ok_or_else(|| invalid("no pending review"))?;
        self.check_live(&offer)?;
        if self
            .read::<Decision>(&self.decision(offer.request))?
            .is_some()
        {
            return Err(invalid("review already decided"));
        }
        Ok(offer)
    }
    pub fn review(&self) -> Result<serde_json::Value, HarnessError> {
        // An idle poll must not take the nonblocking lock needed to admit
        // a worker turn. Only a negative result is useful before locking.
        // Reopen and validate any offer under the same lock as decisions.
        if let Err(error) = private::open_read(self.gate.store.home(), &self.pending()) {
            if error.kind() == std::io::ErrorKind::NotFound {
                return Err(invalid("no pending review"));
            }
            return Err(error.into());
        }
        let _control = self.gate.take(&self.gate.lock)?;
        let offer = self.current()?;
        Ok(
            serde_json::json!({"version":1,"session_id":offer.session_id,"goal_id":offer.goal_id,
            "run_id":offer.run_id,"attempt_id":offer.attempt_id,"request":offer.request,
            "tool":offer.tool,"effect":offer.effect,"details":offer.details}),
        )
    }
    pub fn decide(&self, request: Uuid, allow: bool) -> Result<(), HarnessError> {
        let _control = self.gate.take(&self.gate.lock)?;
        let offer = self.current()?;
        if offer.request != request {
            return Err(invalid("no matching live review"));
        }
        let path = self.decision(request);
        self.publish(
            &path,
            &Decision {
                version: 1,
                request,
                runner: offer.runner,
                allow,
            },
        )?;
        if self.check_live(&offer).is_err()
            || !matches!(self.read::<Offer>(&self.pending()), Ok(Some(current)) if current == offer)
        {
            private::remove_quiet(self.gate.store.home(), &path);
            return Err(invalid("review ended before the decision was submitted"));
        }
        Ok(())
    }
}

struct Pending<'a> {
    review: &'a Review,
    request: Uuid,
}
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        private::remove_quiet(self.review.gate.store.home(), &self.review.pending());
        private::remove_quiet(
            self.review.gate.store.home(),
            &self.review.decision(self.request),
        );
    }
}

#[async_trait::async_trait]
impl Approver for Review {
    async fn approve(&self, req: &ApprovalRequest, cancel: &CancellationToken) -> ApprovalDecision {
        let source = "goal_worker_review".to_string();
        let deny = |reason: String| ApprovalDecision::Deny {
            source: source.clone(),
            reason,
        };
        let details = match approval_details(req) {
            Ok(s) => s,
            Err(e) => return deny(e),
        };
        let mut offer = Offer {
            version: 1,
            request: Uuid::nil(),
            runner: self.runner,
            session_id: req.session_id.clone(),
            goal_id: match self.gate.snapshot(&self.policy) {
                Ok(e) => e.goal_id,
                Err(_) => return deny("goal review unavailable".into()),
            },
            run_id: req.run_id.clone(),
            attempt_id: req.attempt_id.clone(),
            tool: terminal_safe(&req.tool, false),
            effect: req.effect.into(),
            details,
            source_sha256: self.source_sha256.clone(),
        };
        offer.request = offer.review_id();
        if offer.session_id != self.gate.session || self.publish(&self.pending(), &offer).is_err() {
            return deny("private review could not be published".into());
        }
        let _pending = Pending {
            review: self,
            request: offer.request,
        };
        loop {
            if cancel.is_cancelled() {
                return ApprovalDecision::Cancelled { source };
            }
            // A long review may last hours. Poll only the small decision
            // receipt; do not repeatedly rescan a growing session journal.
            // Once a decision appears, serialize with cancellation and
            // revalidate the entire offer and current pinned authority.
            let available = match self.read::<Decision>(&self.decision(offer.request)) {
                Ok(value) => value.is_some(),
                Err(_) => return deny("review decision is unavailable".into()),
            };
            if available {
                let decision = (|| -> Result<Option<Decision>, HarnessError> {
                    let _control = self.gate.take(&self.gate.lock)?;
                    self.check_live(&offer)?;
                    if self.read::<Offer>(&self.pending())?.as_ref() != Some(&offer) {
                        return Err(invalid("review changed"));
                    }
                    self.read(&self.decision(offer.request))
                })();
                match decision {
                    Ok(Some(d))
                        if d.version == 1
                            && d.request == offer.request
                            && d.runner == offer.runner =>
                    {
                        if cancel.is_cancelled() {
                            return ApprovalDecision::Cancelled { source };
                        }
                        return if d.allow {
                            ApprovalDecision::Allow { source }
                        } else {
                            deny("operator denied the request".into())
                        };
                    }
                    Err(HarnessError::SessionLocked(_)) => {}
                    _ => return deny("review is unavailable or no longer matches".into()),
                }
            }
            tokio::select! { _ = cancel.cancelled() => return ApprovalDecision::Cancelled { source },
            _ = tokio::time::sleep(Duration::from_millis(120)) => {} }
        }
    }
}
