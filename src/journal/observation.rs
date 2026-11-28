//! Metadata-only view of selected recorded lifecycle events. Not replay authority.
use super::{is_harness_id, Line, Record, SessionStore};
use crate::error::HarnessError;
use serde::Serialize;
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
}

#[derive(Serialize)]
struct Observation {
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

fn project(line: Line, record_offset: u64) -> Option<Observation> {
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
        };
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
            if let Some(event) = project(line, at).filter(|e| {
                kind.is_none_or(|k| k == e.kind)
                    && run_id.is_none_or(|id| e.run_id.as_deref() == Some(id))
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
        Ok(page)
    }
}
