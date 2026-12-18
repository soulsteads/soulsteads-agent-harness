//! Verified locations from a foreground, explicitly allowed Cargo check.
//! Rustc's own function-definition note is the semantic source: this is not
//! an arbitrary go-to-definition index, and never starts a language server.
use super::{fs::open_regular_beneath, ToolError, Workspace};
use serde_json::{json, Value};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;
use tokio_util::sync::CancellationToken;

pub(super) const ARGV: [&str; 5] = [
    "cargo",
    "check",
    "--locked",
    "--offline",
    "--message-format=json",
];
pub(super) const CAPTURE_LIMIT: usize = 256 * 1024;
const SOURCE_LIMIT: usize = 256 * 1024;
const MAX_SPANS: usize = 32;
const MAX_LOCATIONS: usize = 12;

fn check_cancel(cancel: &CancellationToken) -> Result<(), ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::Interrupted(
            "cancelled during Cargo diagnostic verification; command effects may already have occurred".into(),
        ));
    }
    Ok(())
}

fn location(
    ws: &Workspace,
    span: &Value,
    started: SystemTime,
    cancel: &CancellationToken,
) -> Result<Result<Value, &'static str>, ToolError> {
    let Some(raw) = span["file_name"].as_str() else {
        return Ok(Err("invalid_span"));
    };
    let rel = Path::new(raw);
    if raw.len() > 512
        || rel.is_absolute()
        || !raw.split('/').all(|part| !part.is_empty() && part != "..")
        || raw
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\\' | ':'))
        || !super::cargo_diagnostics::has_file_name(raw)
        || rel.extension().is_none_or(|ext| ext != "rs")
    {
        return Ok(Err("outside_workspace_or_not_rust_source"));
    }
    if !span["expansion"].is_null() {
        return Ok(Err("macro_expansion_not_supported"));
    }
    let Ok(file) = open_regular_beneath(ws.base(), rel) else {
        return Ok(Err("source_unavailable_or_refused"));
    };
    let Ok(before) = file.metadata() else {
        return Ok(Err("source_unavailable_or_refused"));
    };
    if before.nlink() != 1 {
        return Ok(Err("source_unavailable_or_refused"));
    }
    if before.modified().map_or(true, |time| time > started) {
        return Ok(Err("stale_source"));
    }
    if before.len() > SOURCE_LIMIT as u64 {
        return Ok(Err("source_limit"));
    }
    let mut bytes = Vec::new();
    let mut input = (&file).take(SOURCE_LIMIT as u64 + 1);
    let mut buf = [0; 8192];
    loop {
        check_cancel(cancel)?;
        match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Ok(Err("source_unavailable_or_refused")),
        }
    }
    if bytes.len() > SOURCE_LIMIT {
        return Ok(Err("source_limit"));
    }
    let Ok(source) = std::str::from_utf8(&bytes) else {
        return Ok(Err("invalid_source"));
    };
    let integer = |key: &str| span[key].as_u64().and_then(|n| usize::try_from(n).ok());
    let (Some(line), Some(end_line), Some(column), Some(end_column), Some(lo), Some(hi)) = (
        integer("line_start"),
        integer("line_end"),
        integer("column_start"),
        integer("column_end"),
        integer("byte_start"),
        integer("byte_end"),
    ) else {
        return Ok(Err("invalid_span"));
    };
    let Some(text) = span["text"].as_array() else {
        return Ok(Err("invalid_span"));
    };
    if line == 0
        || end_line < line
        || end_line - line >= 32
        || lo > hi
        || text.len() != end_line - line + 1
    {
        return Ok(Err("invalid_span"));
    }
    let mut offset = 0;
    let mut matched = 0;
    for (ix, row) in source.split_inclusive('\n').enumerate() {
        if ix % 256 == 0 {
            check_cancel(cancel)?;
        }
        let n = ix + 1;
        if (line..=end_line).contains(&n) {
            let row_text = row
                .strip_suffix('\n')
                .map_or(row, |row| row.strip_suffix('\r').unwrap_or(row));
            let expected = &text[n - line];
            let row_byte = |col: usize| {
                col.checked_sub(1).and_then(|col| {
                    row_text
                        .char_indices()
                        .map(|(index, _)| index)
                        .chain([row_text.len()])
                        .nth(col)
                })
            };
            if expected["text"].as_str() != Some(row_text)
                || (n == line
                    && (row_byte(column).map(|pos| offset + pos) != Some(lo)
                        || expected["highlight_start"].as_u64() != Some(column as u64)))
                || (n == end_line
                    && (row_byte(end_column).map(|pos| offset + pos) != Some(hi)
                        || expected["highlight_end"].as_u64() != Some(end_column as u64)))
            {
                return Ok(Err("stale_source"));
            }
            matched += 1;
            if n == end_line {
                break;
            }
        }
        offset += row.len();
    }
    if matched != text.len() {
        return Ok(Err("stale_source"));
    }
    // Reopen under the same root to verify the reported pathname still names
    // the exact file read, not just an old descriptor left after rename.
    let same = open_regular_beneath(ws.base(), rel)
        .ok()
        .and_then(|fresh| fresh.metadata().ok())
        .is_some_and(|after| {
            after.nlink() == 1
                && (after.dev(), after.ino(), after.len())
                    == (before.dev(), before.ino(), before.len())
                && (
                    after.mtime(),
                    after.mtime_nsec(),
                    after.ctime(),
                    after.ctime_nsec(),
                ) == (
                    before.mtime(),
                    before.mtime_nsec(),
                    before.ctime(),
                    before.ctime_nsec(),
                )
        });
    if !same {
        return Ok(Err("stale_source"));
    }
    // Do not include source text, rendered output, or unmapped host filenames.
    let path = rel
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect::<PathBuf>();
    Ok(Ok(json!({"path": path, "line": line, "column": column,
        "end_line": end_line, "end_column": end_column, "byte_start": lo, "byte_end": hi})))
}

pub(super) fn report(
    ws: &Workspace,
    bytes: &[u8],
    exit: i32,
    started: SystemTime,
    max_output: usize,
    cancel: &CancellationToken,
) -> Result<(String, bool), ToolError> {
    let mut locations = Vec::new();
    let mut omitted = std::collections::BTreeMap::new();
    let mut build_result = None;
    let mut candidates = 0;
    let mut diagnostic_index = 0;
    'records: for line in bytes.split(|&b| b == b'\n') {
        check_cancel(cancel)?;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            *omitted.entry("invalid_compiler_record").or_insert(0) += 1;
            continue;
        };
        if record["reason"] == "build-finished" {
            build_result = record["success"].as_bool();
        }
        if record["reason"] != "compiler-message" {
            continue;
        }
        diagnostic_index += 1;
        let msg = &record["message"];
        let code = msg["code"]["code"].as_str().filter(|s| {
            s.len() == 5 && s.starts_with('E') && s[1..].bytes().all(|b| b.is_ascii_digit())
        });
        let definition_children =
            msg["children"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|child| {
                    child["level"] == "note" && child["message"] == "function defined here"
                });
        let related = definition_children.map(|child| ("function_definition", &child["spans"]));
        let mut primary_verified = false;
        for (kind, spans) in std::iter::once(("diagnostic", &msg["spans"])).chain(related) {
            // Do not show a related note if the claimed diagnostic no longer verifies.
            if kind != "diagnostic" && !primary_verified {
                continue;
            }
            for span in spans
                .as_array()
                .into_iter()
                .flatten()
                .filter(|span| span["is_primary"] == true)
            {
                check_cancel(cancel)?;
                if candidates == MAX_SPANS {
                    *omitted.entry("span_limit").or_insert(0) += 1;
                    break 'records;
                }
                candidates += 1;
                match location(ws, span, started, cancel)? {
                    Ok(mut hit) => {
                        primary_verified |= kind == "diagnostic";
                        hit["kind"] = json!(kind);
                        hit["diagnostic_index"] = json!(diagnostic_index);
                        hit["code"] = json!(code);
                        if !locations.contains(&hit) {
                            if locations.len() == MAX_LOCATIONS {
                                *omitted.entry("location_limit").or_insert(0) += 1;
                                break 'records;
                            }
                            locations.push(hit);
                        }
                    }
                    Err(reason) => *omitted.entry(reason).or_insert(0) += 1,
                }
            }
        }
    }
    // A capped scan may stop before the build-finished record; say so without
    // interpreting missing data as a clean build, or a tooling failure as no findings.
    let status = match (build_result, exit, locations.is_empty()) {
        (Some(true), 0, _) => "checked",
        (Some(false), _, _) | (_, _, false) => "compiler_report",
        _ => "unavailable_or_incomplete",
    };
    loop {
        check_cancel(cancel)?;
        let text = json!({"source":"cargo_check","status":status,"exit_code":exit,
            "locations":locations,"omitted":omitted,
            "incomplete":!omitted.is_empty() || build_result.is_none()})
        .to_string();
        if text.len() <= max_output {
            return Ok((text, status == "checked"));
        }
        if locations.pop().is_none() {
            return Err(ToolError::Failed(
                "Cargo navigation report exceeds output limit".into(),
            ));
        }
        *omitted.entry("output_limit").or_insert(0) += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    fn span(path: &str, line: &str) -> Value {
        json!({"file_name":path,"is_primary":true,"expansion":null,
            "line_start":1,"line_end":1,"column_start":1,"column_end":3,"byte_start":0,"byte_end":2,
            "text":[{"text":line,"highlight_start":1,"highlight_end":3}]})
    }

    #[test]
    fn explicitly_reports_stale_outside_unavailable_and_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let ws = Workspace::new(path, 2048, 2048).unwrap();
        fs::write(path.join("one.rs"), "fn current() {}\n").unwrap();
        let started = SystemTime::now() + Duration::from_secs(1);
        let cancel = CancellationToken::new();
        let row = json!({"reason":"compiler-message","message":{"spans":[
            span("one.rs","fn previous() {}"),
            span("../ordinary.rs","fn other() {}"),
            span("missing.rs","fn other() {}")
        ]}});
        let bytes = format!("{row}\n{{\"reason\":\"build-finished\",\"success\":false}}\n");
        let result = report(&ws, bytes.as_bytes(), 101, started, 512, &cancel).unwrap();
        let result: Value = serde_json::from_str(&result.0).unwrap();
        assert_eq!(
            result["omitted"],
            json!({"outside_workspace_or_not_rust_source":1,
            "stale_source":1,"source_unavailable_or_refused":1})
        );
        assert_eq!(result["locations"], json!([]));
        assert_eq!(result["incomplete"], true);
        let unavailable = report(&ws, b"", 101, started, 512, &cancel).unwrap();
        assert!(unavailable.0.contains("unavailable_or_incomplete"));
        assert!(!unavailable.1);
        cancel.cancel();
        assert!(matches!(
            report(&ws, bytes.as_bytes(), 101, started, 512, &cancel),
            Err(ToolError::Interrupted(_))
        ));
    }
}
