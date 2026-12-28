use super::{
    front_matter::{self, Mapping, Node},
    metadata,
    source::{ReadSet, Source},
    valid_id, InspectionError,
};
use crate::instructions::sha256_hex;
use serde::Serialize;
use std::{collections::BTreeSet, path::Path};

const ENTRY: &str = "WORKFLOW.md";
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
    let entry = Source::read_with(root, Path::new(ENTRY), &mut readers)?;
    let (fields, _) = front_matter::parse(entry.bytes())?;
    let block = block(&fields, "Workflow", "x-soulsteads-workflow")
        .ok_or(InspectionError::WorkflowEntry)?;
    if block.len() != 2 {
        return Err(InspectionError::WorkflowEntry);
    }
    match block.get("version").and_then(Node::as_str) {
        Some("1") => {}
        Some(_) => return Err(InspectionError::WorkflowVersion),
        None => return Err(InspectionError::WorkflowEntry),
    }
    let title = fields
        .get("title")
        .map(|value| metadata(Some(value)).map(str::to_owned))
        .transpose()?;
    let mut path = link(
        block
            .get("start")
            .and_then(Node::as_str)
            .ok_or(InspectionError::WorkflowEntry)?,
    )?
    .to_owned();
    let mut visited = BTreeSet::new();
    let mut sources = vec![entry];
    let mut steps = Vec::new();
    loop {
        if !visited.insert(path.clone()) {
            return Err(InspectionError::WorkflowCycle);
        }
        if steps.len() == MAX_STEPS {
            return Err(InspectionError::WorkflowLength);
        }
        let source = Source::read_with(root, Path::new(&path), &mut readers)?;
        let (requires, next, body) = read_step(source.bytes(), &known)?;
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
    let sha256 = sha256_hex(sources[0].bytes());
    // Recheck every reachable file by identity and bytes after traversing the
    // full route. This is not a transaction or a future execution grant.
    for source in &sources {
        source.recheck()?;
    }
    // Validated paths and hex digests cannot contain NUL. Use traversal order
    // and exclude the absolute root so the same snapshot has the same digest.
    let mut route = format!("soulsteads-workflow-route-v1\0{sha256}\0");
    for step in &steps {
        use std::fmt::Write;
        write!(route, "{}\0{}\0", step.relative_path, step.sha256).unwrap();
    }
    Ok(WorkflowInspection {
        inspection_only: true,
        version: "1",
        relative_path: ENTRY,
        sha256,
        route_sha256: sha256_hex(route.as_bytes()),
        title,
        steps,
    })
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
    let block = block(&fields, "Workflow Step", "x-soulsteads-step")
        .ok_or(InspectionError::WorkflowStep)?;
    if block.len() != 2 {
        return Err(InspectionError::WorkflowStep);
    }
    let next = match (block.get("next"), block.get("end")) {
        (Some(Node::Text(path)), None) => Some(link(path)?.to_owned()),
        (None, Some(Node::True)) => None,
        _ => return Err(InspectionError::WorkflowStep),
    };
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
    Ok((requires, next, body))
}
