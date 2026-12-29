//! Fixed native composition of source search and independently selected file windows.

use super::{
    blocking_value,
    code::{SearchFiles, WindowQuery},
    fs::{is_root, read_batch_window, str_arg},
    rust_declaration::{valid_name, Declaration},
    Effect, Tool, ToolError, ToolOutput, Workspace,
};
use crate::error::HarnessError;
use crate::policy::{ApprovalMode, Policy};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
};
use tokio_util::sync::CancellationToken;

pub(crate) const NAME: &str = "read_batch";
const DEFAULT_HITS: usize = 3;
const MAX_HITS: usize = 4;
const MAX_OUTPUT: usize = 8192;
const MIN_OUTPUT: usize = 128;
const MAX_WINDOWS: usize = 4;
const MAX_WINDOW_LINES: u64 = 40;
const SELECTORS: [(&str, Option<Declaration>); 6] = [
    ("pattern", None),
    ("rust_function", Some(Declaration::Function)),
    ("rust_type", Some(Declaration::Type)),
    ("rust_value", Some(Declaration::Value)),
    ("rust_module", Some(Declaration::Module)),
    ("rust_macro", Some(Declaration::Macro)),
];

pub(crate) struct ReadBatch(pub(super) Arc<Workspace>);

struct FileWindow<'a> {
    display_path: &'a str,
    path: PathBuf,
    start: u64,
    end: u64,
}

impl ReadBatch {
    pub(crate) fn authorize(policy: &Policy, args: &Value) -> Result<(), ToolError> {
        let required = if args.get("windows").is_some() {
            &["read_file"][..]
        } else {
            &["search_files", "read_file"][..]
        };
        for &name in required {
            policy.authorize_tool(name).map_err(ToolError::Denied)?;
            if policy.effective_approval(name, Effect::ReadOnly) != ApprovalMode::Allow {
                return Err(ToolError::Denied(format!(
                    "{NAME} requires {name} approval mode allow"
                )));
            }
        }
        if policy.limits.tool_output_max_bytes < MIN_OUTPUT {
            return Err(ToolError::Failed(format!(
                "{NAME} requires tool_output_max_bytes of at least {MIN_OUTPUT}"
            )));
        }
        Ok(())
    }

    fn file_windows<'a>(&self, args: &'a Value) -> Result<Vec<FileWindow<'a>>, ToolError> {
        let args = args.as_object().expect("batch arguments object");
        if args
            .keys()
            .any(|key| !matches!(key.as_str(), "windows" | "parallel"))
        {
            return Err(ToolError::Failed(
                "windows cannot be combined with search arguments".into(),
            ));
        }
        if args
            .get("parallel")
            .is_some_and(|value| !value.is_boolean())
        {
            return Err(ToolError::Failed("parallel must be a boolean".into()));
        }
        let windows = args["windows"]
            .as_array()
            .filter(|windows| (1..=MAX_WINDOWS).contains(&windows.len()))
            .ok_or_else(|| {
                ToolError::Failed(format!("windows requires 1 to {MAX_WINDOWS} entries"))
            })?;
        let mut paths = BTreeSet::new();
        windows.iter().map(|window| {
            let fields = window.as_object().filter(|fields| fields.len() == 3)
                .ok_or_else(|| ToolError::Failed("each window requires path, start_line and end_line".into()))?;
            let display_path = str_arg(window, "path")?;
            if display_path.len() > 512 || Path::new(display_path).is_absolute() {
                return Err(ToolError::Denied("window path must be workspace relative and at most 512 UTF-8 bytes".into()));
            }
            let path = self.0.relative(display_path)?;
            if is_root(&path) {
                return Err(ToolError::Denied("window path must name a file".into()));
            }
            let normalized: PathBuf = path.components()
                .filter(|part| matches!(part, std::path::Component::Normal(_)))
                .collect();
            if !paths.insert(normalized.clone()) {
                return Err(ToolError::Failed("each window needs a distinct file path".into()));
            }
            let start = fields.get("start_line").and_then(Value::as_u64).unwrap_or(0);
            let end = fields.get("end_line").and_then(Value::as_u64).unwrap_or(0);
            if start == 0 || end < start || end - start >= MAX_WINDOW_LINES {
                return Err(ToolError::Failed(format!("each window needs positive ordered bounds for at most {MAX_WINDOW_LINES} lines")));
            }
            Ok(FileWindow { display_path, path: normalized, start, end })
        }).collect()
    }

    async fn run_file_windows(
        &self,
        args: &Value,
        cancel: &CancellationToken,
        max_output: usize,
        mut charge: impl FnMut() -> Result<Option<&'static str>, HarnessError>,
    ) -> Result<Result<ToolOutput, ToolError>, HarnessError> {
        let windows = match self.file_windows(args) {
            Ok(windows) => windows,
            Err(error) => return Ok(Err(error)),
        };
        let mut admitted = 0;
        let mut stop = None;
        for _ in &windows {
            stop = charge()?;
            if stop.is_some() {
                break;
            }
            admitted += 1;
        }
        let omitted = windows.len() - admitted;
        let parallel = args["parallel"] == true;
        let scope = cancel.clone();
        let workspace = self.0.clone();
        let selected: Vec<_> = windows
            .into_iter()
            .take(admitted)
            .map(|window| {
                (
                    window.display_path.to_owned(),
                    window.path,
                    window.start,
                    window.end,
                )
            })
            .collect();
        let result = blocking_value(move || {
            let rows = in_request_order(&selected, parallel, |(display_path, path, start, end)| {
                let result = read_batch_window(&workspace, path, *start, *end, &scope);
                let (status, text) = match result {
                    Ok(output) if output.text.starts_with("[range complete]") => ("ok", output.text),
                    Ok(output) => ("partial", output.text),
                    Err(ToolError::Denied(reason)) => ("denied", reason),
                    Err(ToolError::Failed(reason) | ToolError::Interrupted(reason) | ToolError::Uncertain(reason)) => ("error", reason),
                };
                json!({"path": display_path, "start_line": start, "end_line": end, "status": status, "text": text})
            })?;
            if scope.is_cancelled() {
                return Err(ToolError::Interrupted("read batch cancelled".into()));
            }
            Ok(batch_output(rows, 0, omitted, stop, max_output))
        }).await;
        Ok(result)
    }

    /// One charge for the scan, then one for each selected source window.
    /// All bytes come from the same descriptor-relative scan: a later path
    /// substitution cannot attach a different file's text to a hit.
    pub(crate) async fn run(
        &self,
        args: &Value,
        cancel: &CancellationToken,
        max_output: usize,
        mut charge: impl FnMut() -> Result<Option<&'static str>, HarnessError>,
    ) -> Result<Result<ToolOutput, ToolError>, HarnessError> {
        if args.get("windows").is_some() {
            return self
                .run_file_windows(args, cancel, max_output, charge)
                .await;
        }
        let mut rows = Vec::new();
        let mut skipped = 0;
        let mut omitted = 0;
        let mut stop = charge()?;
        if stop.is_none() {
            let search = SearchFiles(self.0.clone());
            let (declaration, query) = SELECTORS
                .iter()
                .find_map(|&(key, kind)| args[key].as_str().map(|query| (kind, query)))
                .expect("validated batch selector");
            let query = query.to_owned();
            let path = str_arg(args, "path")
                .expect("validated batch path")
                .to_owned();
            let max_hits = args["max_hits"].as_u64().unwrap_or(DEFAULT_HITS as u64) as usize;
            let scope = cancel.clone();
            let found = match blocking_value(move || {
                let query = match declaration {
                    Some(kind) => WindowQuery::Rust(kind, &query),
                    None => WindowQuery::Literal(&query),
                };
                search.windows(query, &path, max_hits + 1, &scope)
            })
            .await
            {
                Ok(found) => found,
                Err(error) => return Ok(Err(error)),
            };
            skipped = found.skipped;
            omitted = found.hits.len();
            stop = found.stop;
            for hit in found.hits.into_iter().take(max_hits) {
                if let Some(reason) = charge()? {
                    stop = Some(reason);
                    break;
                }
                omitted -= 1;
                rows.push(hit);
            }
            if omitted > 0 && stop.is_none() {
                stop = Some("hit_limit");
            }
        }
        Ok(Ok(batch_output(rows, skipped, omitted, stop, max_output)))
    }
}

fn in_request_order<T: Sync, R: Send>(
    input: &[T],
    parallel: bool,
    read: impl Fn(&T) -> R + Sync,
) -> Result<Vec<R>, ToolError> {
    if !parallel || input.len() < 2 {
        return Ok(input.iter().map(read).collect());
    }
    let (first, last) = input.split_at(input.len().div_ceil(2));
    // A single scoped worker adds concurrency two. Both halves are joined
    // before the enclosing blocking task returns, even on worker panic.
    thread::scope(|scope| {
        let worker = thread::Builder::new()
            .name("read-batch".into())
            .spawn_scoped(scope, || first.iter().map(&read).collect::<Vec<_>>())
            .map_err(|_| ToolError::Failed("cannot start parallel read worker".into()))?;
        let last: Vec<_> = last.iter().map(&read).collect();
        let mut first = worker
            .join()
            .map_err(|_| ToolError::Uncertain("parallel read worker failed".into()))?;
        first.extend(last);
        Ok(first)
    })
}

fn batch_output(
    mut rows: Vec<Value>,
    skipped: usize,
    mut omitted: usize,
    mut stop: Option<&'static str>,
    max_output: usize,
) -> ToolOutput {
    let max = max_output.min(MAX_OUTPUT);
    let mut output_limited = false;
    loop {
        let incomplete = skipped > 0
            || omitted > 0
            || stop.is_some()
            || rows.iter().any(|row| row["status"] != "ok");
        let text = json!({
            "rows": rows, "skipped_entries": skipped, "omitted_windows": omitted,
            "incomplete": incomplete, "stop": stop, "output_limited": output_limited,
        })
        .to_string();
        if text.len() <= max {
            return ToolOutput { text };
        }
        if rows.pop().is_none() {
            // Fits even if counters become wider than the compact receipt.
            return ToolOutput {
                text:
                    r#"{"rows":[],"incomplete":true,"stop":"output_limit","output_limited":true}"#
                        .into(),
            };
        }
        omitted += 1;
        output_limited = true;
        stop.get_or_insert("output_limit");
    }
}

#[async_trait]
impl Tool for ReadBatch {
    fn name(&self) -> &str {
        NAME
    }
    fn description(&self) -> &str {
        "Find a case-sensitive literal with pattern, Rust function headers with rust_function, Rust struct, enum, trait and type declarations with rust_type, const and static items with rust_value, module declarations with rust_module, or macro_rules! declarations with rust_macro. Rust selectors use exact ASCII names and same-line lexical candidates in .rs files. rust_value requires a same-line item semicolon. Returns up to four numbered source windows. Path is workspace relative; use '.' for root. Requires allowed search_files and read_file. For known files, supply windows with distinct paths and explicit line ranges; parallel=true opts into two read workers. Check incomplete and each row status before citing."
    }
    fn parameters(&self) -> Value {
        let one_of: Vec<_> = SELECTORS
            .iter()
            .map(|(key, _)| json!({"required":[key, "path"]}))
            .chain(std::iter::once(json!({"required":["windows"]})))
            .collect();
        json!({"type":"object","properties":{
            "pattern":{"type":"string","minLength":1,"maxLength":256},
            "rust_function":{"type":"string","minLength":1,"maxLength":64,"pattern":"^[A-Za-z_][A-Za-z0-9_]*$"},
            "rust_type":{"type":"string","minLength":1,"maxLength":64,"pattern":"^[A-Za-z_][A-Za-z0-9_]*$"},
            "rust_value":{"type":"string","minLength":1,"maxLength":64,"pattern":"^[A-Za-z_][A-Za-z0-9_]*$"},
            "rust_module":{"type":"string","minLength":1,"maxLength":64,"pattern":"^[A-Za-z_][A-Za-z0-9_]*$"},
            "rust_macro":{"type":"string","minLength":1,"maxLength":64,"pattern":"^[A-Za-z_][A-Za-z0-9_]*$"},
            "path":{"type":"string","minLength":1,"maxLength":512},
            "max_hits":{"type":"integer","minimum":1,"maximum":MAX_HITS},
            "parallel":{"type":"boolean","description":"Read up to two known file windows at once. Defaults to false."},
            "windows":{"type":"array","minItems":1,"maxItems":MAX_WINDOWS,"items":{
                "type":"object","properties":{
                    "path":{"type":"string","minLength":1,"maxLength":512},
                    "start_line":{"type":"integer","minimum":1},
                    "end_line":{"type":"integer","minimum":1}
                },"required":["path","start_line","end_line"],"additionalProperties":false
            }}
        },"oneOf":one_of,"additionalProperties":false})
    }
    fn effect(&self) -> Effect {
        Effect::ReadOnly
    }
    fn precheck(&self, args: &Value) -> Result<(), ToolError> {
        let obj = args
            .as_object()
            .ok_or_else(|| ToolError::Failed("expected an object".into()))?;
        if obj.contains_key("windows") {
            return self.file_windows(args).map(|_| ());
        }
        if obj.keys().any(|key| {
            !matches!(key.as_str(), "path" | "max_hits")
                && !SELECTORS.iter().any(|(selector, _)| key == selector)
        }) {
            return Err(ToolError::Failed("unexpected read_batch argument".into()));
        }
        let mut present = SELECTORS
            .iter()
            .filter_map(|&(key, kind)| obj.get(key).map(|value| (key, kind, value.as_str())));
        match (present.next(), present.next()) {
            (Some((key, Some(_), name)), None) => {
                if !name.is_some_and(valid_name) {
                    return Err(ToolError::Failed(format!(
                        "{key} must be an ASCII identifier of 1–64 bytes (omit r#)"
                    )));
                }
            }
            (Some((_, None, pattern)), None) => {
                if !pattern.is_some_and(|s| {
                    !s.is_empty() && s.len() <= 256 && !s.contains(['\n', '\r', '\0'])
                }) {
                    return Err(ToolError::Failed(
                        "pattern must be 1–256 UTF-8 bytes on one line".into(),
                    ));
                }
            }
            _ => {
                return Err(ToolError::Failed(
                    "specify exactly one of pattern, rust_function, rust_type, rust_value, rust_module and rust_macro"
                        .into(),
                ))
            }
        }
        let path = str_arg(args, "path")?;
        if path.len() > 512 || std::path::Path::new(path).is_absolute() {
            return Err(ToolError::Denied(
                "path must be workspace relative and at most 512 UTF-8 bytes".into(),
            ));
        }
        self.0.relative(path)?;
        if args
            .get("max_hits")
            .is_some_and(|n| !matches!(n.as_u64(), Some(1..=4)))
        {
            return Err(ToolError::Failed(
                "max_hits must be an integer from 1 to 4".into(),
            ));
        }
        Ok(())
    }
    async fn call(
        &self,
        _args: &Value,
        _cancel: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        Err(ToolError::Denied(
            "read_batch requires engine policy and budget context".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::{Duration, Instant},
    };

    #[test]
    fn two_workers_overlap_and_join_in_request_order() {
        let live = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let entered = std::sync::Barrier::new(2);
        let input = [30, 10, 15, 5];
        let run = |parallel| {
            let start = Instant::now();
            let output = in_request_order(&input, parallel, |value| {
                let active = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(active, Ordering::SeqCst);
                if parallel && matches!(value, 30 | 15) {
                    entered.wait();
                }
                thread::sleep(Duration::from_millis(*value));
                live.fetch_sub(1, Ordering::SeqCst);
                *value
            })
            .unwrap();
            assert_eq!(live.load(Ordering::SeqCst), 0);
            (output, start.elapsed())
        };
        let (serial, serial_time) = run(false);
        assert_eq!(peak.load(Ordering::SeqCst), 1);
        let (parallel, parallel_time) = run(true);
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        assert_eq!(serial, input);
        assert_eq!(parallel, serial);
        eprintln!("controlled fixture: serial {serial_time:?}, parallel {parallel_time:?}");
    }
}
