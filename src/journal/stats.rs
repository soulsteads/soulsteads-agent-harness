//! Aggregate bounded local journal evidence without exporting conversation data.
use super::{valid_session_id, Record, SessionStore};
use crate::{
    error::HarnessError,
    provider::{safe_served_model, UsageDetails},
    usage::{compaction_response_tokens, ModelFailureCoverage, RunUsageCoverage, Totals},
};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const DIRECTORY_ENTRIES: usize = 16_384;
const SCAN_BYTES: u64 = 256 * 1024 * 1024;

pub struct Options<'a> {
    pub project: Option<&'a Path>,
    pub all_projects: bool,
    pub from_ms: Option<u128>,
    pub through_ms: u128,
    pub models: bool,
    pub tools: bool,
    pub limit: usize,
}

#[derive(Default, Serialize)]
pub struct Coverage {
    pub journals_seen: usize,
    pub skipped_live: usize,
    pub skipped_unreadable: usize,
    pub scan_limited: bool,
}

#[derive(Default, Serialize)]
pub struct ToolCounts {
    pub attempts: usize,
    pub ok: usize,
    pub error: usize,
    pub cancelled: usize,
    pub uncertain: usize,
    pub missing_result: usize,
    pub other_result: usize,
}

impl ToolCounts {
    fn record(&mut self, status: Option<&str>) {
        self.attempts += 1;
        match status {
            Some("ok") => self.ok += 1,
            Some("error") => self.error += 1,
            Some("cancelled") => self.cancelled += 1,
            Some("uncertain") => self.uncertain += 1,
            Some(_) => self.other_result += 1,
            None => self.missing_result += 1,
        }
    }
}

#[derive(Serialize)]
pub struct ModelRow {
    pub served_model: Option<String>,
    #[serde(flatten)]
    pub usage: Totals,
}

#[derive(Serialize)]
pub struct ToolRow {
    pub tool: Option<String>,
    #[serde(flatten)]
    pub counts: ToolCounts,
}

#[derive(Default, Serialize)]
pub struct ApprovalWaits {
    pub requests: usize,
    pub measured: usize,
    pub total_ms: Option<u128>,
    pub longest_ms: Option<u128>,
}

impl ApprovalWaits {
    fn session(&mut self, records: &[(u128, Record)], selected: impl Fn(u128) -> bool) {
        // Match in journal order before applying the reporting window. Repeated
        // observations cannot make a request or decision look newer than it was.
        // Never infer a wait from a policy denial without a preceding request.
        let mut requests = BTreeMap::new();
        for (ts, record) in records {
            match record {
                Record::ApprovalRequested {
                    run_id,
                    attempt_id,
                    check_id,
                    ..
                } => {
                    if let std::collections::btree_map::Entry::Vacant(entry) =
                        requests.entry((run_id, attempt_id, check_id))
                    {
                        let in_window = selected(*ts);
                        entry.insert(in_window.then_some(*ts));
                        if in_window {
                            self.requests += 1;
                        }
                    }
                }
                Record::ApprovalDecision {
                    run_id,
                    attempt_id,
                    check_id,
                    ..
                } => {
                    // Consume the first decision even if its timestamp falls
                    // outside the window or backwards. A duplicate cannot
                    // turn that unmeasured pair into a valid duration.
                    if let Some(wait) = requests
                        .get_mut(&(run_id, attempt_id, check_id))
                        .and_then(Option::take)
                        .filter(|_| selected(*ts))
                        .and_then(|start| ts.checked_sub(start))
                    {
                        self.measured += 1;
                        self.total_ms = Some(self.total_ms.unwrap_or(0).saturating_add(wait));
                        self.longest_ms = Some(self.longest_ms.unwrap_or(0).max(wait));
                    }
                }
                _ => {}
            }
        }
    }
}

#[derive(Default, Serialize)]
pub struct Report {
    pub from_ms: Option<u128>,
    pub through_ms: u128,
    pub all_projects: bool,
    pub coverage: Coverage,
    pub sessions: usize,
    pub runs_started: usize,
    pub runs_finished: usize,
    pub runs_with_unknown_usage_tail: usize,
    pub provider_failures_without_usage: usize,
    pub unfinished_compaction_reservations: usize,
    pub compactions_without_decoded_response: usize,
    pub usage: Totals,
    pub tool_counts: ToolCounts,
    pub approval_waits: ApprovalWaits,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<ModelRow>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolRow>>,
    #[serde(skip_serializing_if = "is_zero")]
    pub omitted_model_groups: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub omitted_tool_groups: usize,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

type Groups<T> = BTreeMap<Option<String>, T>;

#[derive(Default)]
struct Aggregate {
    report: Report,
    models: Groups<Totals>,
    tools: Groups<ToolCounts>,
}

struct ObservedUsage<'a> {
    model: Option<&'a str>,
    input: Option<u64>,
    output: Option<u64>,
    details: UsageDetails,
}

impl Aggregate {
    fn usage(&mut self, usage: ObservedUsage<'_>, breakdown: bool) {
        let sum = |total: &mut Totals| total.record_usage(usage.input, usage.output, usage.details);
        sum(&mut self.report.usage);
        if breakdown {
            let key = usage.model.and_then(|model| safe_served_model(model, None));
            sum(self.models.entry(key).or_default());
        }
    }

    fn session(&mut self, records: &[(u128, Record)], options: &Options<'_>) {
        let by_time =
            |ts| options.from_ms.is_none_or(|from| ts >= from) && ts <= options.through_ms;
        let observed = records
            .iter()
            .filter(|(ts, _)| *ts <= options.through_ms)
            .map(|(_, record)| record);
        let selected = records
            .iter()
            .filter(|(ts, _)| by_time(*ts))
            .map(|(_, record)| record);
        if selected.clone().next().is_none() {
            return;
        }
        self.report.sessions += 1;
        self.report.approval_waits.session(records, by_time);
        let (_, failures) = ModelFailureCoverage::session_and_runs(observed.clone());
        let completed_compactions: BTreeSet<_> = observed
            .clone()
            .filter_map(|record| match record {
                Record::CompactionFinished { result } => Some(result.id.as_str()),
                _ => None,
            })
            .collect();
        let results: BTreeMap<_, _> = observed
            .filter_map(|record| match record {
                Record::ToolResult {
                    run_id,
                    attempt_id,
                    status,
                    ..
                } => Some(((run_id.as_str(), attempt_id.as_str()), status.as_str())),
                _ => None,
            })
            .collect();
        self.report.runs_with_unknown_usage_tail += RunUsageCoverage::by_run(selected.clone())
            .values()
            .filter(|run| run.unknown_tail)
            .count();

        for record in selected {
            match record {
                Record::RunStarted { .. } => self.report.runs_started += 1,
                Record::RunFinished { run_id, .. } => {
                    self.report.runs_finished += 1;
                    self.report.provider_failures_without_usage += failures
                        .get(run_id.as_str())
                        .map_or(0, |f| f.terminal_provider_failures_without_usage_record);
                }
                Record::ModelUsage {
                    served_model,
                    prompt_tokens,
                    completion_tokens,
                    details,
                    ..
                } => {
                    self.usage(
                        ObservedUsage {
                            model: served_model.as_deref(),
                            input: *prompt_tokens,
                            output: *completion_tokens,
                            details: *details,
                        },
                        options.models,
                    );
                }
                Record::CompactionFinished { result } => {
                    if let Some((input, output)) = compaction_response_tokens(result) {
                        self.usage(
                            ObservedUsage {
                                model: result.served_model.as_deref(),
                                input,
                                output,
                                details: UsageDetails::default(),
                            },
                            options.models,
                        );
                    } else {
                        self.report.compactions_without_decoded_response += 1;
                    }
                }
                Record::CompactionStarted { request }
                    if !completed_compactions.contains(request.id.as_str()) =>
                {
                    self.report.unfinished_compaction_reservations += 1;
                }
                Record::ToolAttempt {
                    run_id,
                    attempt_id,
                    name,
                    ..
                } => {
                    let status = results
                        .get(&(run_id.as_str(), attempt_id.as_str()))
                        .copied();
                    self.report.tool_counts.record(status);
                    if options.tools {
                        let name = safe_served_model(name, None);
                        self.tools.entry(name).or_default().record(status);
                    }
                }
                // Fork history and delegation mirrors represent work already
                // accounted for in the original or owning journal.
                _ => {}
            }
        }
    }

    fn finish(mut self, options: &Options<'_>) -> Report {
        if options.models {
            let mut models: Vec<_> = self
                .models
                .into_iter()
                .map(|(served_model, usage)| ModelRow {
                    served_model,
                    usage,
                })
                .collect();
            models.sort_by(|a, b| {
                b.usage
                    .requests
                    .cmp(&a.usage.requests)
                    .then_with(|| a.served_model.cmp(&b.served_model))
            });
            self.report.omitted_model_groups = models.len().saturating_sub(options.limit);
            models.truncate(options.limit);
            self.report.models = Some(models);
        }
        if options.tools {
            let mut tools: Vec<_> = self
                .tools
                .into_iter()
                .map(|(tool, counts)| ToolRow { tool, counts })
                .collect();
            tools.sort_by(|a, b| {
                b.counts
                    .attempts
                    .cmp(&a.counts.attempts)
                    .then_with(|| a.tool.cmp(&b.tool))
            });
            self.report.omitted_tool_groups = tools.len().saturating_sub(options.limit);
            tools.truncate(options.limit);
            self.report.tools = Some(tools);
        }
        self.report
    }
}

pub fn collect(store: &SessionStore, options: &Options<'_>) -> Result<Report, HarnessError> {
    let mut aggregate = Aggregate {
        report: Report {
            from_ms: options.from_ms,
            through_ms: options.through_ms,
            all_projects: options.all_projects,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut names =
        match crate::private::list_names_bounded(&store.home, &store.dir, DIRECTORY_ENTRIES + 1) {
            Ok(names) => names,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
    aggregate.report.coverage.scan_limited = names.len() > DIRECTORY_ENTRIES;
    names.truncate(DIRECTORY_ENTRIES);
    names.sort_unstable();
    let mut bytes_left = SCAN_BYTES;
    for id in names
        .iter()
        .filter_map(|name| name.strip_suffix(".jsonl"))
        .filter(|id| valid_session_id(id))
    {
        if bytes_left == 0 {
            aggregate.report.coverage.scan_limited = true;
            break;
        }
        aggregate.report.coverage.journals_seen += 1;
        // Skip live writers early so long active runs cannot consume the read budget.
        let snapshot = match store.writer_live(id) {
            Ok(false) => store.display_snapshot_with_budget(id, &mut bytes_left),
            Ok(true) => {
                aggregate.report.coverage.skipped_live += 1;
                continue;
            }
            Err(error) => Err(error),
        };
        let snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(_) => {
                aggregate.report.coverage.skipped_unreadable += 1;
                continue;
            }
        };
        if snapshot.writer_live {
            aggregate.report.coverage.skipped_live += 1;
            continue;
        }
        if snapshot.state.torn_tail.is_some() || snapshot.state.unterminated_tail {
            aggregate.report.coverage.skipped_unreadable += 1;
            continue;
        }
        if options.all_projects || snapshot.state.project() == options.project {
            aggregate.session(&snapshot.records, options);
        }
    }
    aggregate.report.coverage.scan_limited |= bytes_left == 0;
    Ok(aggregate.finish(options))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_waits_reject_duplicate_unpaired_and_backwards_samples() {
        let request = |id: &str| Record::ApprovalRequested {
            run_id: "run".into(),
            attempt_id: id.into(),
            effect: "write".into(),
            check_id: None,
        };
        let decision = |id: &str| Record::ApprovalDecision {
            run_id: "run".into(),
            attempt_id: id.into(),
            check_id: None,
            call_id: "call".into(),
            tool: "write".into(),
            decision: "allow".into(),
            source: "test".into(),
            reason: None,
        };
        let mut waits = ApprovalWaits::default();
        waits.session(
            &[
                (0, request("before")),
                (1, decision("before")),
                (2, request("clock")),
                (1, decision("clock")),
                (3, request("unfinished")),
                (11, decision("unfinished")),
                (4, decision("policy")),
                (0, request("duplicated_before")),
                (5, request("duplicated_before")),
                (7, decision("duplicated_before")),
                (6, request("decided_after")),
                (12, decision("decided_after")),
                (8, decision("decided_after")),
                (9, request("decided_backwards")),
                (0, decision("decided_backwards")),
                (10, decision("decided_backwards")),
            ],
            |ts| (1..=10).contains(&ts),
        );
        assert_eq!(
            (waits.requests, waits.measured, waits.total_ms),
            (4, 0, None)
        );
        waits.session(
            &[
                (5, request("one")),
                (6, request("one")),
                (7, decision("one")),
                (8, decision("one")),
                (9, request("two")),
                (12, decision("two")),
                (12, request("immediate")),
                (12, decision("immediate")),
            ],
            |_| true,
        );
        assert_eq!((waits.requests, waits.measured), (7, 3));
        assert_eq!((waits.total_ms, waits.longest_ms), (Some(5), Some(3)));
    }
}
