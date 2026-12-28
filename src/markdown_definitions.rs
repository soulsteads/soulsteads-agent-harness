//! Operator-selected Markdown inspection, pinned Agent instructions, and the
//! bounded foreground workflow pilot. Markdown does not grant permissions.

mod front_matter;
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
const AGENT_FILE: &str = "AGENT.md";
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
    #[error("front matter must be one YAML 1.2 mapping with unique string keys and no tags, anchors, aliases or merge keys, within the nesting limit")]
    Yaml,
    #[error("front matter does not match the legacy teammate or v1 Agent schema")]
    Schema,
    #[error("v1 Agent name must match its selected role directory")]
    NameMismatch,
    #[error("agent.definition requires a versioned v1 Agent definition")]
    RuntimeVersion,
    #[error("definition does not match the reviewed sha256")]
    DigestMismatch,
    #[error("description, any title and legacy name must be nonblank single-line strings of at most 256 UTF-8 bytes without control characters")]
    Metadata,
    #[error("invalid workflow entry: expected a Workflow and an exact version/start block")]
    WorkflowEntry,
    #[error("unsupported workflow version; offline inspection supports only v1")]
    WorkflowVersion,
    #[error("invalid workflow step: expected a Workflow Step with requires and exactly one of next or end: true")]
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
    description: String,
    version: &'static str,
    relative_path: String,
    sha256: String,
    inspection_only: bool,
}

/// Inspect exactly `<root>/<role>/AGENT.md`, without loading Harness config or
/// state. Successful metadata refers to the exact bytes read and rechecked,
/// not a guarantee that the source will stay unchanged or is safe to run.
pub fn inspect_teammate(root: &Path, role: &str) -> Result<TeammateInspection, InspectionError> {
    if !valid_id(role) {
        return Err(InspectionError::Role);
    }
    let relative_path = format!("{role}/{AGENT_FILE}");
    let source = source::Source::read(root, Path::new(&relative_path))?;
    let (fields, _) = front_matter::parse(source.bytes())?;
    let parsed = parse_teammate(&fields, role)?;
    let inspection = TeammateInspection {
        name: parsed.name.to_owned(),
        description: parsed.description.to_owned(),
        version: parsed.version,
        relative_path,
        sha256: sha256_hex(source.bytes()),
        inspection_only: true,
    };
    source.recheck()?;
    Ok(inspection)
}

/// Load only the original body, from the exact worker path named by operator
/// configuration. Admit the entire raw document before releasing the body.
pub(crate) fn load_agent_body(
    config_dir: &Path,
    role: &str,
    reviewed_sha256: &str,
) -> Result<String, InspectionError> {
    load_pinned_agent_text(config_dir, role, reviewed_sha256, |_, body| body.to_owned())
}

/// Load only the reviewed description for a coordinator's routing hint.
pub(crate) fn load_agent_description(
    config_dir: &Path,
    role: &str,
    reviewed_sha256: &str,
) -> Result<String, InspectionError> {
    load_pinned_agent_text(config_dir, role, reviewed_sha256, |metadata, _| {
        metadata.description.to_owned()
    })
}

fn load_pinned_agent_text(
    config_dir: &Path,
    role: &str,
    reviewed_sha256: &str,
    project: impl FnOnce(&TeammateMetadata<'_>, &str) -> String,
) -> Result<String, InspectionError> {
    if !valid_id(role) {
        return Err(InspectionError::Role);
    }
    let root = if config_dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        config_dir
    };
    let relative = Path::new(TEAMMATES_DIR).join(role).join(AGENT_FILE);
    let source = source::Source::read(root, &relative)?;
    let (fields, body) = front_matter::parse(source.bytes())?;
    let parsed = parse_teammate(&fields, role)?;
    if parsed.version != "1" {
        return Err(InspectionError::RuntimeVersion);
    }
    if sha256_hex(source.bytes()) != reviewed_sha256 {
        return Err(InspectionError::DigestMismatch);
    }
    let text = project(&parsed, body);
    source.recheck()?;
    Ok(text)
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
