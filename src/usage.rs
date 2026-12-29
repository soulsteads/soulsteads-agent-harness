//! Persistent, provider-reported token usage for one session, derived only from
//! its journal so it survives restarts and covers every actor that spends model
//! requests: the working agent, the `before_stop` checker, semantic compaction
//! and owned delegation children.
//!
//! Honesty rules: a figure is only what the provider reported. A response with
//! missing usage and an unresolved compaction reservation both contribute to
//! `unknown_requests`; neither implies zero tokens. Compaction coverage also
//! exposes recorded failures, cancellations and deadlines without a decoded
//! response, separately from the ceiling. Journals written before this module
//! existed carry no worker/checker usage. Token totals are lower bounds, not
//! currency.

use crate::journal::{compaction::Completion, Record};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Totals {
    /// Responses (or reserved requests) accounted here.
    pub requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Requests with missing or partial provider usage.
    pub unknown_requests: u64,
    #[serde(skip_serializing_if = "DetailCoverage::is_empty")]
    pub reported_breakdowns: DetailCoverage,
}

/// Known sums and how many decoded responses report each optional field.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct DetailCoverage {
    pub cached_input_tokens: u64,
    pub cached_input_reported: u64,
    pub reasoning_output_tokens: u64,
    pub reasoning_output_reported: u64,
}

impl DetailCoverage {
    fn is_empty(&self) -> bool {
        self.cached_input_reported == 0 && self.reasoning_output_reported == 0
    }

    fn add(&mut self, details: crate::provider::UsageDetails) {
        if let Some(n) = details.cached_input_tokens {
            self.cached_input_reported = self.cached_input_reported.saturating_add(1);
            self.cached_input_tokens = self.cached_input_tokens.saturating_add(n);
        }
        if let Some(n) = details.reasoning_output_tokens {
            self.reasoning_output_reported = self.reasoning_output_reported.saturating_add(1);
            self.reasoning_output_tokens = self.reasoning_output_tokens.saturating_add(n);
        }
    }
}

impl Totals {
    pub(crate) fn add(&mut self, prompt: Option<u64>, completion: Option<u64>) {
        self.requests += 1;
        self.prompt_tokens = self.prompt_tokens.saturating_add(prompt.unwrap_or(0));
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(completion.unwrap_or(0));
        if prompt.is_none() || completion.is_none() {
            self.unknown_requests += 1;
        }
    }

    pub(crate) fn record_usage(
        &mut self,
        prompt: Option<u64>,
        completion: Option<u64>,
        details: crate::provider::UsageDetails,
    ) {
        self.add(prompt, completion);
        self.reported_breakdowns.add(details);
    }

    fn known(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }
}

/// Counts from the compaction journal, not evidence of upstream receipt or
/// billing. Only the reservation count is already part of `unknown_requests`.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct CompactionCoverage {
    pub finished_without_decoded_response: u64,
    pub reservations_without_result: u64,
}

pub(crate) fn compaction_response_tokens(
    result: &Completion,
) -> Option<(Option<u64>, Option<u64>)> {
    let tokens = (result.prompt_tokens, result.completion_tokens);
    // A typed response-validation refusal is decoded even when neither token
    // count was reported. Keep missing usage distinct from a transport failure.
    let decoded_refusal = result
        .diagnostic
        .as_ref()
        .is_some_and(|d| d.stage == "response_validation" && d.kind == "response_refusal");
    let no_response = tokens == (None, None)
        && ((result.diagnostic.is_some() && !decoded_refusal)
            || matches!(result.status.as_str(), "cancelled" | "deadline_exceeded"));
    (!no_response).then_some(tokens)
}

/// Diagnostic evidence for one journal, separate from token totals and the
/// ceiling. Absence of a usage record does not prove whether a request was
/// sent, decoded, or billed.
#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct ModelFailureCoverage {
    pub terminal_provider_failures_without_usage_record: usize,
    /// Subset with an HTTP status in the recorded provider diagnostic.
    pub with_recorded_http_status: usize,
}

impl ModelFailureCoverage {
    /// Join terminal diagnostics to decoded-response usage by run and request
    /// ordinal; the ordinal is shared by workers and checkers and resets each run.
    pub fn from_record_iter<'a, I>(records: I) -> Self
    where
        I: Iterator<Item = &'a Record> + Clone,
    {
        Self::session_and_runs(records).0
    }

    /// Derive both views from the same set of unmatched diagnostic keys.
    pub fn session_and_runs<'a, I>(records: I) -> (Self, BTreeMap<&'a str, Self>)
    where
        I: Iterator<Item = &'a Record> + Clone,
    {
        let mut unmatched = BTreeMap::new();
        for record in records.clone() {
            if let Record::RunFinished {
                run_id,
                provider_failure: Some(failure),
                ..
            } = record
            {
                *unmatched
                    .entry((run_id.as_str(), failure.request_ordinal))
                    .or_insert(false) |= failure.http_status.is_some();
            }
        }
        if !unmatched.is_empty() {
            for record in records {
                if let Record::ModelUsage {
                    run_id, ordinal, ..
                } = record
                {
                    unmatched.remove(&(run_id.as_str(), *ordinal));
                }
            }
        }
        let mut total = Self::default();
        let mut runs = BTreeMap::<&str, Self>::new();
        for ((run_id, _), http_status) in unmatched {
            let run = runs.entry(run_id).or_default();
            run.terminal_provider_failures_without_usage_record += 1;
            run.with_recorded_http_status += usize::from(http_status);
            total.terminal_provider_failures_without_usage_record += 1;
            total.with_recorded_http_status += usize::from(http_status);
        }
        (total, runs)
    }
}

/// Counts of decoded responses with two, one, or zero token fields recorded.
#[derive(Debug, Default, Serialize)]
pub struct ResponseCoverage {
    pub observed: u64,
    pub partial: u64,
    pub missing: u64,
}

impl ResponseCoverage {
    /// Session-level compaction evidence. Reservation IDs carry no run ownership.
    pub fn for_compaction<'a>(records: impl Iterator<Item = &'a Record>) -> Self {
        let mut coverage = Self::default();
        for (prompt, completion) in records.filter_map(|record| match record {
            Record::CompactionFinished { result } => compaction_response_tokens(result),
            _ => None,
        }) {
            coverage.record(prompt, completion);
        }
        coverage
    }

    pub(crate) fn record(&mut self, prompt: Option<u64>, completion: Option<u64>) {
        match (prompt, completion) {
            (Some(_), Some(_)) => self.observed += 1,
            (None, None) => self.missing += 1,
            _ => self.partial += 1,
        }
    }
}

/// Read-only evidence from the selected journal's worker and checker records.
#[derive(Debug, Default, Serialize)]
pub struct RunUsageCoverage {
    pub worker: ResponseCoverage,
    pub checker: ResponseCoverage,
    /// A started run has no finish, or its finish records a stop that could
    /// have left a response unrecorded. This flag cannot count such requests.
    pub unknown_tail: bool,
}

impl RunUsageCoverage {
    pub fn by_run<'a>(records: impl Iterator<Item = &'a Record>) -> BTreeMap<&'a str, Self> {
        let mut runs = BTreeMap::<&str, Self>::new();
        for record in records {
            match record {
                Record::RunStarted { run_id, .. } => {
                    runs.entry(run_id).or_default().unknown_tail = true;
                }
                Record::RunFinished {
                    run_id,
                    status,
                    reason,
                    ..
                } => {
                    runs.entry(run_id).or_default().unknown_tail =
                        matches!(status.as_str(), "cancelled" | "timed_out")
                            || (matches!(status.as_str(), "failed" | "uncertain")
                                && reason
                                    .as_deref()
                                    .is_some_and(|r| r.starts_with("run interrupted")));
                }
                Record::ModelUsage {
                    run_id,
                    check_id,
                    prompt_tokens,
                    completion_tokens,
                    ..
                } => {
                    let run = runs.entry(run_id).or_default();
                    let actor = if check_id.is_some() {
                        &mut run.checker
                    } else {
                        &mut run.worker
                    };
                    actor.record(*prompt_tokens, *completion_tokens);
                }
                _ => {}
            }
        }
        runs
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct SessionUsage {
    pub worker: Totals,
    pub checker: Totals,
    pub compaction: Totals,
    pub children: Totals,
    pub compaction_coverage: CompactionCoverage,
}

impl SessionUsage {
    pub fn from_records(records: &[Record]) -> Self {
        Self::from_record_iter(records.iter())
    }

    pub fn from_record_iter<'a, I>(records: I) -> Self
    where
        I: Iterator<Item = &'a Record> + Clone,
    {
        let mut u = Self::default();
        let finished: BTreeSet<&str> = records
            .clone()
            .filter_map(|r| match r {
                Record::CompactionFinished { result } => Some(result.id.as_str()),
                _ => None,
            })
            .collect();
        let mut shared = BTreeMap::new();
        for r in records.clone() {
            if let Record::DelegationCheckpointUsage {
                checkpoint_id,
                finished,
                prompt_tokens,
                completion_tokens,
                ..
            } = r
            {
                let entry = shared.entry(checkpoint_id.as_str()).or_insert(None);
                if *finished {
                    *entry = Some((*prompt_tokens, *completion_tokens));
                }
            }
        }
        for token_pair in shared.values() {
            if token_pair.is_none() {
                u.compaction_coverage.reservations_without_result += 1;
            }
            let (prompt, completion) = token_pair.unwrap_or((None, None));
            u.compaction.add(prompt, completion);
        }
        for r in records {
            match r {
                // Grouped above by checkpoint ID; the incremental reducer
                // below is only for live updates to the held provider slot.
                Record::DelegationCheckpointUsage { .. } => {}
                Record::CompactionFinished { result }
                    if shared.contains_key(result.id.as_str()) => {}
                Record::CompactionFinished { result } => {
                    if let Some((prompt, completion)) = compaction_response_tokens(result) {
                        u.compaction.add(prompt, completion);
                    } else {
                        u.compaction_coverage.finished_without_decoded_response += 1;
                    }
                }
                // A reservation with no result contributes unknown usage. It
                // may be in flight or interrupted; upstream receipt is unknown.
                Record::CompactionStarted { request }
                    if !finished.contains(request.id.as_str())
                        && !shared.contains_key(request.id.as_str()) =>
                {
                    u.compaction_coverage.reservations_without_result += 1;
                    u.compaction.add(None, None)
                }
                _ => u.record_response(r),
            }
        }
        u
    }

    /// Apply one durably recorded ordinary provider response. Live shared
    /// admission and restart readback use the same reducer.
    pub(crate) fn record_response(&mut self, record: &Record) {
        match record {
            Record::ModelUsage {
                check_id,
                prompt_tokens,
                completion_tokens,
                details,
                ..
            } => {
                let actor = if check_id.is_some() {
                    &mut self.checker
                } else {
                    &mut self.worker
                };
                actor.record_usage(*prompt_tokens, *completion_tokens, *details);
            }
            Record::DelegationCheckpointUsage {
                finished: true,
                prompt_tokens,
                completion_tokens,
                ..
            } => self.compaction.add(*prompt_tokens, *completion_tokens),
            Record::ChildModelResponse { response, .. } => {
                let n = |k: &str| response.get(k).and_then(serde_json::Value::as_u64);
                self.children
                    .add(n("prompt_tokens"), n("completion_tokens"));
            }
            _ => {}
        }
    }

    /// Account one successful working-agent (`checker == false`) or
    /// `before_stop` checker response, as `from_records` would after a reload.
    pub fn record(&mut self, checker: bool, prompt: Option<u64>, completion: Option<u64>) {
        let t = if checker {
            &mut self.checker
        } else {
            &mut self.worker
        };
        t.add(prompt, completion);
    }

    fn all(&self) -> [&Totals; 4] {
        [
            &self.worker,
            &self.checker,
            &self.compaction,
            &self.children,
        ]
    }

    /// Provider-reported tokens (prompt + completion) across every actor.
    pub fn known_tokens(&self) -> u64 {
        self.all()
            .iter()
            .fold(0u64, |a, t| a.saturating_add(t.known()))
    }

    pub fn unknown_requests(&self) -> u64 {
        self.all().iter().map(|t| t.unknown_requests).sum()
    }
}

/// Why a configured session ceiling refuses the next model request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ceiling {
    Exhausted {
        known: u64,
        limit: u64,
    },
    /// Some earlier request reported no usage, so the ceiling cannot be
    /// verified; fail closed rather than pretend the total is known.
    Unverifiable {
        unknown_requests: u64,
    },
}

impl Ceiling {
    pub fn code(&self) -> &'static str {
        match self {
            Ceiling::Exhausted { .. } => "max_session_tokens",
            Ceiling::Unverifiable { .. } => "session_token_usage_unverifiable",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Ceiling::Exhausted { known, limit } => format!(
                "session token ceiling reached: {known} provider-reported tokens recorded, limits.max_session_tokens={limit}; the next request was not sent. The ceiling is checked before each request on usage already reported, so the request that crossed it was allowed to finish (it can overshoot by one request)."
            ),
            Ceiling::Unverifiable { unknown_requests } => format!(
                "session token ceiling cannot be verified: {unknown_requests} earlier request(s) reported no usage; the next request was not sent. Remove limits.max_session_tokens or use a provider that reports usage."
            ),
        }
    }
}

/// `None` = the next request may be sent. `limit == 0` disables the ceiling.
pub fn ceiling(limit: u64, usage: &SessionUsage) -> Option<Ceiling> {
    if limit == 0 {
        return None;
    }
    let unknown = usage.unknown_requests();
    if unknown > 0 {
        return Some(Ceiling::Unverifiable {
            unknown_requests: unknown,
        });
    }
    let known = usage.known_tokens();
    (known >= limit).then_some(Ceiling::Exhausted { known, limit })
}
