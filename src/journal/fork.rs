//! Read a stable, validated source prefix; publish inherited context atomically.
use super::*;
use crate::config::Limits;
use std::io::Read;

const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;
const MAX_INHERITED_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lineage {
    pub parent_session_id: String,
    /// One-based physical record number, inclusive.
    pub parent_record: usize,
    pub parent_prefix_sha256: String,
    pub context_messages: usize,
    pub checkpoint: Option<compaction::Selection>,
}

/// A completed turn in a single bounded journal snapshot. Keep the record
/// number and reviewed snapshot together through the confirmation step.
#[derive(Clone)]
pub struct TurnPoint {
    pub(crate) parent: String,
    pub(crate) record: usize,
    pub(crate) snapshot: String,
    preview: String,
}

impl TurnPoint {
    pub fn record(&self) -> usize {
        self.record
    }

    pub fn preview(&self) -> &str {
        &self.preview
    }
}

pub(crate) struct Source {
    pub whole: SessionState,
    pub prefix: SessionState,
    pub lineage: Lineage,
    pub messages: Vec<Message>,
    pub review: Option<review::Review>,
}

fn invalid(message: &str) -> HarnessError {
    HarnessError::SessionInvalid(format!("cannot fork: {message}"))
}

fn coherent(messages: &[Message]) -> bool {
    let mut calls = BTreeSet::new();
    for message in messages {
        match message {
            Message::Tool { tool_call_id, .. } => {
                if !calls.remove(tool_call_id.as_str()) {
                    return false;
                }
            }
            _ if !calls.is_empty() => return false,
            Message::Assistant { tool_calls, .. } => {
                for call in tool_calls {
                    if !calls.insert(call.id.as_str()) {
                        return false;
                    }
                }
            }
            Message::System { .. } => return false,
            _ => {}
        }
    }
    calls.is_empty()
}

impl SessionStore {
    pub(crate) fn inspect_fork_parent(&self, parent: &str) -> Result<(), HarnessError> {
        self.read_fork_parent(parent).map(|_| ())
    }

    pub(super) fn read_fork_parent(
        &self,
        parent: &str,
    ) -> Result<(SessionState, Vec<u8>), HarnessError> {
        let path = self.path(parent)?;
        if !crate::private::is_file(&self.home, &path) {
            return Err(HarnessError::SessionNotFound(parent.into()));
        }
        let file = crate::private::open_read(&self.home, &path)?;
        self.check_link(&file, &path)?;
        let mut bytes = Vec::new();
        file.take(MAX_SOURCE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_SOURCE_BYTES {
            return Err(invalid("the source journal exceeds 16 MiB"));
        }
        let state = parse_state(&bytes)?;
        self.check_identity(&state, parent)?;
        Ok((state, bytes))
    }

    pub(super) fn require_finished_parent(whole: &SessionState) -> Result<(), HarnessError> {
        if whole.effects_unknown()
            || whole.open_run.is_some()
            || whole.pending_check.is_some()
            || whole.torn_tail.is_some()
            || whole.unterminated_tail
            || !whole.unattempted.is_empty()
        {
            return Err(invalid(
                "the parent has unfinished or unresolved effects; inspect the original session",
            ));
        }
        Ok(())
    }

    /// Recent completed user turns, newest first. No locks or writes. The
    /// actual fork checks this snapshot again under the parent writer lock.
    pub fn fork_turns(&self, parent: &str) -> Result<Vec<TurnPoint>, HarnessError> {
        if self.writer_live(parent)? {
            return Err(HarnessError::SessionLocked(self.writer_pid(parent)));
        }
        let (whole, bytes) = self.read_fork_parent(parent)?;
        Self::require_finished_parent(&whole)?;
        let snapshot = crate::instructions::sha256_hex(&bytes);
        let mut turns = std::collections::VecDeque::new();
        let mut prompt = None;
        let mut offset = 0;
        for (i, raw) in bytes.split_inclusive(|b| *b == b'\n').enumerate() {
            let line =
                decode_line(raw, offset)?.ok_or_else(|| invalid("the source is incomplete"))?;
            offset += raw.len();
            match line.record {
                Record::UserMessage {
                    run_id, content, ..
                } => prompt = Some((run_id, content)),
                Record::RunFinished { run_id, status, .. } => {
                    if let Some((_, mut preview)) = prompt
                        .take()
                        .filter(|(id, _)| id == &run_id && status == "completed")
                    {
                        if preview.len() > 200 {
                            preview.truncate(preview.floor_char_boundary(200));
                            preview.push('…');
                        }
                        turns.push_front(TurnPoint {
                            parent: parent.into(),
                            record: i + 1,
                            snapshot: snapshot.clone(),
                            preview,
                        });
                        turns.truncate(256);
                    }
                }
                _ => {}
            }
        }
        Ok(turns.into())
    }

    pub(crate) fn fork_source(
        &self,
        parent: &str,
        at: Option<usize>,
        reviewed: Option<&str>,
        _lock: &SessionLock,
    ) -> Result<Source, HarnessError> {
        let (whole, bytes) = self.read_fork_parent(parent)?;
        Self::require_finished_parent(&whole)?;
        if reviewed.is_some_and(|hash| hash != crate::instructions::sha256_hex(&bytes)) {
            return Err(invalid(
                "session changed since review. Open /timeline again",
            ));
        }
        let mut end = 0;
        let mut boundary = 0;
        let mut records = vec![];
        let point = at.unwrap_or(whole.records);
        for raw in bytes.split_inclusive(|b| *b == b'\n') {
            let line = decode_line(raw, end)?.ok_or_else(|| invalid("the source is incomplete"))?;
            end += raw.len();
            records.push(line.record);
            if records.len() == point {
                boundary = end;
            }
        }
        if records.iter().any(|r| {
            matches!(
                r,
                Record::ChildOf { .. } | Record::DelegationEnvelope { .. }
            )
        }) {
            return Err(invalid("delegated sessions cannot be forked"));
        }
        if records
            .iter()
            .any(|r| matches!(r, Record::GoalBound { .. } | Record::GoalTeamBound { .. }))
        {
            return Err(invalid(
                "durable goal sessions cannot be forked; start a new goal instead",
            ));
        }
        compaction::latest(&records)?;
        let Some(last) = point.checked_sub(1).and_then(|i| records.get(i)) else {
            return Err(invalid("record position is outside this session"));
        };
        if !matches!(
            last,
            Record::UserMessage { .. }
                | Record::AssistantMessage { check_id: None, .. }
                | Record::ToolResult { check_id: None, .. }
                | Record::RunFinished { .. }
                | Record::ParallelReview {
                    event: review::Event::Received { .. } | review::Event::Joined { .. }
                }
        ) && !matches!(last, Record::CompactionFinished { result } if result.status == "completed")
        {
            return Err(invalid(
                "choose an admitted conversation boundary or a completed checkpoint",
            ));
        }
        let prefix = parse_state(&bytes[..boundary])?;
        if prefix.effects_unknown()
            || prefix.pending_check.is_some()
            || !prefix.unattempted.is_empty()
        {
            return Err(invalid("the selected record is inside unresolved work"));
        }
        let (messages, checkpoint) = compaction::select(&records[..point], &prefix.messages)?;
        if !coherent(&messages) {
            return Err(invalid(
                "inherited tool calls and results are not a complete conversation",
            ));
        }
        if messages.is_empty()
            || serde_json::to_vec(&messages)
                .map_err(|e| HarnessError::Journal(e.to_string()))?
                .len()
                > MAX_INHERITED_BYTES
        {
            return Err(invalid("fork context is empty or exceeds 4 MiB"));
        }
        let lineage = Lineage {
            parent_session_id: parent.into(),
            parent_record: point,
            parent_prefix_sha256: crate::instructions::sha256_hex(&bytes[..boundary]),
            context_messages: messages.len(),
            checkpoint,
        };
        Ok(Source {
            whole,
            prefix,
            lineage,
            messages,
            review: None,
        })
    }

    pub(crate) fn publish_fork(
        &self,
        child: &str,
        identity: &SessionIdentity,
        source: Source,
        limits: &Limits,
    ) -> Result<Lineage, HarnessError> {
        let parent = &source.lineage.parent_session_id;
        let mut distinct = BTreeSet::new();
        let mut image_bytes = 0usize;
        for message in &source.messages {
            if let Message::UserImages { images, .. } = message {
                for image in images {
                    if distinct.insert(&image.sha256) {
                        image_bytes = image_bytes.saturating_add(image.bytes);
                    }
                }
            }
        }
        if image_bytes > MAX_SOURCE_BYTES {
            return Err(invalid("inherited images exceed 16 MiB"));
        }
        self.verify_images(parent, &source.messages, limits)?;
        let mut copied = BTreeSet::new();
        for message in &source.messages {
            let Message::UserImages { images, .. } = message else {
                continue;
            };
            for image in images {
                if copied.insert(image.sha256.clone()) {
                    let (_, bytes) = self.read_stored_image(parent, image)?;
                    let mut stored = image.clone();
                    stored.data = Some(std::sync::Arc::new(bytes));
                    self.put_image(child, &stored)?;
                }
            }
        }
        let lineage = source.lineage;
        let mut initial = vec![Record::SessionForked {
            lineage: lineage.clone(),
        }];
        initial.extend(
            source
                .messages
                .into_iter()
                .map(|message| Record::ForkContext { message }),
        );
        if let Some(review) = source.review {
            initial.push(Record::ParallelReview {
                event: review::Event::Forked { review },
            });
        }
        self.create_with_records(
            child,
            identity,
            &initial,
            source.whole.acp_cwd.as_deref(),
            source.whole.local_project.as_deref(),
        )?;
        Ok(lineage)
    }
}
