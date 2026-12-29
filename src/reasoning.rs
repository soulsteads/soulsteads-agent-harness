//! Typed, opt-in reasoning effort for the working model.
use crate::{
    config::{ProviderConfig, ProviderKind},
    error::HarnessError,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Conservative subset of OpenAI reasoning levels. A model's supported
/// subset is an operator declaration, not an inference from its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningMode {
    Fixed,
    Adaptive,
}

/// Explicit model binding and effort bounds; omission leaves old behavior.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReasoningPolicy {
    pub model: String,
    pub supported_levels: Vec<ReasoningEffort>,
    pub mode: ReasoningMode,
    pub baseline: ReasoningEffort,
    pub elevated: Option<ReasoningEffort>,
    /// Number of escalated working requests allowed in one run, 1–16.
    pub max_escalations: Option<u8>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningReason {
    Fixed,
    AdaptiveBaseline,
    BeforeStopContinue,
}

impl ReasoningPolicy {
    pub(crate) fn validate(&self, provider: &ProviderConfig) -> Result<(), HarnessError> {
        let err = |why: &str| HarnessError::Config(format!("provider.reasoning: {why}"));
        if provider.kind()? == ProviderKind::Responses
            && provider.responses_encrypted_replay != Some(true)
        {
            return Err(err(
                "openai-responses requires provider.responses_encrypted_replay = true",
            ));
        }
        if self.model != provider.resolve_model()? {
            return Err(err(
                "model must exactly match the configured provider model",
            ));
        }
        let supported: BTreeSet<_> = self.supported_levels.iter().copied().collect();
        if supported.is_empty() || supported.len() != self.supported_levels.len() {
            return Err(err(
                "supported_levels must be a nonempty set of distinct levels",
            ));
        }
        if !supported.contains(&self.baseline) {
            return Err(err("baseline is not in the model's supported_levels"));
        }
        match (self.mode, self.elevated, self.max_escalations) {
            (ReasoningMode::Fixed, None, None) => {}
            (ReasoningMode::Fixed, _, _) => {
                return Err(err("fixed mode does not take elevated or max_escalations"));
            }
            (ReasoningMode::Adaptive, Some(high), Some(1..=16))
                if high > self.baseline && supported.contains(&high) => {}
            (ReasoningMode::Adaptive, _, _) => {
                return Err(err("adaptive mode requires a supported elevated level above baseline and max_escalations in 1..=16"));
            }
        }
        if let Some(extra) = &provider.extra_body {
            // The typed path owns these fields. No ambiguous merges, and no
            // static output limb may bypass the operator's typed request cap.
            for key in [
                "reasoning_effort",
                "reasoning",
                "max_tokens",
                "max_completion_tokens",
                "n",
            ] {
                if extra.contains_key(key) {
                    return Err(err(&format!("conflicts with provider.extra_body.{key}")));
                }
            }
        }
        Ok(())
    }
}

/// One run's transient preference. Positive signals come from the engine's
/// validated, admitted completion-check decision, never from streamed text,
/// rejected tools, or resumed history. The next request consumes the signal.
pub(crate) struct RunEffort<'a> {
    policy: Option<&'a ReasoningPolicy>,
    pending: bool,
    raised: u8,
}

impl<'a> RunEffort<'a> {
    pub(crate) fn new(policy: Option<&'a ReasoningPolicy>) -> Self {
        Self {
            policy,
            pending: false,
            raised: 0,
        }
    }

    pub(crate) fn continue_after_check(&mut self) {
        self.pending = true;
    }

    pub(crate) fn take_request(&mut self) -> Option<(ReasoningEffort, ReasoningReason)> {
        let policy = self.policy?;
        if policy.mode == ReasoningMode::Fixed {
            return Some((policy.baseline, ReasoningReason::Fixed));
        }
        let pending = std::mem::take(&mut self.pending);
        if let Some(elevated) = policy
            .elevated
            .filter(|_| pending && self.raised < policy.max_escalations.unwrap_or_default())
        {
            self.raised += 1;
            return Some((elevated, ReasoningReason::BeforeStopContinue));
        }
        Some((policy.baseline, ReasoningReason::AdaptiveBaseline))
    }
}
