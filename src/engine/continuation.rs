//! Offline, separately confirmed transfer of an ordinary conversation. Never
//! change the provider identity of an existing journal or reuse its receipts.
use super::*;
use crate::journal::fork::Lineage;

#[derive(Serialize)]
pub struct Transfer {
    pub forked_from: Lineage,
    pub messages: usize,
    pub tool_results: usize,
    pub images: usize,
    pub image_bytes: usize,
    pub confirmation: String,
    pub session_id: Option<String>,
}

fn refuse(reason: &str) -> HarnessError {
    HarnessError::SessionInvalid(format!("cannot continue on another model: {reason}"))
}

// An explicit list ensures new authority-bearing record kinds (including
// pending reviews) are rejected until their transfer rules have been defined.
fn ordinary(record: &Record) -> bool {
    match record {
        Record::UserMessage { a2a: None, .. }
        | Record::SessionStarted { acp_cwd: None, .. }
        | Record::RunAdmitted { .. }
        | Record::RunControlEnabled { .. }
        | Record::RunStarted { .. }
        | Record::RunFinished { .. }
        | Record::ModelUsage { .. }
        | Record::ProviderDispatch { .. }
        | Record::SkillsDiscovered { .. }
        | Record::ApprovalRequested { .. }
        | Record::ToolResult { .. }
        | Record::CompactionUsed { .. }
        | Record::CompactionStarted { .. }
        | Record::CompactionFinished { .. }
        | Record::SessionForked { .. }
        | Record::ForkContext { .. } => true,
        Record::ToolAttempt { name, .. } | Record::ApprovalDecision { tool: name, .. } => {
            !name.starts_with("a2a_")
        }
        Record::AssistantMessage { tool_calls, .. } => {
            tool_calls.iter().all(|call| !call.name.starts_with("a2a_"))
        }
        _ => false,
    }
}

impl Engine {
    /// No confirmation returns review metadata only. A matching confirmation
    /// creates a child, with no connection to the destination or tool replay.
    pub fn continue_on_model(
        &self,
        parent: &str,
        destination: &Engine,
        profile_pin: &str,
        confirmation: Option<&str>,
    ) -> Result<Transfer, HarnessError> {
        if self.store.home() != destination.store.home()
            || self.store.agent_id() != destination.store.agent_id()
            || self.grants != destination.grants
            || self.system_pin_text != destination.system_pin_text
            || self.instruction_provenance != destination.instruction_provenance
        {
            return Err(refuse(
                "agent, home, instructions and grants must stay identical",
            ));
        }
        for engine in [self, destination] {
            if engine.delegation.is_some()
                || engine.workboard.is_some()
                || engine.goal.is_some()
                || engine.session_identity_model.is_some()
                || engine
                    .grants
                    .tools
                    .iter()
                    .any(|name| name.starts_with("a2a_"))
            {
                return Err(refuse(
                    "requires an ordinary local conversation without A2A or delegation",
                ));
            }
        }
        let identity = destination.identity(&sha256_hex(destination.system_pin_text.as_bytes()));
        if self.provider.endpoint_id() == identity.endpoint_sha256
            && self.provider.capabilities().provider == identity.provider
            && self.identity_model() == identity.model
        {
            return Err(refuse("choose another model or endpoint"));
        }
        self.store.inspect_fork_parent(parent)?;
        let lock = self.store.lock(parent)?;
        let records = self.store.closed_snapshot(parent, 16 * 1024 * 1024)?;
        if !records.iter().all(ordinary)
            || !matches!(records.last(), Some(Record::RunFinished { status, .. }) if status == "completed")
        {
            return Err(refuse(
                "choose a completed local conversation with unchanged grants and no pending review",
            ));
        }
        drop(records);
        let source = self.store.fork_source(parent, None, None, &lock)?;
        self.check_resume(&source.whole, &empty_review_request(parent.into()))?;
        destination
            .store
            .check_local_project(&source.whole, destination.grants.workspace.as_deref())?;
        self.check_history_images(parent, &source.messages)?;
        destination.check_history_images(parent, &source.messages)?;
        let mut review = Transfer {
            forked_from: source.lineage.clone(),
            messages: source.messages.len(),
            tool_results: 0,
            images: 0,
            image_bytes: 0,
            confirmation: String::new(),
            session_id: None,
        };
        for message in &source.messages {
            match message {
                Message::Tool { .. } => review.tool_results += 1,
                Message::UserImages { images, .. } => {
                    review.images += images.len();
                    for image in images {
                        review.image_bytes = review.image_bytes.saturating_add(image.bytes);
                    }
                }
                Message::Assistant { tool_calls, .. }
                    if tool_calls.iter().any(|call| call.name.starts_with("a2a_")) =>
                {
                    return Err(refuse("A2A history is unavailable for model continuation"))
                }
                _ => {}
            }
        }
        let binding = serde_json::json!([
            "model-continuation/v1",
            self.store.agent_id(),
            self.store.home().as_os_str().as_encoded_bytes(),
            profile_pin,
            identity.provider,
            identity.endpoint_sha256,
            identity.model,
            review
        ]);
        review.confirmation = sha256_hex(binding.to_string().as_bytes());
        if let Some(confirmation) = confirmation {
            if confirmation != review.confirmation {
                return Err(refuse("the reviewed session or profile changed"));
            }
            let child = uuid::Uuid::new_v4().to_string();
            self.store
                .publish_fork(&child, &identity, source, &destination.policy.limits)?;
            review.session_id = Some(child);
        }
        Ok(review)
    }
}
