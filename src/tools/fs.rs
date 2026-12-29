use super::*;
use crate::beneath::{Dir, Kind};
use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

/// A granted workspace. The root is canonicalised once at grant time (the
/// operator may name it through a symlink) and opened once as a directory
/// descriptor; every tool then resolves its path beneath that descriptor with
/// no symlink followed at ANY component (see `crate::beneath`). A symlink inside
/// the workspace is therefore refused even if it points elsewhere inside it.
pub struct Workspace {
    root: PathBuf,
    base: Dir,
    max_read: usize,
    max_write: usize,
}

const MAX_LIST: usize = 1000;
const MAX_READ_LINES: u64 = 200;
const MAX_READ_SCAN_BYTES: usize = 8 * 1024 * 1024;
const MIN_READ_PAGE_BYTES: usize = 256;
const READ_PAGE_HEADER_BYTES: usize = 96;

impl Workspace {
    pub fn new(root: &Path, max_read: usize, max_write: usize) -> std::io::Result<Self> {
        let root = root.canonicalize()?;
        let base = Dir::open_base(&root)?;
        Ok(Self {
            root,
            base,
            max_read,
            max_write,
        })
    }

    pub(crate) fn directory_identity(&self) -> std::io::Result<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        let metadata = self.base.metadata()?;
        Ok((metadata.dev(), metadata.ino()))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn open_regular(&self, path: &str) -> Result<fs::File, ToolError> {
        open_regular_beneath(&self.base, &self.relative(path)?)
    }

    pub(super) fn base(&self) -> &Dir {
        &self.base
    }

    pub(super) fn max_write(&self) -> usize {
        self.max_write
    }

    /// Lexical validation: no `..`, no prefixes; absolute paths must already be
    /// under the root. Resolution proper happens beneath the root descriptor.
    pub(super) fn relative(&self, p: &str) -> Result<PathBuf, ToolError> {
        if p.is_empty() || p.contains('\0') {
            return Err(ToolError::Denied("empty or NUL path".into()));
        }
        let path = Path::new(p);
        let rel = if path.is_absolute() {
            path.strip_prefix(&self.root)
                .map_err(|_| {
                    ToolError::Denied("absolute path outside the granted workspace".into())
                })?
                .to_path_buf()
        } else {
            path.to_path_buf()
        };
        for c in rel.components() {
            match c {
                Component::Normal(_) | Component::CurDir => {}
                Component::ParentDir => {
                    return Err(ToolError::Denied(
                        "path traversal (`..`) is not allowed".into(),
                    ))
                }
                _ => return Err(ToolError::Denied("unsupported path component".into())),
            }
        }
        Ok(rel)
    }
}

pub(super) fn is_root(rel: &Path) -> bool {
    rel.components().all(|c| matches!(c, Component::CurDir))
}

/// Map an error from the descriptor-relative walk to a tool error.
pub(super) fn map_io(e: std::io::Error) -> ToolError {
    if e.kind() == std::io::ErrorKind::InvalidInput {
        return ToolError::Denied(e.to_string());
    }
    match e.raw_os_error() {
        Some(libc::ELOOP) | Some(libc::ENOTDIR) => ToolError::Denied(
            "a path component is a symlink or not a directory; symlinks are never followed beneath the workspace"
                .into(),
        ),
        Some(libc::ENXIO) => ToolError::Denied("not a regular file (fifo or special file)".into()),
        Some(libc::EISDIR) => ToolError::Failed("target is a directory".into()),
        _ => ToolError::Failed(e.to_string()),
    }
}

/// Require a regular file via `fstat` on the already-opened descriptor.
pub(crate) fn require_regular(f: &fs::File) -> Result<(), ToolError> {
    let md = f.metadata().map_err(|e| ToolError::Failed(e.to_string()))?;
    if md.is_dir() {
        return Err(ToolError::Denied("not a regular file (directory)".into()));
    }
    if !md.is_file() {
        return Err(ToolError::Denied(
            "not a regular file (fifo, device or socket)".into(),
        ));
    }
    Ok(())
}

/// Open `rel` read-only beneath `base` (no symlink at any component, no
/// blocking on FIFOs) and require a regular file.
pub(crate) fn open_regular_beneath(base: &Dir, rel: &Path) -> Result<fs::File, ToolError> {
    let f = base
        .open_file(rel, libc::O_RDONLY, 0, None)
        .map_err(map_io)?;
    require_regular(&f)?;
    Ok(f)
}

pub(super) fn str_arg<'a>(args: &'a Value, k: &str) -> Result<&'a str, ToolError> {
    args.get(k)
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::Failed(format!("missing or non-string argument `{k}`")))
}

pub struct ReadFile(pub Arc<Workspace>);
pub struct WriteFile(pub Arc<Workspace>);
pub struct ListDir(pub Arc<Workspace>);

#[async_trait]
impl Tool for ReadFile {
    fn name(&self) -> &'static str {
        "read_file"
    }
    fn description(&self) -> &'static str {
        "Read a UTF-8 workspace file. Large files return numbered pages; pass next_start_line as start_line to continue. Use start_line and/or end_line for up to 200 numbered lines. Use byte_offset instead of line bounds for an overlong line or scan limit. Set cargo_diagnostics=true with a workspace-relative Cargo JSONL file and no line or byte bounds for admitted primary Rust source locations."
    }
    fn parameters(&self) -> Value {
        path_schema(json!({
            "start_line": {"type":"integer", "minimum":1, "maximum":u64::MAX,
                "description":"First line to read (defaults to 1 when end_line is given)"},
            "end_line": {"type":"integer", "minimum":1, "maximum":u64::MAX,
                "description":"Last line to read (defaults to a window of up to 200 lines from start_line)"},
            "byte_offset":{"type":"integer","minimum":0,"maximum":u64::MAX,"description":"Read a bounded text excerpt from a zero-based byte offset. Pass next_byte_offset to continue. Mutually exclusive with line bounds and cargo_diagnostics."},
            "cargo_diagnostics":{"type":"boolean","description":"Return primary Rust locations from a Cargo JSONL file within the workspace. Mutually exclusive with line bounds."}
        }))
    }
    fn effect(&self) -> Effect {
        Effect::ReadOnly
    }
    fn precheck(&self, args: &Value) -> Result<(), ToolError> {
        self.diagnostic_path(args).map(|_| ())
    }
    async fn call(
        &self,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let me = ReadFile(self.0.clone());
        let args = args.clone();
        let cancel = cancel.clone();
        blocking(move || me.run(&args, &cancel)).await
    }
}

impl ReadFile {
    fn diagnostic_path(&self, args: &Value) -> Result<Option<PathBuf>, ToolError> {
        match args.get("cargo_diagnostics").map(Value::as_bool) {
            None | Some(Some(false)) => return Ok(None),
            Some(Some(true)) => {}
            Some(None) => {
                return Err(ToolError::Failed(
                    "cargo_diagnostics must be a boolean".into(),
                ))
            }
        }
        if ["start_line", "end_line", "byte_offset"]
            .iter()
            .any(|n| args.get(n).is_some())
        {
            return Err(ToolError::Failed(
                "cargo_diagnostics cannot be combined with line or byte bounds".into(),
            ));
        }
        let path = str_arg(args, "path")?;
        if Path::new(path).is_absolute() {
            return Err(ToolError::Denied(
                "Cargo diagnostic file must be workspace relative".into(),
            ));
        }
        if !super::cargo_diagnostics::has_file_name(path) {
            return Err(ToolError::Denied(
                "Cargo diagnostics require a file name without a directory suffix".into(),
            ));
        }
        self.0.relative(path).map(Some)
    }

    fn run(&self, args: &Value, cancel: &CancellationToken) -> Result<ToolOutput, ToolError> {
        let ws = &self.0;
        if let Some(rel) = self.diagnostic_path(args)? {
            return super::cargo_diagnostics::read(ws, &rel, ws.max_read, cancel);
        }
        let rel = ws.relative(str_arg(args, "path")?)?;
        if is_root(&rel) {
            return Err(ToolError::Failed("not a regular file (directory)".into()));
        }
        let start = line_bound(args, "start_line")?;
        let end = line_bound(args, "end_line")?;
        let offset = args
            .get("byte_offset")
            .map(|v| {
                v.as_u64().ok_or_else(|| {
                    ToolError::Failed(
                        "byte_offset must be a nonnegative integer (up to u64::MAX)".into(),
                    )
                })
            })
            .transpose()?;
        if offset.is_some() && (start.is_some() || end.is_some()) {
            return Err(ToolError::Failed(
                "byte_offset cannot be combined with line bounds".into(),
            ));
        }
        let range = if start.is_some() || end.is_some() {
            let start = start.unwrap_or(1);
            let end = end.unwrap_or_else(|| start.saturating_add(MAX_READ_LINES - 1));
            if end < start {
                return Err(ToolError::Failed("end_line precedes start_line".into()));
            }
            if end - start >= MAX_READ_LINES {
                return Err(ToolError::Failed(format!(
                    "line range exceeds {MAX_READ_LINES} lines"
                )));
            }
            Some((start, end))
        } else {
            None
        };
        let mut f = ws
            .base
            .open_file(&rel, libc::O_RDONLY, 0, None)
            .map_err(map_io)?;
        if f.metadata().is_ok_and(|m| m.is_dir()) {
            return Err(ToolError::Failed("not a regular file (directory)".into()));
        }
        require_regular(&f)?;
        if let Some(offset) = offset {
            return read_byte_page(f, offset, ws.max_read, cancel);
        }
        if let Some((start, end)) = range {
            return read_window(
                f,
                start,
                end,
                ws.max_read,
                MAX_READ_SCAN_BYTES,
                end == start.saturating_add(MAX_READ_LINES - 1) && args.get("end_line").is_none(),
                cancel,
            );
        }
        let mut buf = Vec::new();
        (&mut f)
            .take(ws.max_read as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let truncated = buf.len() > ws.max_read;
        buf.truncate(ws.max_read);
        let mut text = String::from_utf8_lossy(&buf).into_owned();
        if ws.max_read >= MIN_READ_PAGE_BYTES && (truncated || text.len() > ws.max_read) {
            f.seek(SeekFrom::Start(0)).map_err(map_io)?;
            return read_window(
                f,
                1,
                MAX_READ_LINES,
                ws.max_read,
                MAX_READ_SCAN_BYTES,
                true,
                cancel,
            );
        }
        if truncated {
            text.push_str("\n[truncated at read limit]");
        }
        Ok(ToolOutput { text })
    }
}

fn line_bound(args: &Value, name: &str) -> Result<Option<u64>, ToolError> {
    args.get(name)
        .map(|value| {
            value.as_u64().filter(|&n| n > 0).ok_or_else(|| {
                ToolError::Failed(format!(
                    "`{name}` must be a positive integer (up to u64::MAX)"
                ))
            })
        })
        .transpose()
}

fn read_byte_page(
    mut file: fs::File,
    offset: u64,
    max_read: usize,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    if max_read < MIN_READ_PAGE_BYTES {
        return Err(ToolError::Failed(
            "byte_offset requires a tool output budget of at least 256 bytes".into(),
        ));
    }
    if cancel.is_cancelled() {
        return Err(ToolError::Failed("read cancelled".into()));
    }
    if offset >= file.metadata().map_err(map_io)?.len() {
        return Ok(ToolOutput {
            text: "[end of file: no bytes at offset]".into(),
        });
    }
    file.seek(SeekFrom::Start(offset)).map_err(map_io)?;
    // Invalid UTF-8 may expand to three output bytes for each input byte.
    let limit = ((max_read - READ_PAGE_HEADER_BYTES) / 3).min(MAX_READ_SCAN_BYTES);
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(map_io)?;
    if cancel.is_cancelled() {
        return Err(ToolError::Failed("read cancelled".into()));
    }
    let more = bytes.len() > limit;
    if more {
        bytes.truncate(limit);
        if let Some(e) = std::str::from_utf8(&bytes)
            .err()
            .filter(|e| e.error_len().is_none())
        {
            bytes.truncate(e.valid_up_to());
        }
    }
    let end = offset
        .checked_add(bytes.len() as u64)
        .ok_or_else(|| ToolError::Failed("byte range overflow".into()))?;
    let status = if more {
        format!("next_byte_offset={end}")
    } else {
        "end of file".into()
    };
    Ok(ToolOutput {
        text: format!(
            "[bytes {offset}..{end}; {status}]\n{}",
            String::from_utf8_lossy(&bytes)
        ),
    })
}

pub(super) fn read_batch_window(
    workspace: &Workspace,
    path: &Path,
    start: u64,
    end: u64,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    use std::os::unix::fs::MetadataExt;

    const MAX_WINDOW_BYTES: usize = 1536;
    const MAX_WINDOW_SCAN_BYTES: usize = 1024 * 1024;
    if cancel.is_cancelled() {
        return Err(ToolError::Interrupted("read batch cancelled".into()));
    }
    let file = open_regular_beneath(workspace.base(), path)?;
    if file.metadata().map_err(map_io)?.nlink() != 1 {
        return Err(ToolError::Denied("hard-linked batch file refused".into()));
    }
    read_window(
        file,
        start,
        end,
        workspace.max_read.min(MAX_WINDOW_BYTES),
        MAX_WINDOW_SCAN_BYTES,
        false,
        cancel,
    )
}

fn read_window(
    mut file: fs::File,
    start: u64,
    end: u64,
    max_read: usize,
    max_scan_bytes: usize,
    implicit_end: bool,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let mut scan_left = max_scan_bytes;
    let mut selected_left = max_read;
    let page_limit = (max_read >= MIN_READ_PAGE_BYTES).then(|| max_read - READ_PAGE_HEADER_BYTES);
    let mut chunk = [0; 8192];
    let mut number = 1;
    let mut offset = 0;
    let mut line_offset = 0;
    let mut line = Vec::new();
    let mut text = String::new();
    let page_end = |text: &str, number, line_offset| {
        if page_limit.is_none() {
            "[selected byte limit reached]".to_owned()
        } else if text.is_empty() {
            format!("[line {number} exceeds page budget; try byte_offset={line_offset}]")
        } else {
            format!("[selected byte limit reached; next_start_line={number}]")
        }
    };
    let outcome = 'scan: loop {
        if cancel.is_cancelled() {
            return Err(ToolError::Failed("read cancelled".into()));
        }
        // At the scan boundary a one-byte probe distinguishes exact EOF from
        // unread data. The probe byte never contributes to any line.
        let read_size = scan_left.clamp(1, chunk.len());
        let count = match file.read(&mut chunk[..read_size]) {
            Ok(count) => count,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(ToolError::Failed(err.to_string())),
        };
        if count == 0 {
            if !line.is_empty() && !append_numbered_line(&mut text, number, &line, page_limit) {
                break page_end(&text, number, line_offset);
            }
            break if text.is_empty() {
                "[end of file: no lines in range]".to_owned()
            } else {
                "[end of file]".to_owned()
            };
        }
        if scan_left == 0 {
            if page_limit.is_some() {
                let resume = if line.is_empty() { offset } else { line_offset };
                break format!("[scan limit reached; try byte_offset={resume}]");
            }
            break "[scan limit reached]".to_owned();
        }
        scan_left -= count;

        for bytes in chunk[..count].split_inclusive(|&byte| byte == b'\n') {
            let complete = bytes.ends_with(b"\n");
            if number >= start {
                if bytes.len() > selected_left {
                    break 'scan page_end(&text, number, line_offset);
                }
                selected_left -= bytes.len();
                line.extend_from_slice(bytes);
                if complete {
                    if !append_numbered_line(&mut text, number, &line, page_limit) {
                        break 'scan page_end(&text, number, line_offset);
                    }
                    line.clear();
                }
            }
            offset += bytes.len();
            if complete {
                line_offset = offset;
                if number == end {
                    if implicit_end && page_limit.is_some() && number < u64::MAX {
                        break 'scan format!("[page complete; next_start_line={}]", number + 1);
                    }
                    break 'scan "[range complete]".to_owned();
                }
                number += 1;
            }
        }
    };
    text.insert_str(0, &outcome);
    Ok(ToolOutput { text })
}

fn append_numbered_line(text: &mut String, number: u64, line: &[u8], limit: Option<usize>) -> bool {
    let content = line
        .strip_suffix(b"\r\n")
        .or_else(|| line.strip_suffix(b"\n"))
        .unwrap_or(line);
    let start = text.len();
    write!(text, "\n{number}: {}", String::from_utf8_lossy(content)).unwrap();
    if limit.is_some_and(|limit| text.len() > limit) {
        text.truncate(start);
        return false;
    }
    true
}

#[async_trait]
impl Tool for WriteFile {
    fn name(&self) -> &'static str {
        "write_file"
    }
    fn description(&self) -> &'static str {
        "Create or overwrite a text file inside the workspace; parent directories are created."
    }
    fn parameters(&self) -> Value {
        path_schema(json!({"content":{"type":"string"}}))
    }
    fn effect(&self) -> Effect {
        Effect::Mutating
    }
    async fn call(
        &self,
        args: &Value,
        _cancel: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let me = WriteFile(self.0.clone());
        let args = args.clone();
        blocking(move || me.run(&args)).await
    }
}

impl WriteFile {
    fn run(&self, args: &Value) -> Result<ToolOutput, ToolError> {
        let ws = &self.0;
        let content = str_arg(args, "content")?;
        if content.len() > ws.max_write {
            return Err(ToolError::Denied(format!(
                "content exceeds write limit of {} bytes",
                ws.max_write
            )));
        }
        let rel = ws.relative(str_arg(args, "path")?)?;
        if is_root(&rel) {
            return Err(ToolError::Failed("path names the workspace root".into()));
        }
        // Parents are created with mkdirat on verified descriptors (mode
        // 0777 & umask, as before: workspace files are the user's, not
        // harness state). No O_TRUNC at open: truncate only after fstat proves
        // a regular file.
        let mut f = ws
            .base
            .open_file(&rel, libc::O_WRONLY | libc::O_CREAT, 0o666, Some(0o777))
            .map_err(map_io)?;
        if f.metadata().is_ok_and(|m| m.is_dir()) {
            return Err(ToolError::Failed("target is a directory".into()));
        }
        require_regular(&f)?;
        f.set_len(0).map_err(|e| ToolError::Failed(e.to_string()))?;
        f.write_all(content.as_bytes())
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        f.sync_all().map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(ToolOutput {
            text: format!("wrote {} bytes", content.len()),
        })
    }
}

#[async_trait]
impl Tool for ListDir {
    fn name(&self) -> &'static str {
        "list_dir"
    }
    fn description(&self) -> &'static str {
        "List entries of a directory inside the workspace (use \".\" for the root)."
    }
    fn parameters(&self) -> Value {
        path_schema(json!({}))
    }
    fn effect(&self) -> Effect {
        Effect::ReadOnly
    }
    async fn call(
        &self,
        args: &Value,
        _cancel: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let me = ListDir(self.0.clone());
        let args = args.clone();
        blocking(move || me.run(&args)).await
    }
}

impl ListDir {
    fn run(&self, args: &Value) -> Result<ToolOutput, ToolError> {
        let rel = self.0.relative(str_arg(args, "path")?)?;
        let entries = self.0.base.list(&rel).map_err(map_io)?;
        let mut names: Vec<String> = entries
            .into_iter()
            .map(|(n, k)| {
                let mut n = n.to_string_lossy().into_owned();
                match k {
                    Kind::Symlink => n.push('@'),
                    Kind::Dir => n.push('/'),
                    _ => {}
                }
                n
            })
            .collect();
        names.sort();
        let more = names.len() > MAX_LIST;
        names.truncate(MAX_LIST);
        let mut text = names.join("\n");
        if more {
            text.push_str("\n[listing truncated]");
        }
        Ok(ToolOutput { text })
    }
}
