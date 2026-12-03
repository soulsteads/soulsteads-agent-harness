//! Native Strands orchestration bridge.
//!
//! `BridgeModel` is the Agent's model.  Its stream waits for the owner to make
//! the one authoritative Harness provider request, then projects that exact
//! response into Strands events.  Tool callbacks similarly block until the
//! owner has executed (or denied) the corresponding Harness call.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use ::strands::context_manager::ContextManagerStrategy;
use ::strands::hooks::{AfterInvocationEvent, MessageAddedEvent};
use ::strands::models::streaming::{
    ModelContentBlockDeltaEvent, ModelContentBlockStartEvent, ModelContentBlockStopEvent,
    ModelMessageStartEvent, ModelMessageStopEvent, ModelStreamEvent, TextDelta, ToolUseInputDelta,
    ToolUseStart,
};
use ::strands::models::{BaseModelConfig, BoxStream, Model, ModelRequest};
use ::strands::types::{Role, StopReason};
use ::strands::{Agent, FunctionTool, NullConversationManager, SequentialToolExecutor, ToolError};
use futures::future::{select, Either};
use futures::StreamExt;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use crate::error::HarnessError;
use crate::provider::{ModelResponse, ToolCall, ToolDef};

const FALLBACK_TOOL: &str = "__harness_unsupported_tool";

pub(crate) struct ToolRequest {
    pub name: String,
    pub id: String,
    pub input: Value,
    reply: oneshot::Sender<Value>,
}

enum Request {
    Model {
        _sdk_request: ModelRequest,
        reply: oneshot::Sender<ModelResponse>,
    },
    Tool(ToolRequest),
    Finished,
}

/// Owner-side handles for one SDK Agent invocation.
pub(crate) struct Driver {
    requests: mpsc::UnboundedReceiver<Request>,
    model_reply: Option<oneshot::Sender<ModelResponse>>,
    pending_tool: Option<ToolRequest>,
    expected: VecDeque<ToolCall>,
    restart: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    projected_messages: usize,
}

pub(crate) enum Callback {
    Model,
    Tool,
}

impl Driver {
    /// Wait for the Agent's actual model callback. The SDK request is deliberately
    /// not used as Harness authority: it cannot represent Harness images, raw
    /// arguments, or journal recovery history without loss.
    pub(crate) async fn next(&mut self) -> Result<Callback, HarnessError> {
        if self.model_reply.is_some() || self.pending_tool.is_some() {
            return Err(protocol("callback received before previous reply"));
        }
        match self.receive().await? {
            Request::Model {
                reply,
                _sdk_request,
            } => {
                #[cfg(test)]
                {
                    self.projected_messages = _sdk_request.messages.len();
                }
                if !self.expected.is_empty() {
                    return Err(protocol(
                        "SDK requested a model before completing its tool round",
                    ));
                }
                self.model_reply = Some(reply);
                Ok(Callback::Model)
            }
            Request::Tool(request) => {
                let expected = self
                    .expected
                    .pop_front()
                    .ok_or_else(|| protocol("SDK requested a tool outside an admitted round"))?;
                let input = serde_json::from_str(&expected.arguments).unwrap_or(Value::Null);
                if request.id != expected.id
                    || request.name != expected.name
                    || request.input != input
                {
                    return Err(protocol(
                        "SDK tool callback did not match the admitted call",
                    ));
                }
                self.pending_tool = Some(request);
                Ok(Callback::Tool)
            }
            Request::Finished => Err(protocol("SDK ended without an admitted terminal response")),
        }
    }

    /// Feed the complete, journaled Harness response back into the same Agent.
    /// Tool events retain provider IDs and use private SDK aliases. Malformed or
    /// non-object arguments and unknown names use the fallback; in all cases
    /// the original `ToolCall` remains authoritative in Engine.
    pub(crate) fn respond_model(&mut self, response: ModelResponse) -> Result<(), HarnessError> {
        let reply = self
            .model_reply
            .take()
            .ok_or_else(|| protocol("model response has no pending callback"))?;
        if !self.expected.is_empty() || self.pending_tool.is_some() {
            return Err(protocol(
                "cannot answer model while a tool round is pending",
            ));
        }
        self.expected.extend(response.tool_calls.iter().cloned());
        reply
            .send(response)
            .map_err(|_| protocol("SDK model callback dropped before response"))
    }

    /// Return the actual Harness tool-result text to Strands. It is intentionally
    /// not a synthetic acknowledgement: errors and denials are model-visible.
    pub(crate) fn tool_done(&mut self, content: String) -> Result<(), HarnessError> {
        let request = self
            .pending_tool
            .take()
            .ok_or_else(|| protocol("tool_done has no pending callback"))?;
        request
            .reply
            .send(json!({"text": content}))
            .map_err(|_| protocol("SDK tool callback dropped before result"))
    }

    /// Stop only for the explicit before-stop continuation; Strands has no
    /// automatic retry configured.
    pub(crate) fn continue_after_stop(
        &mut self,
        response: ModelResponse,
    ) -> Result<(), HarnessError> {
        if !response.tool_calls.is_empty()
            || !self.expected.is_empty()
            || self.pending_tool.is_some()
        {
            return Err(protocol("cannot continue after stop during a tool round"));
        }
        self.restart
            .store(true, std::sync::atomic::Ordering::Release);
        self.respond_model(response)
    }

    pub(crate) async fn finish_model(
        &mut self,
        response: ModelResponse,
    ) -> Result<(), HarnessError> {
        if !response.tool_calls.is_empty() {
            return Err(protocol("terminal response contains tool calls"));
        }
        self.respond_model(response)?;
        match self.receive().await? {
            Request::Finished => Ok(()),
            _ => Err(protocol("SDK did not stop after its terminal response")),
        }
    }

    async fn receive(&mut self) -> Result<Request, HarnessError> {
        self.requests
            .recv()
            .await
            .ok_or_else(|| protocol("SDK callback channel closed"))
    }
}

pub(crate) async fn drive<T>(
    tools: Vec<ToolDef>,
    owner: impl AsyncFnOnce(Driver) -> T,
) -> Result<T, HarnessError> {
    let (sender, receiver) = mpsc::unbounded_channel();
    let restart = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let names: Arc<HashMap<String, String>> = Arc::new(
        tools
            .iter()
            .enumerate()
            // Strands treats '-' and '_' as equivalent in registry names;
            // Harness (including MCP discovery and policy) does not.
            .map(|(i, t)| (t.name.clone(), format!("harness_tool_{i}")))
            .collect(),
    );
    let fallback_calls = Arc::new(Mutex::new(HashMap::new()));
    let model = BridgeModel::new(sender.clone(), names.clone(), fallback_calls.clone());
    let mut sdk_tools = Vec::with_capacity(tools.len() + 1);
    for tool in tools {
        let alias = names[&tool.name].clone();
        sdk_tools.push(callback_tool(
            alias,
            tool.name,
            tool.description,
            tool.parameters,
            sender.clone(),
            fallback_calls.clone(),
        ));
    }
    sdk_tools.push(callback_tool(
        FALLBACK_TOOL.into(),
        FALLBACK_TOOL.into(),
        "Harness typed denial fallback".into(),
        json!(true),
        sender.clone(),
        fallback_calls,
    ));
    let mut agent = Agent::builder()
        .model(model)
        .tools(sdk_tools)
        .printer(false)
        .retry_strategy(Vec::new())
        .tool_executor(SequentialToolExecutor::new())
        .context_manager(ContextManagerStrategy::Disabled)
        .conversation_manager(NullConversationManager::new())
        .build()
        .map_err(sdk_error)?;
    let sdk_restart = restart.clone();
    const INVOCATION: &str = "Harness reconstructs provider requests from the session journal.";
    // Only the most recent projected round is useful to the SDK. Harness
    // retains the full authoritative history and applies its own context limits.
    agent.add_hook(|event: &mut MessageAddedEvent<'_>| {
        let history = event.agent_mut().messages_mut();
        let excess = history.len().saturating_sub(2);
        history.drain(..excess);
    });
    agent.add_hook(move |event: &mut AfterInvocationEvent<'_>| {
        if sdk_restart.swap(false, std::sync::atomic::Ordering::AcqRel) {
            event.agent_mut().messages_mut().clear();
            event.set_resume(INVOCATION);
        }
    });
    let sdk = async move {
        let result = agent.invoke(INVOCATION).await.map_err(sdk_error)?;
        if result.stop_reason() != StopReason::EndTurn {
            return Err(protocol("SDK stopped without completing its model turn"));
        }
        sender
            .send(Request::Finished)
            .map_err(|_| protocol("Harness dropped before SDK completed"))
    };
    let owner = owner(Driver {
        requests: receiver,
        model_reply: None,
        pending_tool: None,
        expected: VecDeque::new(),
        restart,
        #[cfg(test)]
        projected_messages: 0,
    });
    futures::pin_mut!(sdk, owner);
    match select(owner, sdk).await {
        Either::Left((value, _)) => Ok(value),
        Either::Right((result, owner)) => {
            result?;
            Ok(owner.await)
        }
    }
}

fn callback_tool(
    alias: String,
    name: String,
    description: String,
    schema: Value,
    sender: mpsc::UnboundedSender<Request>,
    fallback_calls: Arc<Mutex<HashMap<String, (String, Value)>>>,
) -> FunctionTool {
    FunctionTool::builder(alias, description)
        .input_schema(schema)
        .callback(move |input, context| {
            let name = name.clone();
            let sender = sender.clone();
            let fallback_calls = fallback_calls.clone();
            async move {
                let (reply, received) = oneshot::channel();
                let use_ = context.tool_use();
                let (name, input) = fallback_calls
                    .lock()
                    .expect("fallback map poisoned")
                    .remove(&use_.tool_use_id)
                    .unwrap_or((name, input));
                sender
                    .send(Request::Tool(ToolRequest {
                        name,
                        id: use_.tool_use_id.clone(),
                        input,
                        reply,
                    }))
                    .map_err(|_| ToolError::msg("harness driver dropped"))?;
                received
                    .await
                    .map_err(|_| ToolError::msg("harness driver dropped before tool result"))
            }
        })
}

struct BridgeModel {
    sender: mpsc::UnboundedSender<Request>,
    known: Arc<HashMap<String, String>>,
    fallback_calls: Arc<Mutex<HashMap<String, (String, Value)>>>,
    config: Mutex<BaseModelConfig>,
}
impl BridgeModel {
    fn new(
        sender: mpsc::UnboundedSender<Request>,
        known: Arc<HashMap<String, String>>,
        fallback_calls: Arc<Mutex<HashMap<String, (String, Value)>>>,
    ) -> Self {
        Self {
            sender,
            known,
            fallback_calls,
            config: Mutex::new(BaseModelConfig::default()),
        }
    }
}
impl Model for BridgeModel {
    fn stream(
        &self,
        request: ModelRequest,
    ) -> BoxStream<'static, ::strands::Result<ModelStreamEvent>> {
        let sender = self.sender.clone();
        let known = self.known.clone();
        let fallback_calls = self.fallback_calls.clone();
        let events = async move {
            let (reply, received) = oneshot::channel();
            if sender
                .send(Request::Model {
                    _sdk_request: request,
                    reply,
                })
                .is_err()
            {
                return vec![Err(::strands::Error::other("harness driver dropped"))];
            }
            match received.await {
                Ok(response) => model_events(response, &known, &fallback_calls),
                Err(_) => vec![Err(::strands::Error::other("harness driver dropped"))],
            }
        };
        Box::pin(futures::stream::once(events).flat_map(futures::stream::iter))
    }
    fn get_config(&self) -> BaseModelConfig {
        self.config.lock().expect("bridge config poisoned").clone()
    }
    fn update_config(&self, config: BaseModelConfig) -> ::strands::Result<()> {
        self.config
            .lock()
            .expect("bridge config poisoned")
            .merge(config);
        Ok(())
    }
}

fn model_events(
    response: ModelResponse,
    known: &HashMap<String, String>,
    fallback_calls: &Mutex<HashMap<String, (String, Value)>>,
) -> Vec<::strands::Result<ModelStreamEvent>> {
    let mut out = vec![Ok(ModelMessageStartEvent::new(Role::Assistant).into())];
    if let Some(text) = response.content {
        out.push(Ok(ModelContentBlockStartEvent::new().into()));
        out.push(Ok(
            ModelContentBlockDeltaEvent::new(TextDelta::new(text)).into()
        ));
        out.push(Ok(ModelContentBlockStopEvent::new().into()));
    }
    let tool_use = !response.tool_calls.is_empty();
    for call in response.tool_calls {
        let (name, input) = match serde_json::from_str::<Value>(&call.arguments) {
            Ok(Value::Object(_)) if known.contains_key(&call.name) => {
                (known[&call.name].clone(), call.arguments)
            }
            _ => {
                fallback_calls
                    .lock()
                    .expect("fallback map poisoned")
                    .insert(
                        call.id.clone(),
                        (
                            call.name.clone(),
                            serde_json::from_str(&call.arguments).unwrap_or(Value::Null),
                        ),
                    );
                (FALLBACK_TOOL.into(), "{}".into())
            }
        };
        out.push(Ok(ModelContentBlockStartEvent::new()
            .with_start(ToolUseStart::new(name, call.id))
            .into()));
        out.push(Ok(ModelContentBlockDeltaEvent::new(
            ToolUseInputDelta::new(input),
        )
        .into()));
        out.push(Ok(ModelContentBlockStopEvent::new().into()));
    }
    out.push(Ok(ModelMessageStopEvent::new(if tool_use {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
    })
    .into()));
    out
}
fn protocol(detail: impl Into<String>) -> HarnessError {
    HarnessError::Unsupported(format!("strands bridge protocol: {}", detail.into()))
}
fn sdk_error(error: ::strands::Error) -> HarnessError {
    HarnessError::Unsupported(format!("strands bridge infrastructure: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(calls: Vec<ToolCall>) -> ModelResponse {
        ModelResponse {
            content: Some("provider text".into()),
            tool_calls: calls,
            finish_reason: Some("stop".into()),
            usage: Default::default(),
            served_model: Some("loopback".into()),
        }
    }

    #[tokio::test]
    async fn sdk_agent_uses_provider_response_then_real_tool_callback() {
        let tool = ToolDef {
            name: "read_file".into(),
            description: "read a fixture".into(),
            parameters: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
        };
        let call = ToolCall {
            id: "provider-call-1".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"fixture"}"#.into(),
        };
        let got = drive(vec![tool], async move |mut driver| {
            assert!(matches!(driver.next().await?, Callback::Model));
            driver.respond_model(response(vec![call]))?;
            assert!(matches!(driver.next().await?, Callback::Tool));
            driver.tool_done("actual Harness result".into())?;
            assert!(matches!(driver.next().await?, Callback::Model));
            driver.finish_model(response(vec![])).await?;
            Ok::<_, HarnessError>(())
        })
        .await;
        assert!(got.is_ok(), "{got:?}");
        assert!(got.unwrap().is_ok());
    }

    #[tokio::test]
    async fn sdk_projection_does_not_accumulate_previous_rounds() {
        let result = drive(vec![], async |mut driver| {
            for i in 0..12 {
                assert!(matches!(driver.next().await?, Callback::Model));
                assert!(
                    driver.projected_messages <= 2,
                    "SDK retained {} messages at round {i}",
                    driver.projected_messages
                );
                driver.respond_model(response(vec![ToolCall {
                    id: format!("call-{i}"),
                    name: "not_granted".into(),
                    arguments: "null".into(),
                }]))?;
                assert!(matches!(driver.next().await?, Callback::Tool));
                driver.tool_done("x".repeat(32 * 1024))?;
            }
            assert!(matches!(driver.next().await?, Callback::Model));
            assert!(driver.projected_messages <= 2);
            driver.finish_model(response(vec![])).await
        })
        .await;
        result.unwrap().unwrap();
    }
}
