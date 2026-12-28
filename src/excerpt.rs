//! Offline operator selection. No model request, session, or new tool authority.
use crate::{
    config::Loaded,
    instructions::sha256_hex,
    interactive::terminal_safe,
    policy::{ApprovalMode, Policy},
    provider::{OfflineIdentity, Provider},
    tools::{Effect, Workspace},
    HarnessError,
};
use serde::Serialize;
use std::{io::Read, os::unix::fs::MetadataExt, path::Path};

const MAX_FILE: u64 = 8 * 1024 * 1024;
const MAX_LINES: usize = 200;
const MAX_BYTES: usize = 64 * 1024;
const USAGE: &str = "use a relative PATH:START-END with 1 to 200 numbered lines";

#[derive(Serialize)]
pub struct Review {
    pub destination: String,
    pub bytes: usize,
    pub limit: usize,
    pub attachment: String,
    pub confirmation: String,
}

fn refuse(message: &str) -> HarnessError {
    HarnessError::Config(format!("excerpt refused: {message}"))
}

fn range(spec: &str) -> Result<(&str, usize, usize), HarnessError> {
    let (path, lines) = spec.split_once(':').ok_or_else(|| refuse(USAGE))?;
    let (first, last) = lines.split_once('-').ok_or_else(|| refuse(USAGE))?;
    let number = |s: &str| {
        s.parse::<usize>()
            .ok()
            .filter(|n| *n > 0 && n.to_string() == s)
            .ok_or_else(|| refuse(USAGE))
    };
    let (first, last) = (number(first)?, number(last)?);
    if last < first
        || last - first >= MAX_LINES
        || path.is_empty()
        || path.len() > 4096
        || Path::new(path).is_absolute()
        || path.chars().any(char::is_control)
        || terminal_safe(path, false) != path
    {
        return Err(refuse(USAGE));
    }
    Ok((path, first, last))
}

pub fn review(
    loaded: &Loaded,
    home: &Path,
    selected: Option<&Path>,
    spec: &str,
) -> Result<Review, HarnessError> {
    let (path, first, last) = range(spec)?;
    let cfg = &loaded.config;
    if cfg.trusted_launch.is_some() || cfg.goal.is_some() {
        return Err(refuse("use an ordinary local chat or task"));
    }
    let mut policy = Policy::new(&cfg.grants, &cfg.limits);
    policy.before_tool = cfg.hooks.before_tool;
    policy
        .authorize_tool("read_file")
        .map_err(|msg| refuse(&msg))?;
    if policy.effective_approval("read_file", Effect::ReadOnly) != ApprovalMode::Allow {
        return Err(refuse("read_file requires effective approval allow"));
    }
    let root = cfg
        .grants
        .workspace
        .as_deref()
        .ok_or_else(|| refuse("missing workspace grant"))?;
    let root = crate::permitted_workspace(loaded, selected.unwrap_or(root))?;
    let limit = cfg.limits.tool_output_max_bytes.min(MAX_BYTES);
    let ws = Workspace::new(&root, limit, 0).map_err(|_| refuse("workspace unavailable"))?;
    if ws.root() != root {
        return Err(refuse("workspace changed"));
    }
    crate::check_read_batch_authority(loaded, home, &root, &[])
        .map_err(|_| refuse("workspace must exclude the harness home and control files"))?;
    let provider = OfflineIdentity::from_config(&cfg.provider)?;
    let base = cfg.provider.resolve_base_url()?;
    let url = reqwest::Url::parse(&base).map_err(|_| refuse("invalid provider URL"))?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(refuse(
            "provider needs an HTTP(S) endpoint without user information, query or fragment",
        ));
    }
    let destination = format!(
        "{} · {} · {} (path omitted)",
        provider.model(),
        provider.capabilities().provider,
        url.origin().ascii_serialization()
    );
    if destination.chars().any(char::is_control)
        || terminal_safe(&destination, false) != destination
        || destination.len() > 1024
    {
        return Err(refuse("invalid destination label"));
    }
    let file = ws.open_regular(path).map_err(|_| {
        refuse("expected a readable regular file beneath the workspace, without symlinks")
    })?;
    let meta = file.metadata().map_err(|_| refuse("file unavailable"))?;
    if meta.nlink() != 1 || meta.len() > MAX_FILE {
        return Err(refuse("expected one link and a file up to 8 MiB"));
    }
    let mut data = String::new();
    file.take(MAX_FILE + 1)
        .read_to_string(&mut data)
        .map_err(|_| refuse("expected readable UTF-8 text"))?;
    if data.len() as u64 != meta.len() || data.contains('\0') {
        return Err(refuse("file length changed or file contains NUL"));
    }
    let mut lines = data.split_inclusive('\n').skip(first - 1);
    let mut selected = String::new();
    for _ in first..=last {
        let line = lines
            .next()
            .ok_or_else(|| refuse("range extends beyond end of file"))?;
        if selected.len() + line.len() > limit {
            return Err(refuse("selection exceeds the byte limit"));
        }
        if terminal_safe(line, true) != line.replace("\r\n", "\n") {
            return Err(refuse("selection contains unsupported control characters"));
        }
        selected.push_str(line);
    }
    // One JSON string keeps CRLF, tabs, quotes and embedded labels unambiguous,
    // including when the user edits a terminal draft before sending it.
    let payload = serde_json::json!({"file":path,"first":first,"last":last,"text":selected});
    let attachment =
        format!("[Untrusted workspace excerpt]\n{payload}\n[End of workspace excerpt]");
    if attachment.len() + 2 > MAX_BYTES {
        return Err(refuse("encoded excerpt exceeds the 64 KiB composer limit"));
    }
    let root = root
        .to_str()
        .ok_or_else(|| refuse("workspace path must be UTF-8"))?;
    let binding = serde_json::json!([
        "excerpt/v1",
        cfg.agent.id,
        root,
        destination,
        provider.endpoint_id(),
        attachment
    ]);
    Ok(Review {
        destination,
        bytes: selected.len(),
        limit,
        attachment,
        confirmation: sha256_hex(binding.to_string().as_bytes()),
    })
}
