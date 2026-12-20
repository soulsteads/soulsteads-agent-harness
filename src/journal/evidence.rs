//! Read-only, bounded, frozen current-session evidence. No index or journal writes.
use super::{Line, Record, SessionStore};
use crate::{error::HarnessError, instructions::sha256_hex};
use serde::{Deserialize, Serialize};
use std::io::Read;

pub const MAX_SCAN_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_RECORDS: usize = 10_000;
pub const MAX_RECORD_BYTES: usize = 1024 * 1024;

const USER_MESSAGE: &str = "user_message";
const ASSISTANT_MESSAGE: &str = "assistant_message";
const TOOL_RESULT: &str = "tool_result";
pub(crate) const SOURCE_KINDS: [&str; 3] = [USER_MESSAGE, ASSISTANT_MESSAGE, TOOL_RESULT];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRef {
    pub agent_id: String,
    pub session_id: String,
    /// Zero-based byte offset of the original JSONL record.
    pub record_offset: usize,
    /// SHA256 of the original record bytes, excluding the newline.
    pub record_sha256: String,
    pub kind: String,
    /// Only the original decoded UTF-8 `content` field is exposed.
    pub field: String,
}

#[derive(Clone, Serialize)]
pub struct Coverage {
    pub agent_id: String,
    pub session_id: String,
    pub journal_bytes_at_freeze: u64,
    pub scanned_bytes: usize,
    pub covered_end: usize,
    pub covered_records: usize,
    pub admitted_records: usize,
    pub excluded_records: usize,
    pub oversized_records: usize,
    pub omitted_tail_bytes: u64,
    pub prefix_sha256: String,
    pub scan_byte_limit: usize,
    pub scan_record_limit: usize,
    pub record_byte_limit: usize,
}

pub struct EvidenceRecord {
    pub source: SourceRef,
    // Snapshot metadata for narrowing search. Source references keep their shape.
    pub(crate) run_id: String,
    pub content: String,
    pub image_attachments: Vec<String>,
    pub original_truncated: bool,
    pub status: Option<String>,
}

pub struct EvidenceSnapshot {
    pub coverage: Coverage,
    pub records: Vec<EvidenceRecord>,
}

impl SessionStore {
    /// Reads only a bounded prefix through the existing private-state boundary.
    /// A final line without a newline is never evidence, even if it parses.
    /// Engine callers hold the session lock; diagnostic callers get a bounded
    /// observation only. Nothing here repairs tails or reconciles effects.
    pub fn freeze_evidence(&self, session_id: &str) -> Result<EvidenceSnapshot, HarnessError> {
        let mut records = Vec::new();
        let coverage = self.visit_evidence_prefix(session_id, |record, _, offset, raw| {
            Ok({
                let admitted = match record {
                    Record::UserMessage {
                        run_id,
                        content,
                        images,
                        ..
                    } => Some((
                        USER_MESSAGE,
                        run_id,
                        content,
                        false,
                        None,
                        images
                            .iter()
                            .take(crate::image::MAX_MAX_IMAGES)
                            .map(crate::image::ImageRef::placeholder)
                            .collect(),
                    )),
                    Record::AssistantMessage {
                        run_id,
                        content: Some(content),
                        check_id: None,
                        ..
                    } => Some((ASSISTANT_MESSAGE, run_id, content, false, None, vec![])),
                    Record::ToolResult {
                        run_id,
                        content,
                        truncated,
                        status,
                        check_id: None,
                        ..
                    } => {
                        // Status is metadata, never arbitrary unbounded historical prose.
                        let status = match status.as_str() {
                            "ok" | "error" | "denied" | "uncertain" | "not_executed" => status,
                            _ => "other".into(),
                        };
                        Some((
                            TOOL_RESULT,
                            run_id,
                            content,
                            truncated,
                            Some(status),
                            vec![],
                        ))
                    }
                    _ => None,
                };
                if let Some((
                    kind,
                    run_id,
                    content,
                    original_truncated,
                    status,
                    image_attachments,
                )) = admitted
                {
                    records.push(EvidenceRecord {
                        source: SourceRef {
                            agent_id: self.agent_id.clone(),
                            session_id: session_id.into(),
                            record_offset: offset,
                            record_sha256: sha256_hex(raw),
                            kind: kind.into(),
                            field: "content".into(),
                        },
                        run_id,
                        content,
                        image_attachments,
                        original_truncated,
                        status,
                    });
                    true
                } else {
                    false
                }
            })
        })?;
        Ok(EvidenceSnapshot { coverage, records })
    }

    /// Visit complete records in one bounded read for trusted local projections.
    /// The caller must account for oversized or incomplete records when joining.
    pub(crate) fn visit_evidence_prefix(
        &self,
        session_id: &str,
        mut visit: impl FnMut(Record, u128, usize, &[u8]) -> Result<bool, HarnessError>,
    ) -> Result<Coverage, HarnessError> {
        let path = self.path(session_id)?;
        let file = crate::private::open_read(&self.home, &path)?;
        self.check_link(&file, &path)?;
        let size = file.metadata()?.len();
        let mut bytes = Vec::new();
        file.take(size.min(MAX_SCAN_BYTES as u64))
            .read_to_end(&mut bytes)?;
        let mut coverage = Coverage {
            agent_id: self.agent_id.clone(),
            session_id: session_id.into(),
            journal_bytes_at_freeze: size,
            scanned_bytes: bytes.len(),
            covered_end: 0,
            covered_records: 0,
            admitted_records: 0,
            excluded_records: 0,
            oversized_records: 0,
            omitted_tail_bytes: size,
            prefix_sha256: String::new(),
            scan_byte_limit: MAX_SCAN_BYTES,
            scan_record_limit: MAX_RECORDS,
            record_byte_limit: MAX_RECORD_BYTES,
        };
        let mut offset = 0;
        while coverage.covered_records < MAX_RECORDS && offset < bytes.len() {
            let Some(n) = bytes[offset..].iter().position(|b| *b == b'\n') else {
                break;
            };
            let raw = &bytes[offset..offset + n];
            if n > MAX_RECORD_BYTES {
                if offset == 0 {
                    return Err(HarnessError::Journal(
                        "evidence header exceeds record bound".into(),
                    ));
                }
                coverage.oversized_records += 1;
            } else {
                let line: Line =
                    serde_json::from_slice(raw).map_err(|_| HarnessError::JournalCorrupt {
                        offset,
                        detail: "malformed complete record in evidence snapshot".into(),
                    })?;
                if offset == 0 {
                    match &line.record {
                        Record::SessionStarted {
                            agent_id,
                            session_id: sid,
                            ..
                        } if agent_id == &self.agent_id && sid == session_id => {}
                        _ => {
                            return Err(HarnessError::SessionInvalid(
                                "evidence header identity mismatch".into(),
                            ))
                        }
                    }
                } else if matches!(&line.record, Record::SessionStarted { .. }) {
                    return Err(HarnessError::SessionInvalid(
                        "duplicate evidence session header".into(),
                    ));
                }
                if visit(line.record, line.ts_ms, offset, raw)? {
                    coverage.admitted_records += 1;
                } else {
                    coverage.excluded_records += 1;
                }
            }
            offset += n + 1;
            coverage.covered_records += 1;
        }
        if coverage.covered_records == 0 {
            return Err(HarnessError::Journal(
                "no complete evidence header available".into(),
            ));
        }
        coverage.covered_end = offset;
        coverage.omitted_tail_bytes = size.saturating_sub(offset as u64);
        coverage.prefix_sha256 = sha256_hex(&bytes[..offset]);
        Ok(coverage)
    }
}
