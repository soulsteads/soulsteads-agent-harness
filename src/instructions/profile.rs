//! Read native, explicitly trusted context files in place. Never infer a
//! profile from HOME, the process cwd, a client request or an environment var.
use super::{sha256_hex, InstructionSource};
use crate::beneath::Dir;
use crate::config::{Config, Loaded, SandboxMode, MAX_INSTRUCTION_FILE};
use crate::HarnessError;
use serde::Deserialize;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

const MAX_BYTES: usize = 256 * 1024;
const MAX_RULE_ENTRIES: usize = 64;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentContext {
    format: Format,
    root: PathBuf,
    project: Option<PathBuf>,
    #[serde(default)]
    project_subdir: PathBuf,
    #[serde(default)]
    pub(crate) private_memory: bool,
    #[serde(default)]
    daily_memory: Vec<String>,
    event: Option<Event>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Format {
    OpenClaw,
    Hermes,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Event {
    Boot,
    Bootstrap,
    Heartbeat,
}

fn bad(reason: impl std::fmt::Display) -> HarnessError {
    HarnessError::Config(format!("[agent.context] {reason}"))
}

impl AgentContext {
    pub(crate) fn validate(&self, config: &Config) -> Result<(), HarnessError> {
        if self.root.as_os_str().is_empty()
            || self
                .project
                .as_ref()
                .is_some_and(|p| p.as_os_str().is_empty())
        {
            return Err(bad("root and project paths must not be empty"));
        }
        if config.trusted_launch.is_some()
            || config
                .mcp_servers
                .iter()
                .any(|server| server.oauth_slot.is_some())
        {
            return Err(bad(
                "unavailable with trusted launch or OAuth qualification",
            ));
        }
        if self.private_memory
            && (config.a2a.enabled
                || config.goal.is_some()
                || config.delegation.as_ref().is_some_and(|d| d.enabled))
        {
            return Err(bad(
                "private_memory is unavailable to A2A servers, goals or delegation",
            ));
        }
        if self.format != Format::Hermes && self.project.is_some() {
            return Err(bad("project is only valid for Hermes"));
        }
        if !self.project_subdir.as_os_str().is_empty()
            && (self.project.is_none()
                || self.project_subdir.components().count() > 32
                || self
                    .project_subdir
                    .components()
                    .any(|c| !matches!(c, Component::Normal(_))))
        {
            return Err(bad("project_subdir requires a project and at most 32 relative components without . or .."));
        }
        if self.format != Format::OpenClaw
            && (!self.daily_memory.is_empty() || self.event.is_some())
        {
            return Err(bad("daily_memory and event are only valid for OpenClaw"));
        }
        if !self.daily_memory.is_empty() && !self.private_memory {
            return Err(bad("daily_memory requires private_memory = true"));
        }
        if self.daily_memory.len() > 7
            || self.daily_memory.iter().enumerate().any(|(i, date)| {
                date.len() != 10
                    || self.daily_memory[..i].contains(date)
                    || !chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
                        .is_ok_and(|parsed| parsed.to_string() == *date)
            })
        {
            return Err(bad(
                "daily_memory must contain up to seven distinct YYYY-MM-DD dates",
            ));
        }
        Ok(())
    }

    /// Never expose profiles to workspace tools. An explicitly selected
    /// project may double as a workspace for read-only code review.
    pub(crate) fn check_paths(
        &self,
        loaded: &Loaded,
        workspace: Option<&Path>,
        external_tools: bool,
    ) -> Result<(), HarnessError> {
        let config = &loaded.config;
        let mut reach: Vec<_> = workspace
            .into_iter()
            .chain(config.grants.workspace.as_deref())
            .map(crate::resolved)
            .collect();
        if let Some(children) = config.delegation.as_ref().filter(|d| d.enabled) {
            reach.push(crate::resolved(&children.children_root));
        }
        if let Some(commands) = config
            .commands
            .as_ref()
            .filter(|c| config.grants_commands() && c.mode() == SandboxMode::Landlock)
        {
            reach.extend(
                commands
                    .writable
                    .iter()
                    .map(|p| crate::resolved(&loaded.config_dir.join(p))),
            );
        }
        // The allowlist makes future tools opt in to this exception. A
        // configured or client-provided MCP server can have write access.
        let read_only = !external_tools
            && config.mcp_servers.is_empty()
            && config.grants.tools.iter().all(|name| {
                matches!(
                    name.as_str(),
                    "read_file"
                        | "list_dir"
                        | "search_files"
                        | crate::tools::READ_BATCH
                        | "session_search"
                        | "session_read"
                        | "task_list"
                )
            });
        let protected_project = self.project.as_ref().filter(|_| !read_only);
        for selected in std::iter::once(&self.root).chain(protected_project) {
            for protected in crate::protected_forms(&loaded.config_dir.join(selected)) {
                if reach
                    .iter()
                    .any(|path| path.starts_with(&protected) || protected.starts_with(path))
                {
                    return Err(bad("profile must be outside workspaces and command writable roots. Project overlap requires read-only file and session tools without MCP"));
                }
            }
        }
        Ok(())
    }

    pub(super) fn load(&self, config_dir: &Path) -> Result<Vec<InstructionSource>, HarnessError> {
        let dir = Dir::open_base(&config_dir.join(&self.root))
            .map_err(|e| bad(format!("cannot open root ({e})")))?;
        let mut files = Files::default();
        match self.format {
            Format::OpenClaw => {
                for name in ["AGENTS.md", "SOUL.md", "TOOLS.md", "IDENTITY.md"] {
                    files.push(&dir, "openclaw", Path::new(name))?;
                }
                if self.private_memory {
                    files.push(&dir, "openclaw", Path::new("USER.md"))?;
                    files.push(&dir, "openclaw", Path::new("MEMORY.md"))?;
                    for date in &self.daily_memory {
                        files.push(&dir, "openclaw", Path::new(&format!("memory/{date}.md")))?;
                    }
                }
                if let Some(event) = self.event {
                    let name = match event {
                        Event::Boot => "BOOT.md",
                        Event::Bootstrap => "BOOTSTRAP.md",
                        Event::Heartbeat => "HEARTBEAT.md",
                    };
                    files.push(&dir, "openclaw", Path::new(name))?;
                }
            }
            Format::Hermes => {
                files.push(&dir, "hermes", Path::new("SOUL.md"))?;
                if self.private_memory {
                    for name in ["memories/USER.md", "memories/MEMORY.md"] {
                        files.push(&dir, "hermes", Path::new(name))?;
                    }
                }
                if let Some(project) = &self.project {
                    let project = Dir::open_base(&config_dir.join(project))
                        .map_err(|e| bad(format!("cannot open project ({e})")))?;
                    files.hermes_project(&project, &self.project_subdir)?;
                }
            }
        }
        let first = files.sources.first_mut().ok_or_else(|| {
            bad("no non-empty context files found in the selected profile or project")
        })?;
        first.text.insert_str(0, "The following profile and project labels identify read-only instruction sources. Resolve file tool paths relative to the workspace root.\n\n");
        Ok(files.sources)
    }
}

#[derive(Default)]
struct Files {
    sources: Vec<InstructionSource>,
    agents_seen: std::collections::HashSet<String>,
    bytes: usize,
}

impl Files {
    /// Missing files are optional. Any existing file we cannot verify is an error.
    fn push(&mut self, dir: &Dir, scope: &str, path: &Path) -> Result<bool, HarnessError> {
        let rel = path
            .to_str()
            .filter(|s| !s.chars().any(char::is_control))
            .ok_or_else(|| bad("invalid context filename"))?;
        let label = format!("{scope}:{rel}");
        let err = |e: io::Error| bad(format!("cannot read {label} ({e})"));
        let file = match dir.open_file(path, libc::O_RDONLY, 0, None) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            other => other.map_err(err)?,
        };
        let meta = file.metadata().map_err(err)?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(bad(format!("{label} must be a single-link regular file")));
        }
        let mut raw = String::new();
        file.take(MAX_INSTRUCTION_FILE + 1)
            .read_to_string(&mut raw)
            .map_err(err)?;
        self.bytes += raw.len();
        if raw.len() as u64 > MAX_INSTRUCTION_FILE || self.bytes > MAX_BYTES {
            return Err(bad(format!(
                "{label} exceeds 64 KiB per file or 256 KiB combined"
            )));
        }
        let text = raw.trim_start_matches('\u{feff}').trim();
        let text = if matches!(
            path.file_name().and_then(|n| n.to_str()),
            Some(".hermes.md" | "HERMES.md")
        ) {
            strip_frontmatter(text)
        } else {
            text
        };
        if text.is_empty() {
            return Ok(false);
        }
        // Hermes skips identical AGENTS files repeated down the directory chain.
        if scope == "hermes-project"
            && path
                .file_name()
                .is_some_and(|n| n == "AGENTS.md" || n == "AGENTS.override.md" || n == "agents.md")
            && !self.agents_seen.insert(sha256_hex(text.as_bytes()))
        {
            return Ok(true);
        }
        self.sources.push(InstructionSource {
            label: label.clone(),
            text: format!("## {label}\n\n{text}"),
            sha256: sha256_hex(raw.as_bytes()),
        });
        Ok(true)
    }

    fn hermes_project(&mut self, project: &Dir, cwd: &Path) -> Result<(), HarnessError> {
        project
            .walk(cwd, None)
            .map_err(|e| bad(format!("cannot open project_subdir ({e})")))?;
        let dirs: Vec<_> = cwd.ancestors().collect();
        let mut load = |path: &Path| self.push(project, "hermes-project", path);
        for dir in &dirs {
            for name in [".hermes.md", "HERMES.md"] {
                if load(&dir.join(name))? {
                    return Ok(());
                }
            }
        }
        let mut found = false;
        for dir in dirs.iter().rev() {
            for name in ["AGENTS.override.md", "AGENTS.md", "agents.md"] {
                if load(&dir.join(name))? {
                    found = true;
                    break;
                }
            }
        }
        if found || load(&cwd.join("CLAUDE.md"))? || load(&cwd.join("claude.md"))? {
            return Ok(());
        }
        load(&cwd.join(".cursorrules"))?;
        let rules = cwd.join(".cursor/rules");
        let mut entries = match project.list_bounded(&rules, MAX_RULE_ENTRIES + 1) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(bad(format!("cannot list .cursor/rules ({e})"))),
        };
        if entries.len() > MAX_RULE_ENTRIES {
            return Err(bad("more than 64 entries in .cursor/rules"));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, _) in entries {
            let path = rules.join(name);
            if path.extension().is_some_and(|ext| ext == "mdc") {
                load(&path)?;
            }
        }
        Ok(())
    }
}

fn strip_frontmatter(text: &str) -> &str {
    let Some(("---" | "---\r", body)) = text.split_once('\n') else {
        return text;
    };
    let mut consumed = 0;
    for line in body.split_inclusive('\n') {
        consumed += line.len();
        if line.trim_end() == "---" {
            return body[consumed..].trim_start();
        }
    }
    text
}
