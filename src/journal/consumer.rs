//! Explicit, metadata-only lifecycle export for an operator-selected consumer.

use super::observation::{Cursor, Page};
use super::SessionStore;
use crate::error::HarnessError;
use serde::Deserialize;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

const MAX_DECLARATION_BYTES: u64 = 4096;
const CONTRACT: &str = "soulsteads-harness/lifecycle";
const CONTRACT_VERSION: u8 = 1;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    contract: String,
    version: u8,
    agent_id: String,
    session_id: String,
    run_id: String,
}

fn refused() -> HarnessError {
    HarnessError::Config(
        "lifecycle consumer needs an explicit, compatible private operator declaration".into(),
    )
}

fn load(path: &Path) -> Result<Declaration, HarnessError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| refused())?;
    let metadata = file.metadata().map_err(|_| refused())?;
    if !metadata.is_file()
        || metadata.len() > MAX_DECLARATION_BYTES
        || metadata.mode() & 0o077 != 0
        // SAFETY: geteuid reads the current process identity and has no arguments.
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
    {
        return Err(refused());
    }
    let mut raw = String::new();
    file.take(MAX_DECLARATION_BYTES + 1)
        .read_to_string(&mut raw)
        .map_err(|_| refused())?;
    if raw.len() as u64 > MAX_DECLARATION_BYTES {
        return Err(refused());
    }
    let declaration: Declaration = toml::from_str(&raw).map_err(|_| refused())?;
    if declaration.contract != CONTRACT || declaration.version != CONTRACT_VERSION {
        return Err(refused());
    }
    Ok(declaration)
}

/// Read one v1 page for the address explicitly approved by the operator.
/// The recipient of this page acquires no Harness credentials or authority.
pub fn read_page(
    declaration_path: &Path,
    home: &Path,
    configured_agent: &str,
    limit: u32,
    cursor: Option<&str>,
) -> Result<Page, HarnessError> {
    let scope = load(declaration_path)?;
    if scope.agent_id != configured_agent {
        return Err(refused());
    }
    let cursor = cursor.map(Cursor::parse).transpose()?;
    SessionStore::new(home, configured_agent).observe_reconnectable(
        &scope.session_id,
        &scope.run_id,
        limit,
        cursor.as_ref(),
    )
}
