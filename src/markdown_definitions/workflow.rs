use super::{
    front_matter::{self, Mapping, Node},
    metadata,
    source::{ReadSet, Source},
    valid_id, InspectionError,
};
use crate::instructions::sha256_hex;
use serde::Serialize;
use std::{collections::BTreeSet, path::Path};

const MARKDOWN: &str = "WORKFLOW.md";
const YAML: &str = "WORKFLOW.yaml";

fn entry_name(root: &Path) -> Result<&'static str, InspectionError> {
    super::select_file(
        root,
        [(MARKDOWN, MARKDOWN), (YAML, YAML)],
        InspectionError::WorkflowAmbiguous,
    )
}
pub(super) const MAX_STEPS: usize = 32;
pub(super) const MAX_STEP_GATES: usize = 8;

#[derive(Serialize)]
pub struct WorkflowInspection {
    inspection_only: bool,
    version: &'static str,
    relative_path: &'static str,
    sha256: String,
    pub(super) route_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    pub(super) steps: Vec<StepInspection>,
}

#[derive(Serialize)]
pub(super) struct StepInspection {
    pub(super) relative_path: String,
    pub(super) sha256: String,
    pub(super) requires: Vec<String>,
    #[serde(skip)]
    pub(super) body: String,
}

/// Inspect one explicitly selected workflow. `known_gates` is only a list of
/// names to check the document against. It cannot bind or run any verifier.
pub fn inspect_workflow(
    root: &Path,
    known_gates: &[String],
) -> Result<WorkflowInspection, InspectionError> {
    let mut known = BTreeSet::new();
    for gate in known_gates {
        if !valid_id(gate) || !known.insert(gate.as_str()) {
            return Err(InspectionError::KnownGates);
        }
    }

    let mut readers = ReadSet::default();
    let name = entry_name(root)?;
    let entry = Source::read_with(root, Path::new(name), &mut readers)?;
    let fields = if name == YAML {
        let text = std::str::from_utf8(entry.bytes()).map_err(|_| InspectionError::Yaml)?;
        front_matter::parse_yaml(text)?
    } else {
        front_matter::parse(entry.bytes())?.0
    };
    let title = fields
        .get("title")
        .map(|value| metadata(Some(value)).map(str::to_owned))
        .transpose()?;
    let mut sources = vec![entry];
    let steps = match plan(&fields, name)? {
        Plan::Linked(path) => {
            linked_steps(root, path.to_owned(), &mut sources, &mut readers, &known)?
        }
        Plan::Inline(items) => inline_steps(name, items, &known)?,
    };
    let sha256 = sha256_hex(sources[0].bytes());
    // Recheck every reachable file by identity and bytes after traversing the
    // full route. This is not a transaction or a future execution grant.
    for source in &sources {
        source.recheck()?;
    }
    if entry_name(root)? != name {
        return Err(InspectionError::Changed);
    }
    // Validated paths and hex digests cannot contain NUL. Use traversal order
    // and exclude the absolute root so the same snapshot has the same digest.
    // Preserve every existing Markdown pin. YAML entries have their own
    // domain so changing the chosen format requires another review.
    let mut route = if name == YAML {
        format!("soulsteads-workflow-yaml-route-v1\0{sha256}\0")
    } else {
        format!("soulsteads-workflow-route-v1\0{sha256}\0")
    };
    for step in &steps {
        use std::fmt::Write;
        write!(route, "{}\0{}\0", step.relative_path, step.sha256).unwrap();
    }
    Ok(WorkflowInspection {
        inspection_only: true,
        version: "1",
        relative_path: name,
        sha256,
        route_sha256: sha256_hex(route.as_bytes()),
        title,
        steps,
    })
}

enum Plan<'a> {
    Linked(&'a str),
    Inline(&'a [Node]),
}

/// A portable entry has the same keys in YAML and Markdown front matter.
/// Retain the original namespaced Markdown extension and its quoted version.
fn plan<'a>(fields: &'a Mapping, name: &str) -> Result<Plan<'a>, InspectionError> {
    use InspectionError::{WorkflowEntry, WorkflowVersion};
    if name == MARKDOWN && fields.contains_key("type") {
        let entry = block(fields, "Workflow", "x-soulsteads-workflow").ok_or(WorkflowEntry)?;
        if entry.len() != 2 {
            return Err(WorkflowEntry);
        }
        match entry.get("version").and_then(Node::as_str) {
            Some("1") => {}
            Some(_) => return Err(WorkflowVersion),
            None => return Err(WorkflowEntry),
        }
        return link(
            entry
                .get("start")
                .and_then(Node::as_str)
                .ok_or(WorkflowEntry)?,
        )
        .map(Plan::Linked);
    }
    if fields.keys().any(|k| {
        !matches!(
            k.as_str(),
            "version" | "title" | "description" | "steps" | "start"
        )
    }) {
        return Err(WorkflowEntry);
    }
    if let Some(description) = fields.get("description") {
        metadata(Some(description))?;
    }
    match fields.get("version") {
        Some(Node::One) => {}
        Some(Node::Text(v)) if v == "1" => {}
        Some(_) => return Err(WorkflowVersion),
        None => return Err(WorkflowEntry),
    }
    match (fields.get("start"), fields.get("steps")) {
        (Some(Node::Text(path)), None) => link(path).map(Plan::Linked),
        (None, Some(Node::Sequence(items))) if !items.is_empty() => Ok(Plan::Inline(items)),
        _ => Err(WorkflowEntry),
    }
}

fn inline_steps(
    name: &str,
    items: &[Node],
    known: &BTreeSet<&str>,
) -> Result<Vec<StepInspection>, InspectionError> {
    use InspectionError::WorkflowStep;
    if items.len() > MAX_STEPS {
        return Err(InspectionError::WorkflowLength);
    }
    let mut ids = BTreeSet::new();
    let mut steps = Vec::with_capacity(items.len());
    for item in items {
        let Node::Mapping(step) = item else {
            return Err(WorkflowStep);
        };
        if step.len() != 3 {
            return Err(WorkflowStep);
        }
        let id = step
            .get("id")
            .and_then(Node::as_str)
            .filter(|id| valid_id(id) && ids.insert(*id))
            .ok_or(WorkflowStep)?;
        let body = step
            .get("instructions")
            .and_then(Node::as_str)
            .filter(|s| {
                !s.trim().is_empty()
                    && !s
                        .chars()
                        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            })
            .ok_or(WorkflowStep)?;
        steps.push(StepInspection {
            relative_path: format!("{name}#{id}"),
            sha256: sha256_hex(body.as_bytes()),
            requires: read_gates(step, known)?,
            body: body.to_owned(),
        });
    }
    Ok(steps)
}

fn linked_steps(
    root: &Path,
    mut path: String,
    sources: &mut Vec<Source>,
    readers: &mut ReadSet,
    known: &BTreeSet<&str>,
) -> Result<Vec<StepInspection>, InspectionError> {
    let mut visited = BTreeSet::new();
    let mut steps = Vec::new();
    loop {
        if !visited.insert(path.clone()) {
            return Err(InspectionError::WorkflowCycle);
        }
        if steps.len() == MAX_STEPS {
            return Err(InspectionError::WorkflowLength);
        }
        let source = Source::read_with(root, Path::new(&path), readers)?;
        let (requires, next, body) = read_step(source.bytes(), known)?;
        let next_path = next.map(|target| match path.rsplit_once('/') {
            Some((parent, _)) => format!("{parent}/{target}"),
            None => target,
        });
        steps.push(StepInspection {
            relative_path: path,
            sha256: sha256_hex(source.bytes()),
            requires,
            body: body.to_owned(),
        });
        sources.push(source);
        match next_path {
            Some(next_path) => path = next_path,
            None => break,
        }
    }
    Ok(steps)
}

fn block<'a>(fields: &'a Mapping, kind: &str, extension: &str) -> Option<&'a Mapping> {
    if fields.get("type").and_then(Node::as_str) != Some(kind)
        || fields
            .keys()
            .any(|key| key.starts_with("x-soulsteads-") && key != extension)
    {
        return None;
    }
    for key in ["title", "description"] {
        if let Some(value) = fields.get(key) {
            metadata(Some(value)).ok()?;
        }
    }
    match fields.get(extension) {
        Some(Node::Mapping(block)) => Some(block),
        _ => None,
    }
}

fn link(path: &str) -> Result<&str, InspectionError> {
    let path = path.strip_prefix("./").unwrap_or(path);
    let mut components = path.split('/').peekable();
    while let Some(component) = components.next() {
        let id = if components.peek().is_none() {
            component
                .strip_suffix(".md")
                .ok_or(InspectionError::StepPath)?
        } else {
            component
        };
        if !valid_id(id) {
            return Err(InspectionError::StepPath);
        }
    }
    Ok(path)
}

fn read_step<'a>(
    raw: &'a [u8],
    known: &BTreeSet<&str>,
) -> Result<(Vec<String>, Option<String>, &'a str), InspectionError> {
    let (fields, body) = front_matter::parse(raw)?;
    let block = if fields.contains_key("type") {
        block(&fields, "Workflow Step", "x-soulsteads-step").ok_or(InspectionError::WorkflowStep)?
    } else {
        &fields
    };
    if block.len() != 2 {
        return Err(InspectionError::WorkflowStep);
    }
    let next = match (block.get("next"), block.get("end")) {
        (Some(Node::Text(path)), None) => Some(link(path)?.to_owned()),
        (None, Some(Node::True)) => None,
        _ => return Err(InspectionError::WorkflowStep),
    };
    Ok((read_gates(block, known)?, next, body))
}

fn read_gates(block: &Mapping, known: &BTreeSet<&str>) -> Result<Vec<String>, InspectionError> {
    let Some(Node::Sequence(gates)) = block.get("requires") else {
        return Err(InspectionError::StepGates);
    };
    if !(1..=MAX_STEP_GATES).contains(&gates.len()) {
        return Err(InspectionError::StepGates);
    }
    let mut used = BTreeSet::new();
    let mut requires = Vec::with_capacity(gates.len());
    for gate in gates {
        let gate = gate
            .as_str()
            .filter(|gate| valid_id(gate))
            .ok_or(InspectionError::StepGates)?;
        if !used.insert(gate) {
            return Err(InspectionError::StepGates);
        }
        if !known.contains(gate) {
            return Err(InspectionError::UnknownGate(gate.to_owned()));
        }
        requires.push(gate.to_owned());
    }
    Ok(requires)
}
