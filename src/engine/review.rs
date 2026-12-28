//! Follow an already approved independent A2A review. No sends, implicit
//! model requests, grant changes, tool replay, or file merging happen here.
use super::*;
use crate::{
    a2a,
    config::Config,
    journal::review::{Event as ReviewEvent, Review, Snapshot},
};
use serde_json::json;

use crate::journal::review::MAX_RESULT_BYTES;

fn invalid(reason: &str) -> HarnessError {
    HarnessError::SessionInvalid(reason.to_owned())
}

fn binding(
    store: &SessionStore,
    config: &Config,
    session: &str,
    attempt: &str,
) -> Result<Review, HarnessError> {
    let original = a2a::select_reconciliation(store, session, attempt, &config.a2a_peers)?;
    if !original.asynchronous {
        return Err(invalid(
            "select an approved asynchronous A2A review receipt",
        ));
    }
    Ok(Review {
        version: 1,
        attempt_id: attempt.into(),
        task_id: original.task_id,
        peer: original.peer,
        receipt_sha256: original.receipt_sha256,
    })
}

fn received<'a>(records: &'a [Record], selected: &Review) -> Option<(usize, &'a str)> {
    records.iter().enumerate().find_map(|(i, r)| match r {
        Record::ParallelReview {
            event:
                ReviewEvent::Received {
                    review,
                    untrusted_peer_text,
                },
        } if review == selected => Some((i, untrusted_peer_text.as_str())),
        _ => None,
    })
}

fn receipt_json(parent: &str, review: &Review, text: &str, already: bool) -> Value {
    json!({"session_id":parent,"attempt_id":review.attempt_id,"peer":review.peer,"task_id":review.task_id,
        "state":"TASK_STATE_COMPLETED","recorded":true,"already_recorded":already,"untrusted_peer_text":text})
}

impl Engine {
    fn review_store(&self) -> Result<SessionStore, HarnessError> {
        if self.delegation.is_some() || self.goal.is_some() || self.workboard.is_some() {
            return Err(invalid(
                "use parallel reviews in an independent coordinator session",
            ));
        }
        a2a::authorize_reconciliation(&self.policy)?;
        Ok(self.store.clone().with_single_link(true))
    }

    fn review_identity(&self, snapshot: &Snapshot) -> Result<(), HarnessError> {
        self.check_resume(
            &snapshot.state,
            &empty_review_request(snapshot.state.session_id.clone()),
        )?;
        Ok(())
    }

    /// Create a new working conversation and bind the branch to the exact
    /// approved task in the parent. No receipt authority is copied.
    pub fn fork_review(
        &self,
        config: &Config,
        parent: &str,
        attempt: &str,
    ) -> Result<Value, HarnessError> {
        let store = self.review_store()?;
        let lock = store.lock_existing_for_read(parent)?;
        let review = binding(&store, config, parent, attempt)?;
        let mut source = store.fork_source(parent, None, None, &lock)?;
        if source.whole.received_reviews.contains_key(attempt) {
            return Err(invalid(
                "the original session has already received this review",
            ));
        }
        self.check_resume(&source.whole, &empty_review_request(parent.into()))?;
        if !source.whole.open_jobs.is_empty() {
            return Err(invalid("finish background jobs before forking a review"));
        }
        self.check_history_images(parent, &source.messages)?;
        source.review = Some(review.clone());
        let id = uuid::Uuid::new_v4().to_string();
        let identity = self.identity(&sha256_hex(self.system_pin_text.as_bytes()));
        let lineage = store.publish_fork(&id, &identity, source, &self.policy.limits)?;
        Ok(
            json!({"kind":"parallel_review_fork","session_id":id,"parent_session_id":parent,
            "attempt_id":attempt,"peer":review.peer,"task_id":review.task_id,
            "forked_from":lineage,"tools_replayed":false,"workspace_restored":false}),
        )
    }

    /// Wait only on the selected review. The working fork stays available
    /// throughout. Repeated delivery after a process restart is a local read.
    pub async fn receive_review(
        &self,
        config: &Config,
        parent: &str,
        attempt: &str,
        wait: Option<u64>,
        cancel: &CancellationToken,
    ) -> Result<Value, HarnessError> {
        let store = self.review_store()?;
        if wait.is_some_and(|n| !(1..=60).contains(&n)) {
            return Err(invalid("review wait must be 1 to 60 seconds"));
        }
        let (review, original) = {
            let lock = store.lock_existing_for_read(parent)?;
            let snapshot = store.review_snapshot(parent, &lock, None)?;
            self.review_identity(&snapshot)?;
            let review = binding(&store, config, parent, attempt)?;
            if let Some((_, text)) = received(&snapshot.records, &review) {
                return Ok(receipt_json(parent, &review, text, true));
            }
            (review, snapshot.sha256)
        };
        let deadline = wait.map(|s| Instant::now() + Duration::from_secs(s));
        let mut pending = None;
        let text = loop {
            let query = a2a::reconcile_peer_task(config, store.home(), parent, attempt, cancel);
            let result = match deadline {
                None => query.await?,
                Some(end) => match tokio::time::timeout_at(end, query).await {
                    Ok(result) => result?,
                    Err(_) => return pending.ok_or(HarnessError::A2aWaitExpired),
                },
            };
            if result.receipt_sha256 != review.receipt_sha256
                || result.peer != review.peer
                || result.task_id != review.task_id
            {
                return Err(invalid("A2A review receipt changed"));
            }
            if result.peer_reported_completed() {
                if result.observation["peer_reported_truncated"] == true {
                    return Err(HarnessError::A2aReadback(
                        "review_report_truncated: peer hit its output limit. Inspect the original task before requesting another review"
                    ));
                }
                break result.observation["untrusted_peer_text"]
                    .as_str()
                    .filter(|text| !text.trim().is_empty())
                    .ok_or(HarnessError::A2aReadback(
                        "review_report_missing: completed task has no usable report within limits.tool_output_max_bytes (maximum 4096 bytes including framing). Check the peer or increase the limit and retry receive-review on this attempt. No report recorded"
                    ))?
                    .to_owned();
            }
            let state = &result.observation["state"];
            let report = json!({"session_id":parent,"attempt_id":attempt,"peer":review.peer,
                "task_id":review.task_id,"state":state,"recorded":false});
            if deadline.is_none()
                || !matches!(
                    state.as_str(),
                    Some("TASK_STATE_SUBMITTED" | "TASK_STATE_WORKING")
                )
            {
                return Ok(report);
            }
            pending = Some(report);
            tokio::select! {
                _=cancel.cancelled()=>return Err(HarnessError::A2aReadback("review read cancelled")),
                _=tokio::time::sleep_until((Instant::now()+Duration::from_millis(500)).min(deadline.unwrap()))=>{}
            }
        };
        let lock = store.lock(parent)?;
        let now = store.review_snapshot(parent, &lock, None)?;
        self.review_identity(&now)?;
        if binding(&store, config, parent, attempt)? != review {
            return Err(invalid("A2A review receipt changed before recording"));
        }
        if let Some((_, text)) = received(&now.records, &review) {
            return Ok(receipt_json(parent, &review, text, true));
        }
        if cancel.is_cancelled() || now.sha256 != original {
            return Err(invalid(
                "review stopped or parent changed, receive the same review again",
            ));
        }
        store.append_review(
            &now,
            &lock,
            ReviewEvent::Received {
                review: review.clone(),
                untrusted_peer_text: text.clone(),
            },
        )?;
        Ok(receipt_json(parent, &review, &text, false))
    }

    /// Preview two exact journals, then optionally record the reviewed fork
    /// result in the parent under both locks. No filesystem writes outside
    /// the session store. A changed parent or fork invalidates the preview.
    pub fn join_review(
        &self,
        config: &Config,
        child: &str,
        apply: Option<&str>,
        accept_overlap: bool,
    ) -> Result<Value, HarnessError> {
        if accept_overlap && apply.is_none() {
            return Err(invalid("use --accept-overlap only with --apply"));
        }
        let store = self.review_store()?;
        let child_lock = store.lock_existing_for_read(child)?;
        let fork = store.review_snapshot(child, &child_lock, None)?;
        self.review_identity(&fork)?;
        let lineage = fork
            .state
            .forked_from
            .as_ref()
            .ok_or_else(|| invalid("select the parallel review fork"))?;
        let Some(Record::ParallelReview {
            event: ReviewEvent::Forked { review },
        }) = fork.records.get(lineage.context_messages + 2)
        else {
            return Err(invalid("select a fork created with a2a fork-review"));
        };
        let parent = &lineage.parent_session_id;
        let lock = if apply.is_some() {
            store.lock(parent)?
        } else {
            store.lock_existing_for_read(parent)?
        };
        let main = store.review_snapshot(parent, &lock, Some(lineage))?;
        self.review_identity(&main)?;
        if &binding(&store, config, parent, &review.attempt_id)? != review {
            return Err(invalid(
                "the original review task is no longer bound to this fork",
            ));
        }
        if let Some((previous, joined_digest)) = main.records.iter().find_map(|r| match r {
            Record::ParallelReview {
                event:
                    ReviewEvent::Joined {
                        fork_session_id,
                        fork_sha256,
                        join_sha256,
                        ..
                    },
            } if fork_session_id == child => Some((join_sha256, fork_sha256)),
            _ => None,
        }) {
            let advanced = joined_digest != &fork.sha256;
            if advanced && apply.is_some() {
                return Err(invalid(
                    "this fork changed after joining. Later work has not been joined",
                ));
            }
            if apply.is_some_and(|pin| pin != previous) {
                return Err(invalid("this fork has already been joined"));
            }
            return Ok(
                json!({"session_id":parent,"fork_session_id":child,"already_applied":true,
                "applied":!advanced,"unjoined_work":advanced,"join_sha256":previous,
                "joined_fork_sha256":joined_digest,"current_fork_sha256":fork.sha256,
                "workspace_merged":false,"tools_replayed":false}),
            );
        }
        let (review_index, peer_text) = received(&main.records, review).ok_or_else(|| {
            invalid("receive the completed A2A review on the original session first")
        })?;
        let work = &fork.records[lineage.context_messages + 3..];
        let original = &main.records[lineage.parent_record..];
        let parent_result = last_answer(&main.records[review_index + 1..], "original session")?;
        let fork_result = last_answer(work, "working fork")?;
        let (overlapping_paths, untracked_effects) =
            overlap(original, work, self.grants.workspace.as_deref());
        let needs_ack = !overlapping_paths.is_empty() || untracked_effects;
        let pin = review.join_digest(
            (parent, &main.sha256),
            (child, &fork.sha256),
            fork_result,
            &overlapping_paths,
            untracked_effects,
        )?;
        let mut report = json!({"kind":"parallel_review_join","session_id":parent,"fork_session_id":child,
            "peer":review.peer,"task_id":review.task_id,"attempt_id":review.attempt_id,
            "untrusted_peer_text":peer_text,"parent_result":parent_result,"fork_result":fork_result,
            "overlapping_paths":overlapping_paths,"untracked_effects":untracked_effects,
            "requires_overlap_ack":needs_ack,"join_sha256":pin,"applied":false,
            "workspace_merged":false,"tools_replayed":false});
        if let Some(expected) = apply {
            if expected != pin {
                return Err(invalid(
                    "session changed or wrong digest, preview this join again",
                ));
            }
            if needs_ack && !accept_overlap {
                return Err(invalid("review possible overlapping edits, then use --accept-overlap to attach text only"));
            }
            store.append_review(
                &main,
                &lock,
                ReviewEvent::Joined {
                    review: review.clone(),
                    fork_session_id: child.to_owned(),
                    fork_sha256: fork.sha256.clone(),
                    join_sha256: pin,
                    fork_result: fork_result.to_owned(),
                    overlapping_paths,
                    untracked_effects,
                },
            )?;
            report["applied"] = Value::Bool(true);
        }
        Ok(report)
    }
}

fn last_answer<'a>(records: &'a [Record], branch: &str) -> Result<&'a str, HarnessError> {
    let missing = || {
        invalid("finish a normal turn in the working fork and a turn after review in the original session")
    };
    let (run, end, status, reason) = records
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, r)| match r {
            Record::RunFinished {
                run_id,
                status,
                reason,
                ..
            } => Some((run_id, i, status, reason)),
            _ => None,
        })
        .ok_or_else(missing)?;
    if status != "completed" {
        return Err(missing());
    }
    if reason
        .as_deref()
        .is_some_and(|r| r.starts_with("finish_reason=length"))
    {
        return Err(invalid(&format!("the {branch} reached its output limit. Ask for a shorter complete answer before joining")));
    }
    let text = records[..end]
        .iter()
        .rev()
        .find_map(|r| match r {
            Record::AssistantMessage {
                run_id,
                content,
                tool_calls,
                check_id: None,
                ..
            } if run_id == run && tool_calls.is_empty() => content.as_deref(),
            _ => None,
        })
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(missing)?;
    if text.len() > MAX_RESULT_BYTES {
        return Err(invalid(
            "request a final answer under 32 KiB before joining",
        ));
    }
    Ok(text)
}

/// Conservative journal evidence, not a claim about the whole filesystem.
/// Include attempted writes even if their tools later reported an error.
fn writes(records: &[Record], workspace: Option<&str>) -> (BTreeSet<String>, bool) {
    let mut files = BTreeSet::new();
    let mut opaque = false;
    for r in records {
        if matches!(r, Record::GrantsChanged { .. }) {
            // File tools can have operated against a different root.
            opaque = true;
        }
        let Record::ToolAttempt {
            effect,
            name,
            arguments,
            ..
        } = r
        else {
            continue;
        };
        if effect == "read_only" {
            continue;
        }
        let args: Value = serde_json::from_str(arguments).unwrap_or_default();
        let paths: Vec<_> = match name.as_str() {
            "write_file" | "edit_file" => vec![&args["path"]],
            "edit_files" => args["edits"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|v| &v["path"])
                .collect(),
            _ => vec![],
        };
        if paths.is_empty() {
            opaque = true;
        }
        for path in paths {
            if let Some(p) = path.as_str().and_then(|p| relative_write(p, workspace)) {
                files.insert(p);
            } else {
                opaque = true;
            }
        }
    }
    (files, opaque)
}

// Match the workspace tools' lexical rules without resolving anything on disk.
// A file could have been moved or deleted in the meantime.
fn relative_write(raw: &str, workspace: Option<&str>) -> Option<String> {
    use std::path::Component;
    let path = Path::new(raw);
    let relative = if path.is_absolute() {
        path.strip_prefix(workspace?).ok()?
    } else {
        path
    };
    let mut result = PathBuf::new();
    for part in relative.components() {
        match part {
            Component::Normal(name) => result.push(name),
            Component::CurDir => (),
            _ => return None,
        }
    }
    let name = result.to_str()?;
    (!name.is_empty() && name.len() <= 512 && !name.chars().any(char::is_control))
        .then(|| name.to_owned())
}

fn overlap(left: &[Record], right: &[Record], workspace: Option<&str>) -> (Vec<String>, bool) {
    let (a, x) = writes(left, workspace);
    let (b, y) = writes(right, workspace);
    let mut conflicts = a.intersection(&b);
    let paths = conflicts.by_ref().take(64).cloned().collect();
    (paths, x || y || conflicts.next().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attempt(name: &str, arguments: Value) -> Record {
        Record::ToolAttempt {
            run_id: "test".into(),
            attempt_id: "attempt".into(),
            call_id: "call".into(),
            name: name.into(),
            arguments: arguments.to_string(),
            effect: "mutating".into(),
            check_id: None,
        }
    }

    #[test]
    fn compare_batch_paths_and_flag_effects_without_known_destinations() {
        let batch = attempt(
            "edit_files",
            json!({"edits":[
                {"path":"/workspace/docs/./a"},
                {"path":"./docs//b"}
            ]}),
        );
        let other = [
            attempt("edit_file", json!({"path":"docs/a"})),
            attempt("write_file", json!({"path":"/workspace/docs/b"})),
        ];
        let workspace = Some("/workspace");
        let (paths, opaque) = overlap(&[batch], &other, workspace);
        assert_eq!(paths, ["docs/a", "docs/b"]);
        assert!(!opaque);
        for item in [
            attempt("edit_files", json!({"edits":[]})),
            attempt("write_file", json!({"path":"/unrelated/a"})),
            attempt("run_command", json!({})),
        ] {
            assert!(overlap(&[item], &other, workspace).1);
        }
    }
}
