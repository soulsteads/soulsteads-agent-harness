//! Read-only, bounded, frozen current-session evidence. No index or journal writes.
use super::{Line, Record, SessionStore};
use crate::{error::HarnessError, instructions::sha256_hex};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    os::unix::fs::FileExt,
};

pub const MAX_SCAN_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_RECORDS: usize = 10_000;
pub const MAX_RECORD_BYTES: usize = 1024 * 1024;
pub const MAX_RECENT_BYTES: usize = 1024 * 1024;
pub const MAX_RECENT_RECORDS: usize = 1000;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_page_start: Option<usize>,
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
    /// Additional non-overlapping suffix for session evidence, not receipt projections.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent: Option<RecentCoverage>,
}

#[derive(Clone, Serialize)]
pub struct RecentCoverage {
    pub start: usize,
    pub end: usize,
    pub scanned_bytes: usize,
    pub records: usize,
    pub admitted_records: usize,
    pub excluded_records: usize,
    pub oversized_records: usize,
}

impl Coverage {
    pub fn has_unsearched_evidence(&self) -> bool {
        let bytes_in_recent = self.recent.as_ref().map_or(0, |r| r.end - r.start);
        self.omitted_tail_bytes > bytes_in_recent as u64
            || self.oversized_records != 0
            || self
                .recent
                .as_ref()
                .is_some_and(|r| r.oversized_records != 0)
    }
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
    file: File,
}

fn project(
    record: Record,
    offset: usize,
    raw: &[u8],
    agent_id: &str,
    session_id: &str,
    gap_page_start: Option<usize>,
) -> Option<EvidenceRecord> {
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

    let (kind, run_id, content, original_truncated, status, image_attachments) = admitted?;
    Some(EvidenceRecord {
        source: SourceRef {
            agent_id: agent_id.into(),
            session_id: session_id.into(),
            record_offset: offset,
            record_sha256: sha256_hex(raw),
            kind: kind.into(),
            field: "content".into(),
            gap_page_start,
        },
        run_id,
        content,
        image_attachments,
        original_truncated,
        status,
    })
}

#[derive(Serialize)]
pub(crate) struct GapPage {
    pub start: usize,
    pub end: usize,
    pub scanned_bytes: usize,
    pub next_gap_offset: Option<usize>,
    #[serde(skip)]
    pub records: Vec<EvidenceRecord>,
}

impl EvidenceSnapshot {
    fn gap_end(&self) -> u64 {
        self.coverage
            .recent
            .as_ref()
            .map_or(self.coverage.journal_bytes_at_freeze, |r| r.start as u64)
    }

    pub(crate) fn first_gap_offset(&self) -> Option<usize> {
        let start = self.coverage.covered_end;
        ((start as u64) < self.gap_end()).then_some(start)
    }

    pub(crate) fn gap_page(&self, start: usize) -> Result<GapPage, HarnessError> {
        let end = self.gap_end();
        let start64 = start as u64;
        if start == 0 || start < self.coverage.covered_end || start64 >= end {
            return Err(HarnessError::SessionInvalid(
                "offset is outside the frozen evidence gap".into(),
            ));
        }
        // Use positioned reads: concurrent tool calls cannot race a shared
        // file position. A model never supplies a path, file, or session ID.
        let mut predecessor = [0u8; 1];
        self.file.read_exact_at(&mut predecessor, start64 - 1)?;
        if predecessor != [b'\n'] {
            return Err(HarnessError::SessionInvalid(
                "gap offset is not a record boundary".into(),
            ));
        }
        let mut bytes = vec![0; (end - start64).min((MAX_RECORD_BYTES + 1) as u64) as usize];
        self.file.read_exact_at(&mut bytes, start64)?;
        let mut at = 0;
        let mut records = Vec::new();
        for _ in 0..MAX_RECENT_RECORDS {
            let Some(len) = bytes[at..].iter().position(|&b| b == b'\n') else {
                break;
            };
            let raw = &bytes[at..at + len];
            let offset = start
                .checked_add(at)
                .ok_or_else(|| HarnessError::Journal("evidence offset overflow".into()))?;
            let line: Line =
                serde_json::from_slice(raw).map_err(|_| HarnessError::JournalCorrupt {
                    offset,
                    detail: "malformed complete record in gap evidence snapshot".into(),
                })?;
            if matches!(&line.record, Record::SessionStarted { .. }) {
                return Err(HarnessError::SessionInvalid(
                    "duplicate evidence session header".into(),
                ));
            }
            if let Some(record) = project(
                line.record,
                offset,
                raw,
                &self.coverage.agent_id,
                &self.coverage.session_id,
                Some(start),
            ) {
                records.push(record);
            }
            at += len + 1;
        }
        if at == 0 {
            return Err(HarnessError::SessionInvalid(
                "gap evidence unavailable: next record is incomplete or exceeds the read bound"
                    .into(),
            ));
        }
        let page_end = start
            .checked_add(at)
            .ok_or_else(|| HarnessError::Journal("evidence offset overflow".into()))?;
        Ok(GapPage {
            start,
            end: page_end,
            scanned_bytes: bytes.len(),
            next_gap_offset: ((page_end as u64) < end).then_some(page_end),
            records,
        })
    }
}

impl SessionStore {
    /// Reads bounded, non-overlapping windows through the private-state boundary.
    /// A final line without a newline is never evidence, even if it parses.
    /// Engine callers hold the session lock; diagnostic callers get a bounded
    /// observation only. Nothing here repairs tails or reconciles effects.
    pub fn freeze_evidence(&self, session_id: &str) -> Result<EvidenceSnapshot, HarnessError> {
        let mut records = Vec::new();
        let (coverage, file) =
            self.visit_evidence_windows(session_id, true, |record, _, offset, raw| {
                let Some(row) = project(record, offset, raw, &self.agent_id, session_id, None)
                else {
                    return Ok(false);
                };
                records.push(row);
                Ok(true)
            })?;
        Ok(EvidenceSnapshot {
            coverage,
            records,
            file,
        })
    }

    /// Visit complete records in one bounded read for trusted local projections.
    /// The caller must account for oversized or incomplete records when joining.
    pub(crate) fn visit_evidence_prefix(
        &self,
        session_id: &str,
        visit: impl FnMut(Record, u128, usize, &[u8]) -> Result<bool, HarnessError>,
    ) -> Result<Coverage, HarnessError> {
        self.visit_evidence_windows(session_id, false, visit)
            .map(|(coverage, _)| coverage)
    }

    fn visit_evidence_windows(
        &self,
        session_id: &str,
        include_recent: bool,
        mut visit: impl FnMut(Record, u128, usize, &[u8]) -> Result<bool, HarnessError>,
    ) -> Result<(Coverage, File), HarnessError> {
        let path = self.path(session_id)?;
        let mut file = crate::private::open_read(&self.home, &path)?;
        self.check_link(&file, &path)?;
        let size = file.metadata()?.len();
        let mut bytes = Vec::new();
        (&mut file)
            .take(size.min(MAX_SCAN_BYTES as u64))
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
            recent: None,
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
        // Keep receipt projections prefix-only. Evidence uses the same open
        // descriptor and size captured before the prefix read.
        if include_recent && coverage.omitted_tail_bytes != 0 {
            let start = size
                .saturating_sub(MAX_RECENT_BYTES as u64)
                .max(offset as u64);
            file.seek(SeekFrom::Start(start))?;
            let mut suffix = vec![0; (size - start) as usize];
            file.read_exact(&mut suffix)?;
            coverage.recent = visit_recent(&suffix, start, offset as u64, &mut visit)?;
        }
        Ok((coverage, file))
    }
}

// Exact record boundaries only. If the byte cap cut into a record, discard
// through the first newline. Ignore the final unterminated record as before.
fn visit_recent(
    suffix: &[u8],
    start: u64,
    prefix_end: u64,
    visit: &mut impl FnMut(Record, u128, usize, &[u8]) -> Result<bool, HarnessError>,
) -> Result<Option<RecentCoverage>, HarnessError> {
    let Some(end) = suffix.iter().rposition(|&b| b == b'\n').map(|i| i + 1) else {
        return Ok(None);
    };
    let candidate = if start == prefix_end {
        0
    } else {
        suffix.iter().position(|&b| b == b'\n').unwrap() + 1
    };
    let first = suffix[candidate..end]
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, b)| **b == b'\n')
        .nth(MAX_RECENT_RECORDS)
        .map_or(candidate, |(i, _)| candidate + i + 1);
    if first == end {
        return Ok(None);
    }
    let absolute = usize::try_from(start)
        .ok()
        .filter(|base| base.checked_add(end).is_some())
        .ok_or_else(|| {
            HarnessError::Journal("recent evidence offset exceeds addressable range".into())
        })?;
    let mut recent = RecentCoverage {
        start: absolute + first,
        end: absolute + end,
        scanned_bytes: suffix.len(),
        records: 0,
        admitted_records: 0,
        excluded_records: 0,
        oversized_records: 0,
    };
    let mut offset = first;
    for raw in suffix[first..end - 1].split(|&b| b == b'\n') {
        recent.records += 1;
        if raw.len() > MAX_RECORD_BYTES {
            recent.oversized_records += 1;
        } else {
            let line: Line =
                serde_json::from_slice(raw).map_err(|_| HarnessError::JournalCorrupt {
                    offset: absolute + offset,
                    detail: "malformed complete record in recent evidence snapshot".into(),
                })?;
            if matches!(&line.record, Record::SessionStarted { .. }) {
                return Err(HarnessError::SessionInvalid(
                    "duplicate evidence session header".into(),
                ));
            }
            if visit(line.record, line.ts_ms, absolute + offset, raw)? {
                recent.admitted_records += 1;
            } else {
                recent.excluded_records += 1;
            }
        }
        offset += raw.len() + 1;
    }
    Ok(Some(recent))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_view_skips_a_cut_first_record_and_an_unterminated_last_record() {
        let middle = br#"{"v":1,"ts_ms":0,"kind":"user_message","run_id":"run","content":"kept"}"#;
        let mut bytes = b"discarded record fragment\n".to_vec();
        let local_offset = bytes.len();
        bytes.extend_from_slice(middle);
        bytes.extend_from_slice(b"\nincomplete final record");
        let mut calls = 0;
        let found = visit_recent(&bytes, 300, 100, &mut |record, _, offset, raw| {
            calls += 1;
            assert_eq!(offset, 300 + local_offset);
            assert_eq!(raw, middle);
            assert!(matches!(record, Record::UserMessage { content, .. } if content == "kept"));
            Ok(true)
        })
        .unwrap()
        .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(found.end, 300 + local_offset + middle.len() + 1);
        assert_eq!(found.scanned_bytes, bytes.len());
    }
}
