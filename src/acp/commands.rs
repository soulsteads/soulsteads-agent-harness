//! Local session operations. Discovery never opens an integration or provider.
//! The command runs under the same one-active-turn rule as an ordinary prompt.
use super::{
    invalid_params, map_harness, notify, rpc, s, text_block, Conn, HarnessError, NullSink, Session,
    Shared,
};
use crate::{engine::RunRequest, usage::SessionUsage, Engine};
use agent_client_protocol as acp;
use serde_json::json;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    Usage,
    Compact,
}

impl Command {
    pub(super) fn parse(text: &str) -> Result<Option<Self>, acp::Error> {
        match text {
            "/usage" => Ok(Some(Self::Usage)),
            "/compact" => Ok(Some(Self::Compact)),
            _ if matches!(text.split_whitespace().next(), Some("/usage" | "/compact")) => {
                Err(invalid_params(
                    "Send exactly /usage or /compact as one text block, without arguments.",
                ))
            }
            _ => Ok(None),
        }
    }
}

impl Shared {
    fn offers_compaction(&self) -> bool {
        let profile = &self.loaded.config;
        profile.goal.is_none()
            && profile.delegation.as_ref().is_none_or(|d| !d.enabled)
            && profile.limits.deadline_secs > 0
    }

    pub(super) fn command_update(&self) -> s::SessionUpdate {
        let mut commands = vec![];
        if self.supports_retry() {
            commands.push(s::AvailableCommand::new(
                "retry",
                "Reattach to this session's receipt-backed Workboard goal",
            ));
        }
        commands.push(s::AvailableCommand::new(
            "usage",
            "Show reported token usage for this session without calling a model",
        ));
        if self.offers_compaction() {
            commands.push(s::AvailableCommand::new(
                "compact",
                "Summarize older history with one tool-free model request, keeping the original journal",
            ));
        }
        s::SessionUpdate::AvailableCommandsUpdate(s::AvailableCommandsUpdate::new(commands))
    }

    pub(super) fn command_update_for(&self, session: &Session) -> s::SessionUpdate {
        if session.selection.lock().unwrap().protected_plan() {
            s::SessionUpdate::AvailableCommandsUpdate(s::AvailableCommandsUpdate::new(vec![]))
        } else {
            self.command_update()
        }
    }

    pub(super) fn advertise_commands(
        &self,
        cx: &Conn,
        sid: s::SessionId,
    ) -> Result<(), acp::Error> {
        let session = self.sessions.lock().unwrap().get(sid.0.as_ref()).cloned();
        let update = session.as_ref().map_or_else(
            || self.command_update(),
            |session| self.command_update_for(session),
        );
        notify(
            cx,
            self.remote.as_ref().map(|remote| remote.wire.as_ref()),
            s::SessionNotification::new(sid, update),
        )
    }

    pub(super) async fn session_command(
        &self,
        command: Command,
        sid: &str,
        session: &Session,
        selection: &super::controls::Selection,
        cancel: CancellationToken,
        cx: &Conn,
    ) -> Result<s::PromptResponse, acp::Error> {
        if cancel.is_cancelled() {
            return Ok(s::PromptResponse::new(s::StopReason::Cancelled));
        }
        // Use the same non-connecting engine construction as session/load.
        // Never start MCP servers, derive a skill prompt or run a checker.
        let mut engine = self.engine_for(
            &session.workspace,
            &session.client_mcp,
            Arc::new(NullSink),
            None,
            None,
        )?;
        let (text, metadata) = match command {
            Command::Usage => usage_report(&engine, session, sid).map_err(|e| map_harness(&e))?,
            Command::Compact => {
                if !self.offers_compaction() {
                    return Err(invalid_params("This profile does not support /compact."));
                }
                self.apply_selection(selection, &mut engine)?;
                let request = RunRequest {
                    session_id: Some(sid.to_owned()),
                    task: String::new(),
                    ack_interrupted: vec![],
                    allow_instruction_change: false,
                    allow_grants_change: false,
                };
                let saved = match engine.compact(request, cancel.clone()).await {
                    Ok(saved) => saved,
                    Err(_) if cancel.is_cancelled() => {
                        return Ok(s::PromptResponse::new(s::StopReason::Cancelled));
                    }
                    Err(HarnessError::SessionInvalid(reason)) => {
                        return Err(rpc(
                            acp::Error::invalid_request(),
                            reason,
                            json!({"code":"compaction_unavailable"}),
                        ));
                    }
                    Err(error) => return Err(map_harness(&error)),
                };
                (
                    format!(
                        "Compacted {} earlier messages. Kept {} recent messages and the original journal.",
                        saved.covered_messages, saved.tail_messages
                    ),
                    json!({"command":"compact","task_completed":false,
                        "covered_messages":saved.covered_messages,"tail_messages":saved.tail_messages}),
                )
            }
        };
        notify(
            cx,
            self.remote.as_ref().map(|remote| remote.wire.as_ref()),
            s::SessionNotification::new(
                sid.to_owned(),
                s::SessionUpdate::AgentMessageChunk(s::ContentChunk::new(text_block(text))),
            ),
        )?;
        let mut meta = serde_json::Map::new();
        meta.insert("soulsteads".into(), metadata);
        Ok(s::PromptResponse::new(s::StopReason::EndTurn).meta(meta))
    }
}

fn usage_report(
    engine: &Engine,
    session: &Session,
    sid: &str,
) -> Result<(String, serde_json::Value), HarnessError> {
    // One closed, validated snapshot. Never expose arguments, model responses,
    // journal paths or any other conversation through the command reply.
    let (state, records) = engine.store.usage_snapshot(sid)?;
    state.check_acp_cwd(&session.workspace)?;
    if !state.grants_recorded
        || state.grants_workspace != engine.grants.workspace
        || state.grants_tools != engine.grants.tools
    {
        return Err(HarnessError::SessionInvalid(
            "The session no longer matches the attached grants.".into(),
        ));
    }
    let usage = SessionUsage::from_records(&records);
    let mut input = 0_u64;
    let mut output = 0_u64;
    for totals in [
        &usage.worker,
        &usage.checker,
        &usage.compaction,
        &usage.children,
    ] {
        input = input.saturating_add(totals.prompt_tokens);
        output = output.saturating_add(totals.completion_tokens);
    }
    let incomplete = usage.unknown_requests();
    let mut text = format!(
        "Session usage reported by providers\nInput {input} tokens · Output {output} tokens\nTotal at least {} tokens",
        usage.known_tokens(),
    );
    if incomplete != 0 {
        text.push_str(&format!(
            "\nRequests with missing or partial usage: {incomplete}"
        ));
    }
    let limit = engine.policy.limits.max_session_tokens;
    if limit > 0 {
        text.push_str(&format!("\nSession limit: {limit} tokens"));
    }
    Ok((
        text,
        json!({
            "command":"usage","task_completed":false,"prompt_tokens":input,"completion_tokens":output,
            "unknown_requests":incomplete,"max_session_tokens":limit
        }),
    ))
}
