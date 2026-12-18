//! Local, data-only MCP plugin manifests. Installation never connects a server.
use crate::config::{McpServerConfig, McpTransport};
use crate::policy::ApprovalMode;
use crate::{private, HarnessError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const STORE: &str = "mcp-plugins";
const MAX_BYTES: u64 = 64 * 1024;
pub(crate) const MAX_PINS: usize = 16;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    sha256: String,
    #[serde(default)]
    tools: BTreeMap<String, ApprovalMode>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u32,
    name: String,
    url: String,
}

#[derive(Serialize)]
pub struct Installed {
    pub schema: u32,
    pub name: String,
    pub url: String,
    pub sha256: String,
}

fn invalid(message: &str) -> HarnessError {
    HarnessError::Config(format!("MCP plugin: {message}"))
}

impl Manifest {
    fn parse(bytes: &[u8]) -> Result<Self, HarnessError> {
        let text = std::str::from_utf8(bytes).map_err(|_| invalid("manifest is not UTF-8"))?;
        let manifest: Self = toml::from_str(text)
            .map_err(|_| invalid("manifest must contain only schema, name and url"))?;
        if manifest.schema != 1 {
            return Err(invalid("only manifest schema 1 is supported"));
        }
        let url = reqwest::Url::parse(&manifest.url).map_err(|_| invalid("invalid MCP URL"))?;
        if url.query().is_some() || url.fragment().is_some() {
            return Err(invalid("MCP URL must not contain a query or fragment"));
        }
        manifest.server(BTreeMap::new()).validate()?;
        Ok(manifest)
    }

    fn server(&self, tools: BTreeMap<String, ApprovalMode>) -> McpServerConfig {
        McpServerConfig {
            name: self.name.clone(),
            transport: McpTransport::Http,
            url: Some(self.url.clone()),
            command: None,
            args: vec![],
            env_pass: vec![],
            env: BTreeMap::new(),
            cwd: None,
            header_name: None,
            header_value_env: None,
            ca_file: None,
            oauth_slot: None,
            default_approval: ApprovalMode::Deny,
            tools,
            skills: false,
            refresh_before_call: false,
            defer_tools: false,
            // HTTP Tasks is intentionally unavailable until exact routing
            // identity/header propagation is qualified.
            tasks: false,
            inline_files: None,
            source: Default::default(),
            require_single_link: false,
        }
    }

    fn describe(self, sha256: String) -> Installed {
        Installed {
            schema: self.schema,
            name: self.name,
            url: self.url,
            sha256,
        }
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn path(home: &Path, sha: &str) -> Result<PathBuf, HarnessError> {
    if sha.len() != 64
        || !sha
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(invalid("sha256 must be exactly 64 lowercase hex digits"));
    }
    Ok(home.join(STORE).join(format!("{sha}.toml")))
}

fn snapshot(file: File) -> Result<Vec<u8>, HarnessError> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(invalid("manifest must be a single-link regular file"));
    }
    if metadata.len() > MAX_BYTES {
        return Err(invalid("manifest exceeds 64 KiB"));
    }
    let mut bytes = vec![];
    (&file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid("manifest exceeds 64 KiB"));
    }
    let after = file.metadata()?;
    if bytes.len() as u64 != metadata.len()
        || (
            metadata.nlink(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ) != (
            after.nlink(),
            after.len(),
            after.mtime(),
            after.mtime_nsec(),
            after.ctime(),
            after.ctime_nsec(),
        )
    {
        return Err(invalid("manifest changed while it was being read"));
    }
    Ok(bytes)
}

fn load(home: &Path, sha: &str) -> Result<Manifest, HarnessError> {
    let file = private::open_read(home, &path(home, sha)?)?;
    let bytes = snapshot(file)?;
    if digest(&bytes) != sha {
        return Err(invalid("installed manifest digest mismatch"));
    }
    Manifest::parse(&bytes)
}

pub fn show(home: &Path, sha: &str) -> Result<Installed, HarnessError> {
    Ok(load(home, sha)?.describe(sha.to_owned()))
}

pub fn install(home: &Path, source: &Path) -> Result<Installed, HarnessError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(source)?;
    let bytes = snapshot(file)?;
    Manifest::parse(&bytes)?;
    let sha = digest(&bytes);
    let dir = home.join(STORE);
    let destination = path(home, &sha)?;
    private::ensure_dirs(home, &dir)?;
    let stage = dir.join(format!(".install-{}", uuid::Uuid::new_v4()));
    let mut file = private::create_new(home, &stage, false)?;
    let result = (|| {
        file.write_all(&bytes)?;
        file.sync_all()?;
        match private::rename_new(home, &stage, &destination) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        private::sync_dir(home, &dir)?;
        private::sync_dir(home, home)?;
        show(home, &sha)
    })();
    private::remove_quiet(home, &stage);
    result
}

pub(crate) fn resolve(home: &Path, pin: &Pin) -> Result<McpServerConfig, HarnessError> {
    Ok(load(home, &pin.sha256)?.server(pin.tools.clone()))
}
