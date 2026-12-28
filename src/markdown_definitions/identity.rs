//! A portable identity is descriptive. Only the operator's Harness
//! configuration may select providers, credentials, tools or workspaces.
use super::{front_matter, metadata, AgentText, InspectionError, Node};
use std::fmt::Write;

const LABELS: &[(&str, &str)] = &[
    ("display_name", "Display name"),
    ("pronouns", "Pronouns"),
    ("emoji", "Emoji"),
    ("role", "Role"),
];
const SECTIONS: &[(&str, &str)] = &[
    ("purpose", "Purpose"),
    ("personality", "Personality"),
    ("communication_style", "Communication style"),
];
const LISTS: &[(&str, &str)] = &[
    ("values", "Values"),
    ("expertise", "Expertise"),
    ("boundaries", "Boundaries"),
];

fn prose(value: &Node) -> Result<&str, InspectionError> {
    value
        .as_str()
        .filter(|s| {
            !s.trim().is_empty()
                && !s
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        })
        .ok_or(InspectionError::Identity)
}

/// Keep the rendering order deterministic across document key order. Only
/// the digest of the original document is stored as the instruction pin.
pub(super) fn parse(raw: &[u8], id: &str) -> Result<AgentText, InspectionError> {
    let text = std::str::from_utf8(raw).map_err(|_| InspectionError::Yaml)?;
    let mut fields = front_matter::parse_yaml(text)?;
    if !matches!(fields.get("version"), Some(Node::One))
        && fields.get("version").and_then(Node::as_str) != Some("1")
    {
        return Err(InspectionError::IdentityVersion);
    }
    fields.remove("version");
    if fields.remove("id").as_ref().and_then(Node::as_str) != Some(id) {
        return Err(InspectionError::NameMismatch);
    }
    let description = metadata(fields.remove("description").as_ref())?.to_owned();
    let mut body = format!("## Agent identity\n\nID: {id}\n");
    let mut display_name = None;
    for &(key, label) in LABELS {
        if let Some(value) = fields.remove(key) {
            let text = metadata(Some(&value))?;
            if key == "display_name" {
                display_name = Some(text.to_owned());
            }
            writeln!(body, "{label}: {text}").unwrap();
        }
    }
    for &(key, label) in SECTIONS {
        if let Some(value) = fields.remove(key) {
            writeln!(body, "\n### {label}\n\n{}", prose(&value)?).unwrap();
        }
    }
    for &(key, label) in LISTS {
        if let Some(value) = fields.remove(key) {
            let Node::Sequence(items) = value else {
                return Err(InspectionError::Identity);
            };
            if !(1..=16).contains(&items.len()) {
                return Err(InspectionError::Identity);
            }
            writeln!(body, "\n### {label}\n").unwrap();
            for item in &items {
                writeln!(body, "- {}", metadata(Some(item))?).unwrap();
            }
        }
    }
    let instructions = fields
        .remove("instructions")
        .ok_or(InspectionError::Identity)?;
    if !fields.is_empty() {
        return Err(InspectionError::Identity);
    }
    body.push_str("\n### Instructions\n\n");
    body.push_str(prose(&instructions)?);
    Ok(AgentText {
        name: id.to_owned(),
        display_name,
        description,
        version: "1",
        body,
    })
}
