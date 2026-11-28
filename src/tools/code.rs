//! Coding tools: `edit_file` (exact, bounded string replacement) and
//! `search_files` (bounded literal search). Same confinement as the M1 file
//! tools: descriptor-relative beneath the granted workspace, no symlink
//! followed at any component, `..` refused. Path confinement of these tools
//! only; not an OS sandbox.

use super::fs::{map_io, open_regular_beneath, require_regular, str_arg, Workspace};
use super::rust_declaration::{item_shebang, Declaration, Lexical};
use super::*;
use crate::beneath::Kind;
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Files visited by one search (directories are not counted).
const SEARCH_MAX_FILES: usize = 5000;
/// Files larger than this are skipped by search (reported in the summary).
const SEARCH_MAX_FILE_BYTES: u64 = 1 << 20;
const SEARCH_MAX_DEPTH: usize = 32;
const SEARCH_DEFAULT_RESULTS: usize = 100;
const SEARCH_MAX_RESULTS: usize = 500;
const SEARCH_MAX_PATTERN: usize = 256;
const SEARCH_LINE_CHARS: usize = 200;
const BATCH_MAX_FILES: usize = 32;
const BATCH_MAX_ENTRIES: usize = 512;
const BATCH_WINDOW_BYTES: usize = 1024;
/// Directory names never descended into by a recursive search (they can be
/// searched by naming them as `path`). Hidden entries (`.git`, ...) likewise.
const SEARCH_SKIP_DIRS: &[&str] = &["target", "node_modules"];

pub struct EditFile(pub Arc<Workspace>);
pub struct SearchFiles(pub Arc<Workspace>);

fn line_of(text: &str, byte: usize) -> usize {
    text[..byte].bytes().filter(|b| *b == b'\n').count() + 1
}

#[async_trait]
impl Tool for EditFile {
    fn name(&self) -> &'static str {
        "edit_file"
    }
    fn description(&self) -> &'static str {
        "Replace an exact string in a UTF-8 text file inside the workspace. `old_string` must occur exactly once (include surrounding lines to make it unique) unless `replace_all` is true. Read the file first; whitespace and indentation must match exactly."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "path":{"type":"string","description":"Path relative to the workspace root"},
            "old_string":{"type":"string","description":"Exact text to replace (non-empty)"},
            "new_string":{"type":"string","description":"Replacement text"},
            "replace_all":{"type":"boolean","description":"Replace every occurrence (default false)"}},
            "required":["path","old_string","new_string"],"additionalProperties":false})
    }
    fn effect(&self) -> Effect {
        Effect::Mutating
    }
    async fn call(
        &self,
        args: &Value,
        _cancel: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let me = EditFile(self.0.clone());
        let args = args.clone();
        blocking(move || me.run(&args)).await
    }
}

impl EditFile {
    fn run(&self, args: &Value) -> Result<ToolOutput, ToolError> {
        let ws = &self.0;
        let path = str_arg(args, "path")?;
        let old = str_arg(args, "old_string")?;
        let new = str_arg(args, "new_string")?;
        let all = match args.get("replace_all") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(ToolError::Failed("`replace_all` must be a boolean".into())),
        };
        if old.is_empty() {
            return Err(ToolError::Failed("`old_string` must not be empty".into()));
        }
        let rel = ws.relative(path)?;
        if super::fs::is_root(&rel) {
            return Err(ToolError::Failed("path names the workspace root".into()));
        }
        let mut f = ws
            .base()
            .open_file(&rel, libc::O_RDWR, 0, None)
            .map_err(map_io)?;
        require_regular(&f)?;
        let cap = ws.max_write();
        let mut buf = Vec::new();
        (&mut f)
            .take(cap as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        if buf.len() > cap {
            return Err(ToolError::Denied(format!(
                "file exceeds the write limit of {cap} bytes; edit refused"
            )));
        }
        let text = String::from_utf8(buf)
            .map_err(|_| ToolError::Failed("file is not valid UTF-8; edit refused".into()))?;
        let positions: Vec<usize> = text.match_indices(old).map(|(i, _)| i).collect();
        match positions.len() {
            0 => return Err(ToolError::Failed(
                "old_string not found in the file (it must match exactly, including whitespace)"
                    .into(),
            )),
            n if n > 1 && !all => {
                let lines: Vec<String> = positions
                    .iter()
                    .take(10)
                    .map(|p| line_of(&text, *p).to_string())
                    .collect();
                return Err(ToolError::Failed(format!(
                    "old_string matches {n} occurrences (lines {}); include more surrounding text to make it unique, or set replace_all",
                    lines.join(", ")
                )));
            }
            _ => {}
        }
        let updated = if all {
            text.replace(old, new)
        } else {
            text.replacen(old, new, 1)
        };
        if updated.len() > cap {
            return Err(ToolError::Denied(format!(
                "the edited file would exceed the write limit of {cap} bytes; nothing written"
            )));
        }
        f.seek(SeekFrom::Start(0))
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        f.set_len(0).map_err(|e| ToolError::Failed(e.to_string()))?;
        f.write_all(updated.as_bytes())
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        f.sync_all().map_err(|e| ToolError::Failed(e.to_string()))?;
        let n = positions.len();
        let first = line_of(&updated, positions[0]);
        // A short excerpt of the result around the first replacement.
        let lines: Vec<&str> = updated.lines().collect();
        let from = first.saturating_sub(3);
        let to = (first + new.lines().count().max(1) + 1).min(lines.len());
        let mut excerpt = String::new();
        for (i, l) in lines.iter().enumerate().take(to).skip(from) {
            let l: String = l.chars().take(SEARCH_LINE_CHARS).collect();
            excerpt.push_str(&format!("{:>5}| {l}\n", i + 1));
        }
        Ok(ToolOutput {
            text: format!(
                "replaced {n} {} in {path} (first at line {first}); file is now {} bytes\n{excerpt}",
                if n == 1 { "occurrence" } else { "occurrences" },
                updated.len()
            ),
        })
    }
}

#[async_trait]
impl Tool for SearchFiles {
    fn name(&self) -> &'static str {
        "search_files"
    }
    fn description(&self) -> &'static str {
        "Search text files inside the workspace for a literal string (not a regex). Returns `path:line: text` lines. Recursive from `path` (default the root); hidden directories, `target` and `node_modules` are skipped unless named as `path`; symlinks are never followed."
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "pattern":{"type":"string","description":"Literal text to find"},
            "path":{"type":"string","description":"File or directory relative to the workspace root (default \".\")"},
            "ignore_case":{"type":"boolean"},
            "max_results":{"type":"integer","minimum":1,"maximum":SEARCH_MAX_RESULTS}},
            "required":["pattern"],"additionalProperties":false})
    }
    fn effect(&self) -> Effect {
        Effect::ReadOnly
    }
    async fn call(
        &self,
        args: &Value,
        _cancel: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let me = SearchFiles(self.0.clone());
        let args = args.clone();
        blocking(move || me.run(&args)).await
    }
}

impl SearchFiles {
    fn run(&self, args: &Value) -> Result<ToolOutput, ToolError> {
        let ws = &self.0;
        let pattern = str_arg(args, "pattern")?;
        if pattern.is_empty() || pattern.len() > SEARCH_MAX_PATTERN || pattern.contains('\n') {
            return Err(ToolError::Failed(format!(
                "`pattern` must be 1-{SEARCH_MAX_PATTERN} bytes on one line"
            )));
        }
        let start = match args.get("path") {
            None | Some(Value::Null) => ".",
            Some(Value::String(s)) => s.as_str(),
            Some(_) => return Err(ToolError::Failed("`path` must be a string".into())),
        };
        let ignore_case = matches!(args.get("ignore_case"), Some(Value::Bool(true)));
        let max_results = args
            .get("max_results")
            .and_then(Value::as_u64)
            .map_or(SEARCH_DEFAULT_RESULTS, |n| {
                (n as usize).clamp(1, SEARCH_MAX_RESULTS)
            });
        let mut st = SearchState {
            needle: if ignore_case {
                pattern.to_lowercase()
            } else {
                pattern.to_string()
            },
            ignore_case,
            max_results,
            ..SearchState::default()
        };
        self.scan(&ws.relative(start)?, &mut st)?;
        let mut text = if st.hits.is_empty() {
            format!("no matches for {pattern:?} ({} files searched)", st.files)
        } else {
            st.hits.join("\n")
        };
        let mut notes = vec![];
        if st.capped {
            notes.push(format!(
                "stopped early (limit: {} results / {SEARCH_MAX_FILES} files)",
                st.max_results
            ));
        }
        if st.skipped_large > 0 {
            notes.push(format!(
                "{} files over {SEARCH_MAX_FILE_BYTES} bytes skipped",
                st.skipped_large
            ));
        }
        if st.skipped_binary > 0 {
            notes.push(format!("{} binary files skipped", st.skipped_binary));
        }
        if st.refused > 0 {
            notes.push(format!("{} entries refused (symlink/special)", st.refused));
        }
        if !notes.is_empty() {
            text.push_str(&format!("\n[{}]", notes.join("; ")));
        }
        Ok(ToolOutput { text })
    }

    /// Use the same confined scan as the direct tool, retaining a small,
    /// numbered window from the bytes that established each hit.
    pub(super) fn windows(
        &self,
        query: WindowQuery<'_>,
        path: &str,
        max_results: usize,
        cancel: &CancellationToken,
    ) -> Result<SourceWindows, ToolError> {
        let mut state = SearchState {
            needle: match query {
                WindowQuery::Literal(pattern) => pattern.into(),
                WindowQuery::Rust(..) => String::new(),
            },
            max_results,
            batch: Some(BatchScan {
                query,
                cancel,
                entries_left: BATCH_MAX_ENTRIES,
                rows: Vec::new(),
            }),
            ..SearchState::default()
        };
        self.scan(&self.0.relative(path)?, &mut state)?;
        let batch = state.batch.expect("window scan");
        let stop = (state.capped && batch.rows.len() < max_results).then_some("search_limit");
        Ok(SourceWindows {
            hits: batch.rows,
            skipped: state.skipped_large + state.skipped_binary + state.refused,
            stop,
        })
    }

    fn scan(&self, rel: &Path, state: &mut SearchState<'_>) -> Result<(), ToolError> {
        let ws = &self.0;
        state.check_cancel()?;
        if !super::fs::is_root(rel) && ws.base().is_regular_file(rel) {
            return state.search_file(ws, rel);
        }
        // Breadth-first, sorted: deterministic when the directory fits the scan.
        let mut queue = VecDeque::from([(rel.to_path_buf(), 0)]);
        let max_files = if state.batch.is_some() {
            BATCH_MAX_FILES
        } else {
            SEARCH_MAX_FILES
        };
        'walk: while let Some((dir, depth)) = queue.pop_front() {
            state.check_cancel()?;
            let listed = match &state.batch {
                Some(batch) => ws.base().list_bounded(&dir, batch.entries_left + 1),
                None => ws.base().list(&dir),
            };
            let mut entries = match listed {
                Ok(entries) => entries,
                Err(error) if dir == rel => return Err(map_io(error)),
                Err(_) => {
                    state.refused += 1;
                    continue;
                }
            };
            if let Some(batch) = &mut state.batch {
                if entries.len() > batch.entries_left {
                    state.capped = true;
                    break;
                }
                batch.entries_left -= entries.len();
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, kind) in entries {
                state.check_cancel()?;
                let n = name.to_string_lossy();
                let child = dir.join(&name);
                match kind {
                    Kind::Dir => {
                        if n.starts_with('.')
                            || SEARCH_SKIP_DIRS.contains(&n.as_ref())
                            || depth + 1 >= SEARCH_MAX_DEPTH
                        {
                            state.refused += usize::from(state.batch.is_some());
                        } else {
                            queue.push_back((child, depth + 1));
                        }
                    }
                    Kind::File | Kind::Other => {
                        if n.starts_with('.') {
                            state.refused += usize::from(state.batch.is_some());
                            continue;
                        }
                        if state.files >= max_files {
                            state.capped = true;
                            break 'walk;
                        }
                        state.search_file(ws, &child)?;
                        if state.hit_count() >= state.max_results {
                            state.capped = true;
                            break 'walk;
                        }
                    }
                    Kind::Symlink => state.refused += usize::from(state.batch.is_some()),
                }
            }
        }
        Ok(())
    }
}

pub(super) struct SourceWindows {
    pub(super) hits: Vec<Value>,
    pub(super) skipped: usize,
    pub(super) stop: Option<&'static str>,
}

#[derive(Clone, Copy)]
pub(super) enum WindowQuery<'a> {
    Literal(&'a str),
    Rust(Declaration, &'a str),
}

struct BatchScan<'a> {
    query: WindowQuery<'a>,
    cancel: &'a CancellationToken,
    entries_left: usize,
    rows: Vec<Value>,
}

#[derive(Default)]
struct SearchState<'a> {
    needle: String,
    ignore_case: bool,
    max_results: usize,
    hits: Vec<String>,
    files: usize,
    skipped_large: usize,
    skipped_binary: usize,
    refused: usize,
    capped: bool,
    batch: Option<BatchScan<'a>>,
}

impl SearchState<'_> {
    fn check_cancel(&self) -> Result<(), ToolError> {
        if self
            .batch
            .as_ref()
            .is_some_and(|batch| batch.cancel.is_cancelled())
        {
            return Err(ToolError::Failed("source scan cancelled".into()));
        }
        Ok(())
    }

    fn hit_count(&self) -> usize {
        self.batch
            .as_ref()
            .map_or(self.hits.len(), |batch| batch.rows.len())
    }

    fn search_file(&mut self, ws: &Workspace, rel: &Path) -> Result<(), ToolError> {
        let declaration = self.batch.as_ref().and_then(|batch| match batch.query {
            WindowQuery::Rust(kind, name) => Some((kind, name)),
            WindowQuery::Literal(_) => None,
        });
        if declaration.is_some() && rel.extension().is_none_or(|ext| ext != "rs") {
            return Ok(());
        }
        let f = match open_regular_beneath(ws.base(), rel) {
            Ok(f) => f,
            Err(_) => {
                self.refused += 1;
                return Ok(());
            }
        };
        self.files += 1;
        let meta = f.metadata();
        if self.batch.is_some()
            && (meta.as_ref().map_or(true, |meta| meta.nlink() != 1) || rel.to_str().is_none())
        {
            self.refused += 1;
            return Ok(());
        }
        if meta.is_ok_and(|m| m.len() > SEARCH_MAX_FILE_BYTES) {
            self.skipped_large += 1;
            return Ok(());
        }
        let mut buf = Vec::new();
        f.take(SEARCH_MAX_FILE_BYTES + u64::from(self.batch.is_some()))
            .read_to_end(&mut buf)
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        if buf.len() as u64 > SEARCH_MAX_FILE_BYTES {
            self.skipped_large += 1;
            return Ok(());
        }
        if buf.iter().take(8192).any(|b| *b == 0) {
            self.skipped_binary += 1;
            return Ok(());
        }
        let text = if self.batch.is_some() {
            match std::str::from_utf8(&buf) {
                Ok(text) => std::borrow::Cow::Borrowed(text),
                Err(_) => {
                    self.skipped_binary += 1;
                    return Ok(());
                }
            }
        } else {
            String::from_utf8_lossy(&buf)
        };
        let shown = rel.strip_prefix(".").unwrap_or(rel).to_string_lossy();
        let item_lookup = declaration.is_some_and(|(kind, _)| kind.item_lexing());
        let shebang = item_lookup && item_shebang(&text);
        let mut lines = text.lines().enumerate().peekable();
        let mut previous = None;
        let mut lexical = Lexical::default();
        while let Some((i, line)) = lines.next() {
            if i % 256 == 0 {
                self.check_cancel()?;
            }
            let hit = if let Some((kind, name)) = declaration {
                if i == 0 && item_lookup {
                    !shebang
                        && lexical.matches(
                            line.strip_prefix('\u{feff}').unwrap_or(line),
                            kind,
                            name,
                        )
                } else {
                    lexical.matches(line, kind, name)
                }
            } else if self.ignore_case {
                line.to_lowercase().contains(&self.needle)
            } else {
                line.contains(&self.needle)
            };
            if hit {
                if let Some(batch) = &mut self.batch {
                    batch.rows.push(numbered_window(
                        &shown,
                        i + 1,
                        previous,
                        line,
                        lines.peek().map(|(_, text)| *text),
                    ));
                } else {
                    let l: String = line.trim_end().chars().take(SEARCH_LINE_CHARS).collect();
                    self.hits.push(format!("{shown}:{}: {l}", i + 1));
                }
                if self.hit_count() >= self.max_results {
                    break;
                }
            }
            previous = Some(line);
        }
        Ok(())
    }
}

fn numbered_window(
    path: &str,
    hit: usize,
    previous: Option<&str>,
    line: &str,
    next: Option<&str>,
) -> Value {
    let start = hit - usize::from(previous.is_some());
    let end = hit + usize::from(next.is_some());
    let lines = previous.into_iter().chain([line]).chain(next);
    let (status, excerpt) = if lines.clone().map(str::len).sum::<usize>() > BATCH_WINDOW_BYTES {
        ("excerpt_limit", None)
    } else {
        let text = (start..=end)
            .zip(lines)
            .map(|(n, text)| format!("{n}: {text}"))
            .collect::<Vec<_>>()
            .join("\n");
        ("ok", Some(text))
    };
    json!({"path": path, "hit_line": hit, "start_line": start, "end_line": end,
           "status": status, "excerpt": excerpt})
}
