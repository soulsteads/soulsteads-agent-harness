//! Workboard-specific projections for the A2A boundary. The local session
//! still needs its tool evidence and the worker still needs its lease.
use crate::{config::A2aWorkboardConfig, engine::Engine, journal::Record, policy::ApprovalMode};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use tokio_util::sync::CancellationToken;

const TOOL_SUFFIX: &str = "__workboard_execute";
const REDACTED: &str = "[redacted Workboard lease]";
pub(crate) const VERIFIED: &str = "workboard_delivery_verified";
pub(crate) const NOT_VERIFIED: &str = "workboard_delivery_not_verified";

#[derive(Clone)]
pub(crate) struct Binding {
    tool: String,
    project: String,
    target: Target,
    require_approval: bool,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Target {
    issue_key: String,
    after_revision: i64,
}

impl Target {
    pub(super) fn valid(&self) -> bool {
        self.after_revision > 0
            && self.issue_key.split_once('-').is_some_and(|(project, n)| {
                valid_project(project)
                    && n.bytes().all(|b| b.is_ascii_digit())
                    && !n.starts_with('0')
                    && n.parse::<i64>().is_ok_and(|n| n > 0)
            })
    }
}

pub(crate) fn valid_project(project: &str) -> bool {
    (1..=16).contains(&project.len()) && project.bytes().all(|b| b.is_ascii_uppercase())
}

impl Binding {
    pub(super) fn parse(
        cfg: Option<&A2aWorkboardConfig>,
        metadata: Option<&Value>,
    ) -> Result<Option<Self>, &'static str> {
        let Some(cfg) = cfg else {
            return if metadata.is_none() {
                Ok(None)
            } else {
                Err("this listener is not configured for Workboard-bound tasks")
            };
        };
        let target: Target = metadata.and_then(|v| Target::deserialize(v).ok()).ok_or(
            "message.metadata.soulsteads.workboard must specify issueKey and afterRevision",
        )?;
        if !target.valid() || !target.issue_key.starts_with(&format!("{}-", cfg.project)) {
            return Err("Workboard requires a canonical issue key in the configured project and a positive afterRevision");
        }
        Ok(Some(Self {
            tool: format!("mcp__{}{TOOL_SUFFIX}", cfg.server),
            project: cfg.project.clone(),
            target,
            require_approval: cfg.require_approval,
        }))
    }

    async fn read(&self, engine: &Engine, cancel: &CancellationToken) -> Option<Value> {
        let tool = engine.registry.get(&self.tool)?;
        // Only this fixed read operation is available to the verifier. Neither
        // the prompt nor metadata can choose the server or supply an operation.
        let args = json!({"op":"issue_get","key":self.target.issue_key});
        if engine.policy.authorize_tool(&self.tool).is_err()
            || engine.policy.effective_approval(&self.tool, tool.effect()) != ApprovalMode::Allow
            || tool.precheck(&args).is_err()
        {
            return None;
        }
        let result = tool.call(&args, cancel).await.ok()?;
        let value: Value = first_json(&result.text)?;
        let issue = value.get("issue")?;
        (issue["project"].as_str() == Some(&self.project)
            && issue["key"].as_str() == Some(&self.target.issue_key))
        .then(|| issue.clone())
    }

    pub(super) async fn admit(&self, engine: &Engine, cancel: &CancellationToken) -> bool {
        self.read(engine, cancel)
            .await
            .is_some_and(|issue| issue["revision"].as_i64() == Some(self.target.after_revision))
    }

    pub(crate) async fn verify(&self, engine: &Engine, cancel: &CancellationToken) -> bool {
        let Some(issue) = self.read(engine, cancel).await else {
            return false;
        };
        self.accepts(&issue)
    }

    fn accepts(&self, issue: &Value) -> bool {
        let (Some(revision), Some(submitted)) = (
            issue["revision"].as_i64(),
            issue["submission"]["revision"].as_i64(),
        ) else {
            return false;
        };
        let submission = &issue["submission"];
        let (Some(id), Some(actor)) = (nonempty(&submission["id"]), nonempty(&submission["actor"]))
        else {
            return false;
        };
        if submitted <= self.target.after_revision
            || submitted > revision
            || issue["assignee"].as_str() != Some(actor)
            || !matches!(issue["state"].as_str(), Some("in_review" | "done"))
            || !submission["evidence"].as_array().is_some_and(|entries| {
                (1..=64).contains(&entries.len())
                    && entries.iter().all(|entry| {
                        nonempty(&entry["reference"]).is_some()
                            && nonempty(&entry["summary"]).is_some()
                    })
            })
        {
            return false;
        }
        let review = &issue["review"];
        if self.require_approval || issue["state"] == "done" || !review.is_null() {
            review["approved"].as_bool() == Some(true)
                && review["submission_id"].as_str() == Some(id)
                && nonempty(&review["actor"]).is_some_and(|reviewer| reviewer != actor)
        } else {
            true
        }
    }
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}

fn first_json(text: &str) -> Option<Value> {
    // Workboard returns a compact JSON text block followed here by the
    // equivalent structuredContent. The complete first value is required.
    serde_json::Deserializer::from_str(text)
        .into_iter()
        .next()?
        .ok()
}

#[derive(Default)]
pub(super) struct LeaseOutputFilter {
    values: HashSet<String>,
    incomplete: bool,
}

impl LeaseOutputFilter {
    pub(super) fn from_records(records: &[(u128, Record)]) -> Self {
        let mut filter = Self::default();
        let mut attempts = HashSet::new();
        // Include earlier runs in this context: the model may still have the
        // previous run's Workboard exchanges in its input history.
        for (_, record) in records {
            match record {
                Record::ToolAttempt {
                    name,
                    attempt_id,
                    arguments,
                    ..
                } if name.starts_with("mcp__") && name.ends_with(TOOL_SUFFIX) => {
                    attempts.insert(attempt_id);
                    if let Ok(args) = serde_json::from_str::<Value>(arguments) {
                        filter.add(&args["lease_token"]);
                    }
                }
                Record::ToolResult {
                    attempt_id,
                    status,
                    content,
                    ..
                } if status == "ok" && attempts.contains(attempt_id) => {
                    // The Workboard MCP adapter emits one compact JSON text
                    // item, followed by Harness's structuredContent rendering.
                    // Withhold exported text if the source cannot be inspected.
                    match first_json(content) {
                        Some(value) if value.is_object() || value.is_array() => {
                            filter.collect(&value);
                        }
                        _ => filter.incomplete = true,
                    }
                }
                _ => {}
            }
        }
        filter
    }

    fn add(&mut self, value: &Value) {
        // Workboard mints canonical v4 UUIDs. Untrusted tool arguments must
        // not turn a short arbitrary substring into an output-wide filter.
        if let Some(token) = value.as_str().filter(|s| {
            s.len() == 36
                && uuid::Uuid::parse_str(s).is_ok_and(|id| {
                    id.get_version() == Some(uuid::Version::Random) && id.to_string() == *s
                })
        }) {
            self.values.insert(token.to_owned());
        }
    }

    fn collect(&mut self, value: &Value) {
        match value {
            Value::Object(object) => {
                self.add(&value["lease"]["token"]);
                for field in object.values() {
                    self.collect(field);
                }
            }
            Value::Array(values) => {
                for value in values {
                    self.collect(value);
                }
            }
            _ => {}
        }
    }

    pub(super) fn clean(&self, mut text: String) -> String {
        if self.incomplete {
            return "[text withheld: Workboard lease fields could not be inspected]".into();
        }
        // Only exact previously observed lease UUIDs; not unrelated IDs.
        for value in &self.values {
            text = text.replace(value, REDACTED);
        }
        text
    }
}
