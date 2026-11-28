//! Fixed native composition of literal search and numbered source windows.

use super::{
    blocking_value,
    code::{SearchFiles, WindowQuery},
    fs::str_arg,
    rust_declaration::{valid_name, Declaration},
    Effect, Tool, ToolError, ToolOutput, Workspace,
};
use crate::error::HarnessError;
use crate::policy::{ApprovalMode, Policy};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub(crate) const NAME: &str = "read_batch";
const DEFAULT_HITS: usize = 3;
const MAX_HITS: usize = 4;
const MAX_OUTPUT: usize = 8192;
const MIN_OUTPUT: usize = 128;
const SELECTORS: [(&str, Option<Declaration>); 6] = [
    ("pattern", None),
    ("rust_function", Some(Declaration::Function)),
    ("rust_type", Some(Declaration::Type)),
    ("rust_value", Some(Declaration::Value)),
    ("rust_module", Some(Declaration::Module)),
    ("rust_macro", Some(Declaration::Macro)),
];

pub(crate) struct ReadBatch(pub(super) Arc<Workspace>);

impl ReadBatch {
    pub(crate) fn authorize(policy: &Policy) -> Result<(), ToolError> {
        for name in ["search_files", "read_file"] {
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
                return Ok(Ok(ToolOutput { text }));
            }
            if rows.pop().is_none() {
                // Fits even if counters become wider than the compact receipt.
                return Ok(Ok(ToolOutput {
                    text: r#"{"rows":[],"incomplete":true,"stop":"output_limit","output_limited":true}"#.into(),
                }));
            }
            omitted += 1;
            output_limited = true;
            stop.get_or_insert("output_limit");
        }
    }
}

#[async_trait]
impl Tool for ReadBatch {
    fn name(&self) -> &str {
        NAME
    }
    fn description(&self) -> &str {
        "Find a case-sensitive literal with pattern, Rust function headers with rust_function, Rust struct, enum, trait and type declarations with rust_type, const and static items with rust_value, module declarations with rust_module, or macro_rules! declarations with rust_macro. Rust selectors use exact ASCII names and same-line lexical candidates in .rs files. rust_value requires a same-line item semicolon. Returns up to four numbered source windows. Path is workspace relative; use '.' for root. Requires allowed search_files and read_file. Check incomplete and each row status before citing."
    }
    fn parameters(&self) -> Value {
        let one_of: Vec<_> = SELECTORS
            .iter()
            .map(|(key, _)| json!({"required":[key]}))
            .collect();
        json!({"type":"object","properties":{
            "pattern":{"type":"string","minLength":1,"maxLength":256},
            "rust_function":{"type":"string","minLength":1,"maxLength":64,"pattern":"^[A-Za-z_][A-Za-z0-9_]*$"},
            "rust_type":{"type":"string","minLength":1,"maxLength":64,"pattern":"^[A-Za-z_][A-Za-z0-9_]*$"},
            "rust_value":{"type":"string","minLength":1,"maxLength":64,"pattern":"^[A-Za-z_][A-Za-z0-9_]*$"},
            "rust_module":{"type":"string","minLength":1,"maxLength":64,"pattern":"^[A-Za-z_][A-Za-z0-9_]*$"},
            "rust_macro":{"type":"string","minLength":1,"maxLength":64,"pattern":"^[A-Za-z_][A-Za-z0-9_]*$"},
            "path":{"type":"string","minLength":1,"maxLength":512},
            "max_hits":{"type":"integer","minimum":1,"maximum":MAX_HITS}
        },"required":["path"],"oneOf":one_of,"additionalProperties":false})
    }
    fn effect(&self) -> Effect {
        Effect::ReadOnly
    }
    fn precheck(&self, args: &Value) -> Result<(), ToolError> {
        let obj = args
            .as_object()
            .ok_or_else(|| ToolError::Failed("expected an object".into()))?;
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
