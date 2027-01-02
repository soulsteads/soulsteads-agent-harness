//! Advisory only. No profiles, credentials or session journals are loaded here.
use crate::{local_decision, strict_json};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashSet, io::Read, process::ExitCode, time::Duration};

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Capability {
    StructuredOutput,
    ToolUse,
    McpTools,
    SessionCorrelation,
    Browser,
}

#[derive(Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum Complexity {
    Routine,
    Standard,
    Difficult,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Profile,
    Plan,
    Diagnose,
    Review,
    Retest,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    id: String,
    revision: String,
    available: bool,
    local_only: bool,
    capabilities: Vec<Capability>,
    complexity: Complexity,
    cost_micros: u64,
    latency_ms: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    id: String,
    revision: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    stage: Stage,
    complexity: Complexity,
    required: Vec<Capability>,
    budget_micros: u64,
    #[serde(default)]
    allow_cloud: bool,
    manual: Option<String>,
    pin: Option<Pin>,
    profiles: Vec<Profile>,
}

fn identifier(s: &str) -> bool {
    (1..=80).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl Request {
    fn exclusion(&self, p: &Profile) -> Option<&'static str> {
        if !p.available {
            Some("unavailable")
        } else if !self.allow_cloud && !p.local_only {
            Some("privacy")
        } else if self.required.iter().any(|c| !p.capabilities.contains(c)) {
            Some("capability")
        } else if p.complexity < self.complexity {
            Some("complexity")
        } else if p.cost_micros > self.budget_micros {
            Some("budget")
        } else if self
            .pin
            .as_ref()
            .is_some_and(|pin| pin.id != p.id || pin.revision != p.revision)
        {
            Some("session_pin")
        } else {
            None
        }
    }

    async fn evaluate(&self, port: Option<u16>) -> Result<Value, ()> {
        let mut ids = HashSet::new();
        if self.profiles.len() > 12
            || self.manual.as_deref().is_some_and(|s| !identifier(s))
            || self
                .pin
                .as_ref()
                .is_some_and(|p| !identifier(&p.id) || !identifier(&p.revision))
        {
            return Err(());
        }
        let mut eligible = vec![];
        let mut excluded = vec![];
        for p in &self.profiles {
            if !identifier(&p.id) || !identifier(&p.revision) || !ids.insert(&p.id) {
                return Err(());
            }
            if let Some(reason) = self.exclusion(p) {
                excluded.push(json!({"id":p.id,"reason":reason}));
            } else {
                eligible.push(p);
            }
        }
        eligible.sort_by_key(|p| (p.cost_micros, p.latency_ms, &p.id));
        let baseline = eligible.first().copied();
        let mut confidence = None;
        let (pick, reason) = if let Some(id) = &self.manual {
            match eligible.iter().copied().find(|p| p.id == *id) {
                Some(p) => (Some(p), "manual"),
                None => (None, "manual_blocked"),
            }
        } else if self.pin.is_some() {
            (
                baseline,
                if baseline.is_some() {
                    "pinned"
                } else {
                    "pin_blocked"
                },
            )
        } else if eligible.is_empty() {
            (None, "no_eligible_profile")
        } else if eligible.len() == 1 {
            (baseline, "only_eligible")
        } else if let Some(port) = port {
            // The local model sees categorical and numeric features only.
            let state = json!({"stage":self.stage,"complexity":self.complexity,
                "objective":"Prefer a capable, economical, fast backend for this stage"})
            .to_string();
            let descriptions: Vec<_> = eligible
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    (
                        format!("p{i}"),
                        json!({"local_only":p.local_only,"complexity":p.complexity,
                    "cost_micros":p.cost_micros,"latency_ms":p.latency_ms})
                        .to_string(),
                    )
                })
                .collect();
            let choices: Vec<_> = descriptions
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            soulsteads_harness::tls::ensure_provider();
            match local_decision::choose(port, &state, &choices, Duration::from_secs(3)).await {
                Ok(decision) => {
                    confidence = Some(decision.confidence);
                    let selected = choices
                        .iter()
                        .position(|(key, _)| Some(*key) == decision.choice.as_deref());
                    match selected {
                        Some(i) => (Some(eligible[i]), "vela"),
                        None => (None, "abstained"),
                    }
                }
                Err(_) => (None, "decision_unavailable"),
            }
        } else {
            (baseline, "cost_then_latency")
        };
        Ok(
            json!({"version":1,"mode":"shadow","stage":self.stage,"reason":reason,
          "recommendation":pick.map(|p|json!({"id":p.id,"revision":p.revision})),
          "baseline":baseline.map(|p|&p.id),"confidence":confidence,
          "eligible":eligible,"excluded":excluded}),
        )
    }
}

async fn evaluate(bytes: &[u8], port: Option<u16>) -> Result<Value, ()> {
    let obj = strict_json::parse_object(bytes).map_err(|_| ())?;
    let request: Request = serde_json::from_value(Value::Object(obj.into_map())).map_err(|_| ())?;
    request.evaluate(port).await
}

pub(super) async fn run(port: Option<u16>) -> ExitCode {
    let mut bytes = Vec::new();
    if std::io::stdin().take(65537).read_to_end(&mut bytes).is_ok() && bytes.len() <= 65536 {
        if let Ok(output) = evaluate(&bytes, port).await {
            println!("{output}");
            return ExitCode::SUCCESS;
        }
    }
    eprintln!("Invalid backend shadow request. Check the schema, limit of 12 profiles and 64 KiB input bound.");
    ExitCode::FAILURE
}
