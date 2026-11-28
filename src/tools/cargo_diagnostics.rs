//! Project saved Cargo compiler messages to workspace-relative primary locations.

use super::{fs::open_regular_beneath, ToolError, ToolOutput, Workspace};
use serde::Serialize;
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use tokio_util::sync::CancellationToken;

const MAX_INPUT: usize = 256 * 1024;
const MIN_OUTPUT: usize = 128;
const MAX_CANDIDATES: usize = 64;
const MAX_LOCATIONS: usize = 16;

#[derive(PartialEq, Eq, Serialize)]
struct Location {
    path: String,
    line: u32,
    column: u32,
}

// Path::components drops trailing separators and dot components. Check the
// original spelling before turning a directory reference into a file lookup.
pub(super) fn has_file_name(path: &str) -> bool {
    !matches!(path.rsplit('/').next(), Some("" | "." | ".."))
}

fn location(ws: &Workspace, span: &Value) -> Option<Location> {
    let path = span["file_name"].as_str()?;
    let line = coordinate(&span["line_start"])?;
    let column = coordinate(&span["column_start"])?;
    let file = Path::new(path);
    if path.len() > 512
        || !has_file_name(path)
        || path
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\\' | ':'))
        || file.extension().is_none_or(|ext| ext != "rs")
    {
        return None;
    }
    let mut normalized = PathBuf::new();
    for part in file.components() {
        match part {
            Component::Normal(name) => normalized.push(name),
            Component::CurDir => {}
            _ => return None,
        }
    }
    // Verify the source is a confined regular file. No source bytes are read.
    open_regular_beneath(ws.base(), &normalized).ok()?;
    Some(Location {
        path: normalized.into_os_string().into_string().ok()?,
        line,
        column,
    })
}

fn coordinate(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok().filter(|&n| n > 0)
}

pub(super) fn read(
    ws: &Workspace,
    path: &Path,
    max_output: usize,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    read_inner(
        ws,
        path,
        max_output,
        cancel,
        #[cfg(test)]
        |_| {},
    )
}

fn read_inner(
    ws: &Workspace,
    path: &Path,
    max_output: usize,
    cancel: &CancellationToken,
    #[cfg(test)] mut on_accept: impl FnMut(&[Location]),
) -> Result<ToolOutput, ToolError> {
    if max_output < MIN_OUTPUT {
        return Err(ToolError::Failed(format!(
            "cargo_diagnostics requires tool_output_max_bytes of at least {MIN_OUTPUT}"
        )));
    }
    let max_input = max_output.min(MAX_INPUT);
    let mut file = open_regular_beneath(ws.base(), path)?.take(max_input as u64 + 1);
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        check_cancel(cancel)?;
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(ToolError::Failed(e.to_string())),
        }
    }
    let mut stop = None;
    if bytes.len() > max_input {
        let end = bytes[..max_input].iter().rposition(|&b| b == b'\n');
        bytes.truncate(end.map_or(0, |i| i + 1));
        stop = Some("input_limit");
    }
    let mut malformed_records = 0;
    let mut skipped_spans = 0;
    let mut candidates = 0;
    let mut locations = Vec::new();
    'records: for line in bytes.split(|&b| b == b'\n') {
        check_cancel(cancel)?;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            malformed_records += 1;
            continue;
        };
        match row["reason"].as_str() {
            Some("compiler-message") => {}
            Some(_) => continue,
            None => {
                malformed_records += 1;
                continue;
            }
        }
        let Some(spans) = row["message"]["spans"].as_array() else {
            malformed_records += 1;
            continue;
        };
        for span in spans {
            check_cancel(cancel)?;
            match span["is_primary"].as_bool() {
                Some(false) => continue,
                Some(true) => {}
                None => {
                    skipped_spans += 1;
                    continue;
                }
            }
            if candidates == MAX_CANDIDATES {
                stop = Some("candidate_limit");
                break 'records;
            }
            candidates += 1;
            let Some(hit) = location(ws, span) else {
                skipped_spans += 1;
                continue;
            };
            if locations.contains(&hit) {
                continue;
            }
            if locations.len() == MAX_LOCATIONS {
                stop = Some("location_limit");
                break 'records;
            }
            locations.push(hit);
            #[cfg(test)]
            on_accept(&locations);
        }
    }
    loop {
        let text = json!({
            "locations": locations,
            "malformed_records": malformed_records,
            "skipped_spans": skipped_spans,
            "incomplete": stop.is_some() || malformed_records != 0 || skipped_spans != 0,
            "stop": stop,
        })
        .to_string();
        if text.len() <= max_output {
            check_cancel(cancel)?;
            return Ok(ToolOutput { text });
        }
        if locations.pop().is_none() {
            return Err(ToolError::Failed(
                "Cargo diagnostic receipt exceeds output limit".into(),
            ));
        }
        stop = Some("output_limit");
    }
}

fn check_cancel(cancel: &CancellationToken) -> Result<(), ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::Failed("Cargo diagnostic read cancelled".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: usize = 1024;
    const LOG: &str = "cargo.jsonl";

    fn cancel_after_first_location(span_count: u32) {
        let directory = tempfile::tempdir().unwrap();
        let ws = Workspace::new(directory.path(), LIMIT, LIMIT).unwrap();
        std::fs::write(
            directory.path().join("lib.rs"),
            "fn first() {}\nfn second() {}\n",
        )
        .unwrap();
        let spans: Vec<_> = (1..=span_count)
            .map(|line| json!({"file_name":"./lib.rs","line_start":line,"column_start":1,"is_primary":true}))
            .collect();
        let record = json!({"reason":"compiler-message","message":{"spans":spans}});
        // One record with no trailing LF gives no additional line checkpoint
        // after its last span.
        std::fs::write(directory.path().join(LOG), record.to_string()).unwrap();
        let normal = read(&ws, Path::new(LOG), LIMIT, &CancellationToken::new()).unwrap();
        let report: Value = serde_json::from_str(&normal.text).unwrap();
        let locations: Vec<_> = (1..=span_count)
            .map(|line| json!({"path":"lib.rs","line":line,"column":1}))
            .collect();
        assert_eq!(report["locations"], json!(locations));
        assert_eq!(report["incomplete"], false);

        let cancel = CancellationToken::new();
        let mut accepted_count = 0;
        let result = read_inner(&ws, Path::new(LOG), LIMIT, &cancel, |accepted| {
            accepted_count = accepted.len();
            assert_eq!(
                accepted_count, 1,
                "accepted another span after cancellation"
            );
            assert_eq!(accepted[0].path, "lib.rs");
            assert_eq!((accepted[0].line, accepted[0].column), (1, 1));
            assert!(!cancel.is_cancelled());
            cancel.cancel();
        });
        assert_eq!(accepted_count, 1, "the first span was never accepted");
        assert!(cancel.is_cancelled());
        match result {
            Err(ToolError::Failed(message)) => {
                assert_eq!(message, "Cargo diagnostic read cancelled")
            }
            Err(other) => panic!("unexpected failure: {other:?}"),
            Ok(output) => panic!("cancelled read returned JSON: {}", output.text),
        }
    }

    #[test]
    fn cancellation_between_accepted_spans_returns_no_json() {
        cancel_after_first_location(2);
    }

    #[test]
    fn cancellation_after_last_span_returns_no_json() {
        cancel_after_first_location(1);
    }
}
