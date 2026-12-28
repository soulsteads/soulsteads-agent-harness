//! Operator-selected agent identities, pinned instructions, and the
//! bounded foreground workflow pilot. Markdown does not grant permissions.

mod front_matter;
mod identity;
mod source;
mod workflow;
mod workflow_run;

pub use workflow::{inspect_workflow, WorkflowInspection};
pub use workflow_run::{
    run_durable_workflow, run_workflow, run_workflow_with_gates, workflow_status, DurableWorkflow,
    WorkflowGates, WorkflowRun,
};

use crate::instructions::sha256_hex;
use front_matter::{Mapping, Node};
use serde::Serialize;
use std::path::Path;

const MAX_DEFINITION_BYTES: usize = 16 * 1024;
pub(crate) const TEAMMATES_DIR: &str = "teammates";
const AGENT_BLOCK: &str = "x-soulsteads-agent";

// Diagnostics deliberately contain no underlying IO or parser errors: those
// may contain paths, YAML fragments, or other data not intended for output.
#[derive(Debug, thiserror::Error)]
pub enum InspectionError {
    #[error("role must be 1–64 ASCII characters from a-z, 0-9, underscore or hyphen")]
    Role,
    #[error("cannot open the selected definition as a regular single-link file without following symlinks")]
    Unavailable,
    #[error("definition exceeds 16 KiB")]
    TooLarge,
    #[error("definition or its path changed during inspection")]
    Changed,
    #[error("definition must be UTF-8 with exact front matter delimiters and a nonblank body")]
    Framing,
    #[error("expected one YAML 1.2 mapping with unique string keys and no tags, anchors, aliases or merge keys, within the nesting limit")]
    Yaml,
    #[error("front matter does not match the legacy teammate or v1 Agent schema")]
    Schema,
    #[error("found both AGENT.yaml and AGENT.md. Choose --format yaml or --format markdown during inspection and set format in the definition pin")]
    Ambiguous,
    #[error("AGENT.yaml requires version 1")]
    IdentityVersion,
    #[error("invalid AGENT.yaml fields. Use id, description, instructions and supported identity fields only")]
    Identity,
    #[error("v1 Agent name or id must match its selected role directory")]
    NameMismatch,
    #[error("agent.definition requires a versioned v1 Agent definition")]
    RuntimeVersion,
    #[error("definition does not match the reviewed sha256")]
    DigestMismatch,
    #[error("description, any title and legacy name must be nonblank single-line strings of at most 256 UTF-8 bytes without control characters")]
    Metadata,
    #[error("invalid workflow entry: use version 1 and exactly one of start or nonempty steps")]
    WorkflowEntry,
    #[error("found both WORKFLOW.md and WORKFLOW.yaml. Keep exactly one entry file in the workflow directory")]
    WorkflowAmbiguous,
    #[error("unsupported workflow version; offline inspection supports only v1")]
    WorkflowVersion,
    #[error("invalid workflow step: use id, instructions and requires for an inline step, or requires and exactly one of next or end: true for a linked step")]
    WorkflowStep,
    #[error(
        "invalid step path: use a literal relative path with ID components and a .md basename"
    )]
    StepPath,
    #[error("workflow route contains a cycle")]
    WorkflowCycle,
    #[error("workflow route exceeds 32 steps")]
    WorkflowLength,
    #[error("each workflow step requires 1–8 distinct gate IDs")]
    StepGates,
    #[error("known gates must be distinct IDs")]
    KnownGates,
    #[error("workflow requires an unlisted gate: {0}")]
    UnknownGate(String),
}

#[derive(Serialize)]
pub struct TeammateInspection {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    description: String,
    version: &'static str,
    relative_path: String,
    sha256: String,
    inspection_only: bool,
}

/// The file names are fixed. A role cannot specify a path or another agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum AgentFormat {
    Yaml,
    Markdown,
}

impl AgentFormat {
    pub(crate) fn filename(self) -> &'static str {
        match self {
            Self::Yaml => "AGENT.yaml",
            Self::Markdown => "AGENT.md",
        }
    }
}

struct AgentText {
    name: String,
    display_name: Option<String>,
    description: String,
    version: &'static str,
    body: String,
}

struct Definition {
    format: AgentFormat,
    sha256: String,
    text: AgentText,
}

/// Probe just the two fixed names. An unreadable or linked entry is still
/// present. It must never silently fall through to another parser.
fn choose(root: &Path, role: &str) -> Result<AgentFormat, InspectionError> {
    use AgentFormat::*;
    select_file(
        &root.join(role),
        [(Yaml, Yaml.filename()), (Markdown, Markdown.filename())],
        InspectionError::Ambiguous,
    )
}

/// Count a linked or unreadable entry as present. Never silently try the
/// other format when a definition is unusable.
fn select_file<T>(
    root: &Path,
    [(a, first), (b, second)]: [(T, &str); 2],
    ambiguous: InspectionError,
) -> Result<T, InspectionError> {
    let path = std::path::absolute(root).map_err(|_| InspectionError::Unavailable)?;
    let dir = crate::beneath::Dir::open_base(Path::new("/"))
        .and_then(|base| base.walk(path.strip_prefix("/").expect("absolute path"), None))
        .map_err(|_| InspectionError::Unavailable)?;
    let present = |name: &str| match dir.stat_nofollow(Path::new(name)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(InspectionError::Unavailable),
    };
    match (present(first)?, present(second)?) {
        (true, true) => Err(ambiguous),
        (true, false) => Ok(a),
        (false, true) => Ok(b),
        (false, false) => Err(InspectionError::Unavailable),
    }
}

fn read_agent(
    root: &Path,
    role: &str,
    selected: Option<AgentFormat>,
) -> Result<Definition, InspectionError> {
    if !valid_id(role) {
        return Err(InspectionError::Role);
    }
    let format = match selected {
        Some(format) => format,
        None => choose(root, role)?,
    };
    let relative = Path::new(role).join(format.filename());
    let source = source::Source::read(root, &relative)?;
    let text = match format {
        AgentFormat::Yaml => identity::parse(source.bytes(), role)?,
        AgentFormat::Markdown => {
            let (fields, body) = front_matter::parse(source.bytes())?;
            let metadata = parse_teammate(&fields, role)?;
            AgentText {
                name: metadata.name.to_owned(),
                display_name: None,
                description: metadata.description.to_owned(),
                version: metadata.version,
                body: body.to_owned(),
            }
        }
    };
    let sha256 = sha256_hex(source.bytes());
    source.recheck()?;
    if selected.is_none() && choose(root, role)? != format {
        return Err(InspectionError::Changed);
    }
    Ok(Definition {
        format,
        sha256,
        text,
    })
}

/// Inspect the sole role definition without loading Harness config or state.
pub fn inspect_teammate(root: &Path, role: &str) -> Result<TeammateInspection, InspectionError> {
    inspect_teammate_as(root, role, None)
}

/// Explicit selection is required when both supported names exist.
pub fn inspect_teammate_as(
    root: &Path,
    role: &str,
    selected: Option<AgentFormat>,
) -> Result<TeammateInspection, InspectionError> {
    let def = read_agent(root, role, selected)?;
    Ok(TeammateInspection {
        name: def.text.name,
        display_name: def.text.display_name,
        description: def.text.description,
        version: def.text.version,
        relative_path: format!("{role}/{}", def.format.filename()),
        sha256: def.sha256,
        inspection_only: true,
    })
}

fn load_pinned_agent(
    config_dir: &Path,
    role: &str,
    pin: &crate::config::AgentDefinitionConfig,
) -> Result<Definition, InspectionError> {
    let def = read_agent(&config_dir.join(TEAMMATES_DIR), role, pin.format)?;
    if def.text.version != "1" {
        return Err(InspectionError::RuntimeVersion);
    }
    if def.sha256 != pin.sha256 {
        return Err(InspectionError::DigestMismatch);
    }
    Ok(def)
}

/// Return the selected file name with its verified instructions for the journal label.
pub(crate) fn load_agent_body(
    config_dir: &Path,
    role: &str,
    pin: &crate::config::AgentDefinitionConfig,
) -> Result<(&'static str, String), InspectionError> {
    let def = load_pinned_agent(config_dir, role, pin)?;
    Ok((def.format.filename(), def.text.body))
}

/// A coordinator may use the short description only, never private instructions.
pub(crate) fn load_agent_description(
    config_dir: &Path,
    role: &str,
    pin: &crate::config::AgentDefinitionConfig,
) -> Result<String, InspectionError> {
    Ok(load_pinned_agent(config_dir, role, pin)?.text.description)
}

struct TeammateMetadata<'a> {
    name: &'a str,
    description: &'a str,
    version: &'static str,
}

fn parse_teammate<'a>(
    fields: &'a Mapping,
    role: &'a str,
) -> Result<TeammateMetadata<'a>, InspectionError> {
    // Any marker whatsoever rules out the exact two-field legacy record. A
    // malformed v1 extension cannot fall back to legacy interpretation.
    let (name, version) = if let Some(block) = fields.get(AGENT_BLOCK) {
        if fields.get("type").and_then(Node::as_str) != Some("Agent")
            || fields
                .keys()
                .any(|key| key.starts_with("x-soulsteads-") && key != AGENT_BLOCK)
        {
            return Err(InspectionError::Schema);
        }
        let Node::Mapping(block) = block else {
            return Err(InspectionError::Schema);
        };
        if block.len() != 2 || block.get("version").and_then(Node::as_str) != Some("1") {
            return Err(InspectionError::Schema);
        }
        if block.get("name").and_then(Node::as_str) != Some(role) {
            return Err(InspectionError::NameMismatch);
        }
        if let Some(title) = fields.get("title") {
            metadata(Some(title))?;
        }
        (role, "1")
    } else {
        if fields.len() != 2 || !fields.contains_key("name") || !fields.contains_key("description")
        {
            return Err(InspectionError::Schema);
        }
        // The legacy name is display metadata, not a second path selector.
        (metadata(fields.get("name"))?, "legacy")
    };

    Ok(TeammateMetadata {
        name,
        description: metadata(fields.get("description"))?,
        version,
    })
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

fn metadata(value: Option<&Node>) -> Result<&str, InspectionError> {
    value
        .and_then(Node::as_str)
        .filter(|s| {
            s.len() <= 256
                && !s.trim().is_empty()
                && !s
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        })
        .ok_or(InspectionError::Metadata)
}
