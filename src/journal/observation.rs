//! Metadata-only view of selected recorded lifecycle events. Not replay authority.
use super::{is_harness_id, Line, Record, SessionStore};
use crate::error::HarnessError;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;

const PAGE_BYTES: u64 = 8 * 1024 * 1024;
const HEADER_BYTES: u64 = 1024 * 1024;
pub const MAX_EVENTS: u32 = 100;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    ToolResult,
    RunFinished,
    ApprovalRequested,
    ApprovalDecision,
}

#[derive(Serialize)]
pub struct Page {
    version: u8,
    agent_id: String,
    session_id: String,
    journal_bytes_at_open: u64,
    next_offset: u64,
    stop: &'static str,
    events: Vec<Observation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<Cursor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    approval_writer_sample: Option<ApprovalWriterSample>,
}

/// Advisory session lock observation, not ownership or evidence of a live prompt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalWriterSample {
    Present,
    Absent,
    Unknown,
}

impl Page {
    pub fn events(&self) -> &[Observation] {
        &self.events
    }

    pub fn stop(&self) -> &'static str {
        self.stop
    }

    pub fn approval_writer_sample(&self) -> Option<ApprovalWriterSample> {
        self.approval_writer_sample
    }

    pub fn into_cursor(self) -> Option<Cursor> {
        self.next_cursor
    }
}

/// Optional exact-run cursor. This is a resume position, not authentication.
#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
    version: u8,
    agent_id: String,
    session_id: String,
    run_id: String,
    journal_tag: String,
    offset: u64,
    anchor_offset: u64,
    anchor_hash: String,
    #[serde(default, skip_serializing_if = "not_enabled")]
    include_approvals: bool,
}

fn not_enabled(value: &bool) -> bool {
    !value
}

#[derive(Clone, Copy)]
struct Reconnect<'a> {
    cursor: Option<&'a Cursor>,
    include_approvals: bool,
}

impl Cursor {
    pub fn parse(raw: &str) -> Result<Self, HarnessError> {
        if raw.len() > 1024 {
            return Err(invalid_cursor());
        }
        serde_json::from_str(raw).map_err(|_| invalid_cursor())
    }
}

fn invalid_cursor() -> HarnessError {
    HarnessError::SessionInvalid(
        "observation cursor is invalid, belongs to another target, or has expired".into(),
    )
}

#[derive(Serialize)]
pub struct Observation {
    kind: Kind,
    record_offset: u64,
    ts_ms: u128,
    run_id: Option<String>,
    recorded_status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checker: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effect: Option<&'static str>,
}

impl Observation {
    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn recorded_status(&self) -> &'static str {
        self.recorded_status
    }

    pub fn attempt_id(&self) -> Option<&str> {
        self.attempt_id.as_deref()
    }

    pub fn truncated(&self) -> bool {
        self.truncated == Some(true)
    }

    pub fn effect(&self) -> Option<&'static str> {
        self.effect
    }

    pub fn timestamp_ms(&self) -> u128 {
        self.ts_ms
    }
}

fn decode(raw: &[u8], offset: u64) -> Result<Line, HarnessError> {
    // Parser details can quote arbitrary journal fields; do not export them.
    serde_json::from_slice(raw).map_err(|_| HarnessError::JournalCorrupt {
        offset: usize::try_from(offset).unwrap_or(usize::MAX),
        detail: "invalid complete observation record".into(),
    })
}

fn harness_id(value: String) -> Option<String> {
    is_harness_id(&value).then_some(value)
}

fn project(line: Line, record_offset: u64, include_approvals: bool) -> Option<Observation> {
    let ts_ms = line.ts_ms;
    match line.record {
        Record::ToolResult {
            run_id,
            attempt_id,
            status,
            check_id,
            truncated,
            ..
        } => Some(Observation {
            kind: Kind::ToolResult,
            record_offset,
            ts_ms,
            run_id: harness_id(run_id),
            attempt_id: harness_id(attempt_id),
            checker: Some(check_id.is_some()),
            truncated: Some(truncated),
            effect: None,
            recorded_status: match status.as_str() {
                "ok" => "ok",
                "error" => "error",
                "denied" => "denied",
                "cancelled" => "cancelled",
                "not_executed" => "not_executed",
                "uncertain" => "uncertain",
                _ => "other",
            },
        }),
        Record::RunFinished { run_id, status, .. } => Some(Observation {
            kind: Kind::RunFinished,
            record_offset,
            ts_ms,
            run_id: harness_id(run_id),
            attempt_id: None,
            checker: None,
            truncated: None,
            effect: None,
            recorded_status: match status.as_str() {
                "completed" => "completed",
                "failed" => "failed",
                "cancelled" => "cancelled",
                "timed_out" => "timed_out",
                "limit_exceeded" => "limit_exceeded",
                "uncertain" => "uncertain",
                "blocked" => "blocked",
                _ => "other",
            },
        }),
        Record::ApprovalRequested {
            run_id,
            attempt_id,
            effect,
            check_id,
        } if include_approvals => Some(Observation {
            kind: Kind::ApprovalRequested,
            record_offset,
            ts_ms,
            run_id: harness_id(run_id),
            attempt_id: harness_id(attempt_id),
            checker: Some(check_id.is_some()),
            truncated: None,
            recorded_status: "requested",
            effect: Some(match effect.as_str() {
                "read_only" => "read_only",
                "mutating" => "mutating",
                _ => "unknown",
            }),
        }),
        Record::ApprovalDecision {
            run_id,
            attempt_id,
            decision,
            check_id,
            ..
        } if include_approvals => Some(Observation {
            kind: Kind::ApprovalDecision,
            record_offset,
            ts_ms,
            run_id: harness_id(run_id),
            attempt_id: harness_id(attempt_id),
            checker: Some(check_id.is_some()),
            truncated: None,
            recorded_status: match decision.as_str() {
                "allow" => "allowed",
                "deny" => "denied",
                "cancelled" => "cancelled",
                _ => "other",
            },
            effect: None,
        }),
        _ => None,
    }
}

impl SessionStore {
    /// Observe a bounded window of complete records from this journal only.
    /// No journal writes, lock creation, tool or provider activity. A page does
    /// not validate history outside its window or prove an effect succeeded.
    pub fn observe(
        &self,
        session: &str,
        from: u64,
        limit: u32,
        kind: Option<Kind>,
    ) -> Result<Page, HarnessError> {
        self.observe_filtered(session, from, limit, kind, None)
    }

    /// Narrow the observation to an exact canonical run ID in the same
    /// session. Nonmatching records still advance the scan cursor.
    pub fn observe_filtered(
        &self,
        session: &str,
        from: u64,
        limit: u32,
        kind: Option<Kind>,
        run_id: Option<&str>,
    ) -> Result<Page, HarnessError> {
        self.observe_inner(session, from, limit, kind, run_id, None)
    }

    /// Continue observation for one exact run without accepting a raw offset.
    /// Reopening the page is read-only and never drives a run or approval.
    pub fn observe_reconnectable(
        &self,
        session: &str,
        run_id: &str,
        limit: u32,
        cursor: Option<&Cursor>,
    ) -> Result<Page, HarnessError> {
        self.observe_reconnectable_mode(session, run_id, limit, cursor, false)
    }

    /// Include recorded approval requests and decisions, without granting or
    /// contacting an approver. An outstanding request is historical evidence.
    pub fn observe_reconnectable_with_approvals(
        &self,
        session: &str,
        run_id: &str,
        limit: u32,
        cursor: Option<&Cursor>,
    ) -> Result<Page, HarnessError> {
        self.observe_reconnectable_mode(session, run_id, limit, cursor, true)
    }

    fn observe_reconnectable_mode(
        &self,
        session: &str,
        run_id: &str,
        limit: u32,
        cursor: Option<&Cursor>,
        include_approvals: bool,
    ) -> Result<Page, HarnessError> {
        if let Some(c) = cursor {
            if c.version != 1
                || c.include_approvals != include_approvals
                || c.session_id != session
                || c.run_id != run_id
                || c.agent_id != self.agent_id
                || c.anchor_offset >= c.offset
                || c.offset - c.anchor_offset > PAGE_BYTES
            {
                return Err(invalid_cursor());
            }
        }
        self.observe_inner(
            session,
            cursor.map_or(0, |c| c.offset),
            limit,
            None,
            Some(run_id),
            Some(Reconnect {
                cursor,
                include_approvals,
            }),
        )
    }

    fn observe_inner(
        &self,
        session: &str,
        from: u64,
        limit: u32,
        kind: Option<Kind>,
        run_id: Option<&str>,
        reconnect: Option<Reconnect<'_>>,
    ) -> Result<Page, HarnessError> {
        if run_id.is_some_and(|id| !is_harness_id(id)) {
            return Err(HarnessError::Config(
                "observation run ID must be a canonical UUIDv4".into(),
            ));
        }
        if !(1..=MAX_EVENTS).contains(&limit) {
            return Err(HarnessError::Config(format!(
                "observation limit must be 1..={MAX_EVENTS}"
            )));
        }
        let path = self.path(session)?;
        let open = || {
            crate::private::open_read(&self.home, &path).map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    HarnessError::SessionNotFound(session.into())
                } else {
                    HarnessError::from(e)
                }
            })
        };
        let mut file = open()?;
        let meta = file.metadata()?;
        crate::config::require_single_link(&meta, "observation journal")
            .map_err(HarnessError::Config)?;
        let size = meta.len();
        let mut header = Vec::new();
        let header_end = BufReader::new((&mut file).take(size.min(HEADER_BYTES)))
            .read_until(b'\n', &mut header)? as u64;
        if !header.ends_with(b"\n") {
            return Err(HarnessError::SessionInvalid(
                "missing complete observation header within 1 MiB".into(),
            ));
        }
        match decode(&header, 0)?.record {
            Record::SessionStarted {
                agent_id,
                session_id,
                ..
            } => {
                if agent_id != self.agent_id {
                    return Err(HarnessError::SessionAgentMismatch);
                }
                if session_id != session {
                    return Err(HarnessError::SessionInvalid(
                        "observation header session mismatch".into(),
                    ));
                }
            }
            _ => {
                return Err(HarnessError::SessionInvalid(
                    "invalid observation header".into(),
                ))
            }
        }
        let tag = reconnect.map(|_| {
            let mut identity = format!("{}:{}:", meta.dev(), meta.ino()).into_bytes();
            identity.extend_from_slice(&header);
            crate::instructions::sha256_hex(&identity)
        });
        let mut anchor = (0u64, crate::instructions::sha256_hex(&header));
        if let Some(Reconnect {
            cursor: Some(c), ..
        }) = reconnect
        {
            if tag.as_ref() != Some(&c.journal_tag) || c.offset > size {
                return Err(invalid_cursor());
            }
            file.seek(SeekFrom::Start(c.anchor_offset))?;
            let mut raw = Vec::new();
            (&mut file)
                .take(c.offset - c.anchor_offset)
                .read_to_end(&mut raw)?;
            if !raw.ends_with(b"\n")
                || raw[..raw.len() - 1].contains(&b'\n')
                || crate::instructions::sha256_hex(&raw) != c.anchor_hash
            {
                return Err(invalid_cursor());
            }
            anchor = (c.anchor_offset, c.anchor_hash.clone());
        }
        let start = if from == 0 { header_end } else { from };
        let bad_offset = || {
            HarnessError::SessionInvalid(
                "observation offset must be 0 or a record boundary in this journal".into(),
            )
        };
        if start < header_end || start > size {
            return Err(bad_offset());
        }
        file.seek(SeekFrom::Start(start - 1))?;
        let mut prev = [0];
        file.read_exact(&mut prev)?;
        if prev[0] != b'\n' {
            return Err(bad_offset());
        }

        let read_len = (size - start).min(PAGE_BYTES);
        let mut bytes = Vec::new();
        (&mut file).take(read_len).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != read_len {
            return Err(HarnessError::Journal(
                "journal shortened during observation".into(),
            ));
        }
        let mut page = Page {
            version: 1,
            agent_id: self.agent_id.clone(),
            session_id: session.into(),
            journal_bytes_at_open: size,
            next_offset: start,
            stop: "end",
            events: Vec::new(),
            next_cursor: None,
            approval_writer_sample: None,
        };
        let include_approvals = reconnect.is_some_and(|r| r.include_approvals);
        for raw in bytes.split_inclusive(|&b| b == b'\n') {
            if !raw.ends_with(b"\n") {
                page.stop = if start + read_len == size {
                    "pending_tail"
                } else {
                    "scan_budget"
                };
                if page.next_offset == start && read_len == PAGE_BYTES {
                    return Err(HarnessError::Journal("next observation record exceeds the 8 MiB window or lacks a newline at its boundary".into()));
                }
                break;
            }
            let at = page.next_offset;
            let line = decode(raw, at)?;
            if matches!(&line.record, Record::SessionStarted { .. }) {
                return Err(HarnessError::SessionInvalid(
                    "duplicate observation header".into(),
                ));
            }
            page.next_offset += raw.len() as u64;
            if reconnect.is_some() {
                // Hash only the last complete record represented by the cursor.
                // Overwriting this after the loop avoids hashing every record.
                anchor.0 = at;
            }
            if let Some(event) = project(line, at, include_approvals).filter(|e| {
                kind.is_none_or(|k| k == e.kind)
                    && run_id.is_none_or(|id| e.run_id.as_deref() == Some(id))
                    && (!matches!(e.kind, Kind::ApprovalRequested | Kind::ApprovalDecision)
                        || e.attempt_id.is_some())
            }) {
                page.events.push(event);
                if page.events.len() == limit as usize && page.next_offset < size {
                    page.stop = "limit";
                    break;
                }
            }
        }
        if page.stop == "end" && page.next_offset < size {
            page.stop = "scan_budget";
        }
        // A normal writer may append. Refuse a detached or shortened journal
        // rather than returning a cursor that points into a different file.
        let named = open()?.metadata()?;
        crate::config::require_single_link(&named, "observation journal")
            .map_err(HarnessError::Config)?;
        if (meta.dev(), meta.ino()) != (named.dev(), named.ino()) || named.len() < size {
            return Err(HarnessError::Journal(
                "journal changed during observation".into(),
            ));
        }
        if let (Some(tag), Some(run)) = (tag, run_id) {
            if page.next_offset > start {
                let relative = (anchor.0 - start) as usize;
                anchor.1 = crate::instructions::sha256_hex(
                    &bytes[relative..(page.next_offset - start) as usize],
                );
            }
            page.next_cursor = Some(Cursor {
                version: 1,
                agent_id: self.agent_id.clone(),
                session_id: session.into(),
                run_id: run.into(),
                journal_tag: tag,
                offset: page.next_offset,
                anchor_offset: anchor.0,
                anchor_hash: anchor.1,
                include_approvals,
            });
        }
        if include_approvals {
            page.approval_writer_sample = Some(match self.writer_live(session) {
                Ok(true) => ApprovalWriterSample::Present,
                Ok(false) => ApprovalWriterSample::Absent,
                Err(_) => ApprovalWriterSample::Unknown,
            });
        }
        Ok(page)
    }
}
