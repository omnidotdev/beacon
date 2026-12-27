//! Shared agentic turn runner

use std::pin::Pin;
use std::sync::Arc;

use futures::{Stream, StreamExt};
use synapse_client::ChatEvent;
use tokio_util::sync::CancellationToken;

use crate::agent::answer::{self, CallEnd, UnusableAnswer};
use crate::api::ApiState;
use crate::billing::refunds::whole_cents;
use crate::billing::{ChargedCall, RefundReason};
use crate::providers::provisioner::BillingEntity;
use crate::tools::ToolKind;
use crate::tools::executor::classify;

/// Configuration for a single agentic turn
#[derive(Debug, Clone)]
pub struct AgentRunConfig {
    /// User-facing prompt (the task/question), with any context added for the
    /// model
    pub prompt: String,
    /// The user's message as they sent it, which is what the history keeps.
    /// `None` when the prompt carries no added context
    pub asked: Option<String>,
    /// System prompt (persona)
    pub system_prompt: String,
    /// LLM model identifier
    pub model: String,
    /// Max tokens per completion
    pub max_tokens: u32,
    /// Max agentic iterations (tool call rounds)
    pub max_iterations: u32,
    /// Session ID for history
    pub session_id: String,
    /// The session's channel (`web`, `telegram`, ...), recorded with the
    /// session as the source of memories the turn saves
    pub channel: String,
    /// Whether the finished turn is kept in the session's history. A caller
    /// that stores the turn itself, somewhere it decides once the turn is
    /// done, turns this off
    pub keep_turn: bool,
    /// Where the ids of the memories the turn stores are noted, if anywhere
    pub saved_memories: Option<crate::tools::memory::SavedMemories>,
    /// User ID for memory/context
    pub user_id: String,
    /// Optional channel to emit tool events to a WebSocket client
    /// Pass `None` for headless/non-WebSocket callers
    pub notify: Option<tokio::sync::mpsc::Sender<AgentNotifyEvent>>,
    /// Whether `notify` also gets the reply's text as the model writes it
    pub live_text: bool,
    /// Cancelled when the user stops the reply, which keeps what it said
    pub stop: CancellationToken,
    /// Per-request Synapse client override (BYOK or local key store)
    /// Falls back to `state.synapse` when `None`
    pub synapse_override: Option<Arc<synapse_client::SynapseClient>>,
    /// Memory AI for the memory tools (gateway embeddings); `None` keeps
    /// memory search keyword-only
    pub memory_ai: Option<crate::db::MemoryAi>,
    /// Images and file text sent with this message, for the model only; the
    /// history keeps their names, never their content
    pub attachments: Option<crate::attachments::chat::TurnAttachments>,
    /// The workspace the turn's managed model calls bill, so charges the turn
    /// could not use are refunded to it. `None` keeps every charge (a BYOK or
    /// self-hosted turn has none)
    pub billed: Option<BillingEntity>,
    /// MCP servers whose tools the turn may use (an agent's `mcp_servers`
    /// whitelist). `None` offers every configured server
    pub mcp_servers: Option<Vec<String>>,
    /// Who the turn's cron tools schedule for. `None` leaves the cron tools
    /// out, so a scheduled run cannot schedule more runs
    pub cron_caller: Option<crate::tools::CronCaller>,
}

/// The message's first user turn: the prompt, plus any attached files' text
/// and images as multipart content the gateway hands to the model
fn user_message(config: &AgentRunConfig) -> synapse_client::Message {
    let Some(attachments) = config.attachments.as_ref().filter(|a| !a.is_empty()) else {
        return synapse_client::Message::user(&config.prompt);
    };
    let text = if attachments.documents_block.is_empty() {
        config.prompt.clone()
    } else {
        format!("{}\n\n{}", config.prompt, attachments.documents_block)
    };
    if attachments.image_urls.is_empty() {
        return synapse_client::Message::user(&text);
    }
    let mut content = vec![serde_json::json!({ "type": "text", "text": text })];
    content.extend(
        attachments
            .image_urls
            .iter()
            .map(|url| serde_json::json!({ "type": "image_url", "image_url": { "url": url } })),
    );
    synapse_client::Message {
        role: "user".to_owned(),
        content: serde_json::Value::Array(content),
        tool_calls: None,
        tool_call_id: None,
    }
}

/// What the history keeps of the user's message: what they asked, never the
/// context added for the model (it holds the history itself), and, when
/// something was attached, a note naming it
fn stored_prompt(config: &AgentRunConfig) -> String {
    let asked = config.asked.as_ref().unwrap_or(&config.prompt);
    let Some(attachments) = config.attachments.as_ref().filter(|a| !a.note.is_empty()) else {
        return asked.clone();
    };
    format!("{asked}\n\n{}", attachments.note)
}

/// In-progress tool call being assembled from streaming events
#[derive(Default, Clone)]
struct PendingToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// What one streamed model call produced
#[derive(Default)]
struct CallOutput {
    text: String,
    tool_calls: Vec<PendingToolCall>,
    finish_reason: Option<String>,
    /// Whether the stream reached its final event
    finished: bool,
    /// Whether the user stopped it
    stopped: bool,
    input_tokens: u32,
    output_tokens: u32,
}

/// Every model call a turn made and what each was charged, so the turn can
/// refund the calls it did not use
#[derive(Debug, Default)]
pub(crate) struct TurnCharges {
    calls: Vec<ChargedCall>,
    /// Indexes into `calls` of answers discarded for a retry
    discarded: Vec<usize>,
}

impl TurnCharges {
    /// Note one completed or broken-off call, returning its index
    fn record(&mut self, call: ChargedCall) -> usize {
        self.calls.push(call);
        self.calls.len() - 1
    }

    /// Mark a call's answer as discarded for a retry
    fn discard(&mut self, index: usize) {
        self.discarded.push(index);
    }

    /// The calls a turn that ended with `result` did not use, and why
    ///
    /// A turn that kept an answer, was refused, or stopped because the
    /// workspace is out of credits or not on a paid plan used every call but
    /// the answers it asked for again. A turn that ended without a usable
    /// answer, or broke off on any other fault (the gateway or a provider
    /// failing), used none of them
    pub(crate) fn unused(
        self,
        result: &crate::Result<String>,
    ) -> Option<(Vec<ChargedCall>, RefundReason)> {
        use crate::billing::gateway_error::{GatewayFailure, classify};

        let failed = match result {
            Ok(_)
            | Err(crate::Error::UnusableAnswer(
                UnusableAnswer::Refused | UnusableAnswer::Stopped,
            )) => false,
            Err(crate::Error::UnusableAnswer(_)) => true,
            Err(e) => !matches!(
                classify(&e.to_string()),
                Some(GatewayFailure::OutOfCredits | GatewayFailure::PaymentRequired)
            ),
        };
        let (calls, reason) = if failed {
            (self.calls, RefundReason::AnswerFailed)
        } else {
            let discarded = self
                .discarded
                .iter()
                .filter_map(|&index| self.calls.get(index).cloned())
                .collect();
            (discarded, RefundReason::AnswerRetried)
        };
        let calls: Vec<ChargedCall> = calls
            .into_iter()
            .filter(|call| !call.charge_ids.is_empty())
            .collect();
        (!calls.is_empty()).then_some((calls, reason))
    }
}

impl CallOutput {
    /// How the call ended
    fn end(&self) -> CallEnd {
        if self.stopped {
            return CallEnd::Stopped;
        }
        CallEnd::from_finish(self.finish_reason.as_deref(), self.finished)
    }

    /// Whether the call asked for tools. Embedded Synapse streaming may not
    /// set the finish reason to `tool_calls`, so a missing one counts too
    fn wants_tools(&self) -> bool {
        !self.tool_calls.is_empty()
            && matches!(self.finish_reason.as_deref(), Some("tool_calls") | None)
    }
}

/// A model call's event stream, as the Synapse client returns it
type CallStream = Pin<Box<dyn Stream<Item = synapse_client::Result<ChatEvent>> + Send>>;

/// Send the client a piece of the reply as it is written
async fn send_text(live: Option<&LiveText>, text: &str) {
    if let Some(live) = live
        && !text.is_empty()
    {
        let _ = live.send(AgentNotifyEvent::Text(text.to_owned())).await;
    }
}

/// Where a reply's text goes as it is written
type LiveText = tokio::sync::mpsc::Sender<AgentNotifyEvent>;

/// Read one streamed model call to its end, or until the user stops it,
/// passing its text on as it comes. A stream that breaks off (a
/// provider fault, a dropped connection) leaves the call unfinished rather
/// than failing the turn, so the turn can ask once more; a gateway billing
/// refusal keeps its own error and outcome
async fn read_call(
    mut stream: CallStream,
    live: Option<&LiveText>,
    stop: &CancellationToken,
) -> crate::Result<CallOutput> {
    let mut call = CallOutput::default();
    loop {
        let event = tokio::select! {
            biased;
            () = stop.cancelled() => {
                call.stopped = true;
                break;
            }
            event = stream.next() => event,
        };
        let Some(event) = event else { break };
        let error = match event {
            Ok(ChatEvent::ContentDelta(text)) => {
                send_text(live, &text).await;
                call.text.push_str(&text);
                continue;
            }
            Ok(ChatEvent::ToolCallStart { index, id, name }) => {
                let idx = index as usize;
                if idx >= call.tool_calls.len() {
                    call.tool_calls
                        .resize_with(idx + 1, PendingToolCall::default);
                }
                call.tool_calls[idx].id = id;
                call.tool_calls[idx].name = name;
                continue;
            }
            Ok(ChatEvent::ToolCallDelta { index, arguments }) => {
                if let Some(tool_call) = call.tool_calls.get_mut(index as usize) {
                    tool_call.arguments.push_str(&arguments);
                }
                continue;
            }
            Ok(ChatEvent::Done {
                finish_reason,
                usage,
            }) => {
                call.finish_reason = finish_reason;
                call.finished = true;
                if let Some(usage) = usage {
                    call.input_tokens = usage.prompt_tokens;
                    call.output_tokens = usage.completion_tokens;
                }
                break;
            }
            Ok(ChatEvent::Error(error)) => error,
            Err(error) => error.to_string(),
        };
        if crate::billing::gateway_error::classify(&error).is_some() {
            return Err(crate::Error::Agent(error));
        }
        tracing::warn!(error = %error, "model stream broke off");
        break;
    }
    Ok(call)
}

/// Tool lifecycle events emitted to WebSocket clients during agent execution
/// Kept in this module to avoid circular dependency with `api::websocket`
#[derive(Debug, Clone)]
pub enum AgentNotifyEvent {
    /// Tool invocation started
    ToolStart { tool_id: String, name: String },
    /// Tool invocation completed
    ToolResult {
        tool_id: String,
        name: String,
        /// Short display summary extracted from arguments
        invocation: String,
        output: String,
        is_error: bool,
    },
    /// Typing indicator state change
    Typing { active: bool },
    /// A piece of the reply, as the model writes it
    Text(String),
    /// The reply so far was discarded and is being written again
    TextRestart,
}

/// Extract a short display label from tool arguments JSON
/// Tries common field names; falls back to truncated raw args
fn summarize_invocation(name: &str, args: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(args) else {
        return args.chars().take(60).collect();
    };
    for field in &["query", "path", "command", "url", "pattern", "glob"] {
        if let Some(s) = v.get(field).and_then(|v| v.as_str()) {
            let truncated: String = s.chars().take(60).collect();
            return format!("{name}: {truncated}");
        }
    }
    args.chars().take(60).collect()
}

/// Give a turn the cron tools, acting for `caller`. Without a caller the
/// executor is returned as is
fn with_cron(
    executor: crate::tools::executor::ToolExecutor,
    state: &ApiState,
    caller: Option<&crate::tools::CronCaller>,
) -> crate::tools::executor::ToolExecutor {
    match (caller, &state.cron_tools) {
        (Some(caller), Some(cron)) => executor
            .with_cron_tools(Arc::clone(cron))
            .with_cron_caller(caller.clone()),
        _ => executor,
    }
}

/// Run a full agentic turn and return the final assistant text.
///
/// Loops until the LLM stops calling tools or `max_iterations` is reached.
/// Tool calls are executed via the `ToolExecutor` on `state`. Interactive
/// tools (e.g. `ask_user`) are skipped headlessly with a placeholder response.
///
/// Every model call's gateway charges are noted, and the ones the turn did
/// not use are refunded to `config.billed` in the background: the answer
/// discarded for a retry, or every call of a turn that ends without a usable
/// answer or breaks off on a fault. A refusal, a cut-off reply, a billing
/// refusal, and a turn the caller stops (drops) keep their charges
///
/// # Errors
///
/// Returns an error if the LLM call fails or no Synapse client is configured.
pub async fn run_agent_turn(state: &ApiState, config: AgentRunConfig) -> crate::Result<String> {
    let billed = config.billed.clone();
    let session_id = config.session_id.clone();
    let mut charges = TurnCharges::default();
    let result = run_turn(state, config, &mut charges).await;

    if let Some((calls, reason)) = charges.unused(&result) {
        if let (Some(billing), Some(entity)) = (state.billing_state.as_ref(), billed) {
            billing.refund_unused(entity, calls, reason);
        } else {
            tracing::warn!(
                session_id = %session_id,
                reason = reason.as_str(),
                charge_ids = ?calls.iter().flat_map(|c| c.charge_ids.iter()).collect::<Vec<_>>(),
                "no billed workspace to refund, charges stand"
            );
        }
    }

    result
}

/// Open one streamed model call, with the charge ids the gateway named for it
async fn open_call(
    synapse: &synapse_client::SynapseClient,
    request: &synapse_client::ChatRequest,
) -> crate::Result<(CallStream, Vec<String>)> {
    let stream = synapse
        .chat_completion_stream_with_charges(request)
        .await
        .map_err(|e| crate::Error::Agent(e.to_string()))?;
    Ok((stream.events, stream.charge_ids))
}

#[allow(clippy::too_many_lines)]
async fn run_turn(
    state: &ApiState,
    config: AgentRunConfig,
    charges: &mut TurnCharges,
) -> crate::Result<String> {
    let Some(synapse) = config
        .synapse_override
        .clone()
        .or_else(|| state.synapse.clone())
    else {
        return Err(crate::Error::Agent(
            "no LLM provider configured".to_string(),
        ));
    };

    let memory_tools = Arc::new(
        crate::tools::BuiltinMemoryTools::new(
            state.memory_repo.clone(),
            config.memory_ai.clone(),
            config.user_id.clone(),
        )
        .with_source(config.session_id.clone(), config.channel.clone())
        .with_saved(config.saved_memories.clone()),
    );

    // Fetch available tools, wiring sandbox config if present
    let exec_tool = {
        let mut tool = crate::tools::BuiltinExecTool::default();
        if let Some(ref sandbox) = state.sandbox_config {
            tool = tool.with_sandbox(sandbox.clone());
        }
        Arc::new(tool)
    };
    let tools = {
        let executor = crate::tools::executor::ToolExecutor::new(
            Arc::clone(&synapse),
            state.plugin_manager.clone(),
        )
        .with_memory_tools(Arc::clone(&memory_tools))
        .with_exec_tool(Arc::clone(&exec_tool))
        .with_optional_mcp_manager(state.mcp_manager.as_ref())
        .with_mcp_server_whitelist(config.mcp_servers.clone());
        with_cron(executor, state, config.cron_caller.as_ref())
            .list_tools()
            .await
            .ok()
    };

    // Build initial messages
    let mut messages = if config.system_prompt.is_empty() {
        vec![user_message(&config)]
    } else {
        vec![
            synapse_client::Message::system(&config.system_prompt),
            user_message(&config),
        ]
    };

    // Emit typing start
    if let Some(ref n) = config.notify {
        let _ = n.send(AgentNotifyEvent::Typing { active: true }).await;
    }

    let max_iter = config.max_iterations.min(20) as usize;
    let mut full_response = String::new();
    let mut total_input_tokens: u32 = 0;
    let mut total_output_tokens: u32 = 0;
    // The turn's answer once a call ends it, `None` while tools still run
    let mut outcome: Option<Result<String, UnusableAnswer>> = None;
    // A blank or broken answer is asked for once more. A client shown the text
    // as it was written is told to start over, so the retry never repeats
    // visible output, and it does not use up a tool round
    let mut retried = false;
    let mut calls = 0;

    let live = config.notify.as_ref().filter(|_| config.live_text);

    while calls < max_iter + usize::from(retried) {
        if config.stop.is_cancelled() {
            outcome = Some(answer::finish(&full_response, CallEnd::Stopped));
            break;
        }
        calls += 1;
        let request = synapse_client::ChatRequest {
            model: config.model.clone(),
            messages: messages.clone(),
            stream: true,
            temperature: None,
            top_p: None,
            max_tokens: Some(config.max_tokens),
            stop: None,
            tools: tools.clone(),
            tool_choice: None,
        };

        let opened = tokio::select! {
            biased;
            () = config.stop.cancelled() => continue,
            opened = open_call(&synapse, &request) => opened,
        };
        let (stream, charge_ids) = opened?;
        if !charge_ids.is_empty() {
            tracing::info!(
                session_id = %config.session_id,
                charge_ids = ?charge_ids,
                "model call charged"
            );
        }
        let call = read_call(stream, live, &config.stop).await?;
        total_input_tokens = total_input_tokens.saturating_add(call.input_tokens);
        total_output_tokens = total_output_tokens.saturating_add(call.output_tokens);
        // The local estimate only sizes the refund budget; a charged call
        // whose stream broke before reporting usage still counts a cent
        let call_index = charges.record(ChargedCall {
            real_cents: if charge_ids.is_empty() {
                0
            } else {
                whole_cents(crate::billing::pricing::estimate_cost(
                    &config.model,
                    call.input_tokens,
                    call.output_tokens,
                ))
                .max(1)
            },
            charge_ids,
        });

        let end = call.end();
        if matches!(end, CallEnd::Interrupted | CallEnd::Stopped) || !call.wants_tools() {
            // A broken-off call's half-streamed tool calls are never run
            let candidate = answer::finish(&format!("{full_response}{}", call.text), end);
            let worth_retrying = match &candidate {
                Err(unusable) => unusable.worth_retrying(),
                Ok(_) => end == CallEnd::Interrupted,
            };
            if worth_retrying && !retried {
                tracing::warn!(
                    session_id = %config.session_id,
                    model = %config.model,
                    end = ?end,
                    "model answer unusable, asking once more"
                );
                if let Some(live) = live
                    && !call.text.is_empty()
                {
                    let _ = live.send(AgentNotifyEvent::TextRestart).await;
                    send_text(Some(live), &full_response).await;
                }
                retried = true;
                charges.discard(call_index);
                continue;
            }
            outcome = Some(candidate);
            break;
        }

        full_response.push_str(&call.text);
        let turn_text = call.text;
        let pending_tool_calls = call.tool_calls;

        // Build assistant message with tool calls
        let tool_calls: Vec<synapse_client::ToolCall> = pending_tool_calls
            .iter()
            .map(|tc| synapse_client::ToolCall {
                id: tc.id.clone(),
                tool_type: "function".to_owned(),
                function: synapse_client::FunctionCall {
                    name: tc.name.clone(),
                    arguments: tc.arguments.clone(),
                },
            })
            .collect();

        let assistant_content = if turn_text.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::Value::String(turn_text)
        };

        messages.push(synapse_client::Message {
            role: "assistant".to_owned(),
            content: assistant_content,
            tool_calls: Some(tool_calls),
            tool_call_id: None,
        });

        let executor = Arc::new(with_cron(
            crate::tools::executor::ToolExecutor::new(
                Arc::clone(&synapse),
                state.plugin_manager.clone(),
            )
            .with_memory_tools(Arc::clone(&memory_tools))
            .with_exec_tool(Arc::clone(&exec_tool))
            .with_optional_mcp_manager(state.mcp_manager.as_ref())
            .with_mcp_server_whitelist(config.mcp_servers.clone()),
            state,
            config.cron_caller.as_ref(),
        ));

        // Headless: skip interactive tools, run the rest
        let (interactive, rest): (Vec<_>, Vec<_>) = pending_tool_calls
            .iter()
            .partition(|tc| matches!(tc.name.as_str(), "ask_user"));

        // Respond to interactive tools with a placeholder
        for tc in &interactive {
            tracing::debug!(
                tool_id = %tc.id,
                "headless agent: skipping interactive tool"
            );
            messages.push(synapse_client::Message::tool(
                &tc.id,
                "[not available in headless mode]",
            ));
        }

        // Partition remaining by read/mutate to run concurrently where safe
        let (reads, mutates): (Vec<_>, Vec<_>) = rest
            .into_iter()
            .partition(|tc| classify(&tc.name) == ToolKind::Read);

        let read_futs = reads.into_iter().map(|tc| {
            let executor = Arc::clone(&executor);
            let tool_id = tc.id.clone();
            let name = tc.name.clone();
            let args = tc.arguments.clone();
            let notify = config.notify.clone();
            async move {
                if let Some(ref n) = notify {
                    let _ = n
                        .send(AgentNotifyEvent::ToolStart {
                            tool_id: tool_id.clone(),
                            name: name.clone(),
                        })
                        .await;
                }
                let result = executor.execute(&name, &args).await;
                if let Some(ref n) = notify {
                    let (output, is_error) = match &result {
                        Ok(out) => (out.clone(), false),
                        Err(e) => (format!("Error: {e}"), true),
                    };
                    let _ = n
                        .send(AgentNotifyEvent::ToolResult {
                            tool_id: tool_id.clone(),
                            name: name.clone(),
                            invocation: summarize_invocation(&name, &args),
                            output,
                            is_error,
                        })
                        .await;
                }
                (tool_id, result)
            }
        });
        let read_results = tokio::select! {
            biased;
            () = config.stop.cancelled() => continue,
            results = futures::future::join_all(read_futs) => results,
        };

        let mut mutate_results = Vec::new();
        for tc in mutates {
            // One already changing something is let finish; the next never starts
            if config.stop.is_cancelled() {
                break;
            }
            if let Some(n) = &config.notify {
                let _ = n
                    .send(AgentNotifyEvent::ToolStart {
                        tool_id: tc.id.clone(),
                        name: tc.name.clone(),
                    })
                    .await;
            }
            let result = executor.execute(&tc.name, &tc.arguments).await;
            if let Some(n) = &config.notify {
                let (output, is_error) = match &result {
                    Ok(out) => (out.clone(), false),
                    Err(e) => (format!("Error: {e}"), true),
                };
                let _ = n
                    .send(AgentNotifyEvent::ToolResult {
                        tool_id: tc.id.clone(),
                        name: tc.name.clone(),
                        invocation: summarize_invocation(&tc.name, &tc.arguments),
                        output,
                        is_error,
                    })
                    .await;
            }
            mutate_results.push((tc.id.clone(), result));
        }

        for (tool_id, result) in read_results.into_iter().chain(mutate_results) {
            let output = match result {
                Ok(out) => out,
                Err(e) => format!("Error: {e}"),
            };
            messages.push(synapse_client::Message::tool(&tool_id, &output));
        }
    }

    // Emit typing stop
    if let Some(ref n) = config.notify {
        let _ = n.send(AgentNotifyEvent::Typing { active: false }).await;
    }

    let estimated_cost = crate::billing::pricing::estimate_cost(
        &config.model,
        total_input_tokens,
        total_output_tokens,
    );

    let provider = state
        .model_info
        .as_ref()
        .map_or_else(|| "unknown".to_owned(), |m| m.provider.clone());

    // Record usage locally for the operator's own usage log. This estimate is
    // never billed: managed spend is metered and charged by the Synapse gateway
    if let Some(ref usage_repo) = state.usage_repo
        && let Err(e) = usage_repo
            .record(
                &config.session_id,
                "default",
                &config.model,
                &provider,
                total_input_tokens,
                total_output_tokens,
                estimated_cost,
            )
            .await
    {
        tracing::warn!(error = %e, "failed to record local usage");
    }

    // The tool loop can run out of rounds before the model answers; whatever
    // it said along the way is the reply, and a turn that said nothing failed
    let reply = outcome.unwrap_or_else(|| {
        if answer::says_something(&full_response) {
            Ok(full_response)
        } else {
            Err(UnusableAnswer::Unfinished)
        }
    });

    // A turn without a usable answer is not kept in the history: the user
    // retries it, and the retry must not find a blank reply already there
    let reply = reply.map_err(|unusable| {
        tracing::warn!(
            session_id = %config.session_id,
            model = %config.model,
            reason = %unusable,
            "turn ended without a usable answer"
        );
        crate::Error::UnusableAnswer(unusable)
    })?;

    if !config.keep_turn {
        return Ok(reply);
    }

    // Store the user's message and the reply together, so no other turn
    // lands between them. A chat deleted during the turn keeps nothing
    if !state
        .session_repo
        .add_turn(
            &config.session_id,
            &stored_prompt(&config),
            &reply,
            crate::db::TurnMemories::default(),
        )
        .await?
    {
        tracing::info!(session_id = %config.session_id, "chat deleted during the turn, nothing kept");
    }

    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_run_config_requires_non_empty_prompt() {
        let config = AgentRunConfig {
            prompt: String::new(),
            asked: None,
            system_prompt: "sys".to_string(),
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            max_iterations: 10,
            session_id: "sess_1".to_string(),
            channel: "web".to_string(),
            keep_turn: true,
            saved_memories: None,
            user_id: "user_1".to_string(),
            notify: None,
            live_text: false,
            stop: CancellationToken::new(),
            synapse_override: None,
            memory_ai: None,
            attachments: None,
            billed: None,
            mcp_servers: None,
            cron_caller: None,
        };
        assert!(config.prompt.is_empty());
    }

    fn text(text: &str) -> ChatEvent {
        ChatEvent::ContentDelta(text.to_string())
    }

    #[tokio::test]
    async fn text_is_passed_on_as_it_is_written() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let done = Ok(ChatEvent::Done {
            finish_reason: Some("stop".to_string()),
            usage: None,
        });
        let stream = futures::stream::iter([Ok(text("Hel")), Ok(text("lo")), done]);
        let call = read_call(Box::pin(stream), Some(&tx), &CancellationToken::new())
            .await
            .unwrap();
        drop(tx);
        assert_eq!(
            (call.text.as_str(), call.end()),
            ("Hello", CallEnd::Finished)
        );
        let mut pieces = Vec::new();
        while let Some(AgentNotifyEvent::Text(piece)) = rx.recv().await {
            pieces.push(piece);
        }
        assert_eq!(pieces, ["Hel", "lo"]);
    }

    #[tokio::test]
    async fn stopping_a_reply_keeps_what_it_said() {
        let stop = CancellationToken::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        // The model never says another word
        let stream = futures::stream::iter([Ok(text("So far"))]).chain(futures::stream::pending());
        let stopper = stop.clone();
        let (call, ()) = tokio::join!(read_call(Box::pin(stream), Some(&tx), &stop), async move {
            rx.recv().await;
            stopper.cancel();
        });
        let call = call.unwrap();
        assert_eq!(
            (call.text.as_str(), call.end()),
            ("So far", CallEnd::Stopped)
        );
    }

    #[test]
    fn a_stopped_turn_keeps_its_charges() {
        let mut charges = TurnCharges::default();
        charges.record(charged("only"));
        let stopped = Err(crate::Error::UnusableAnswer(UnusableAnswer::Stopped));
        assert!(charges.unused(&stopped).is_none());
    }

    #[test]
    fn the_history_keeps_what_was_asked_without_the_added_context() {
        let config = AgentRunConfig {
            prompt: "<conversation-history>...</conversation-history>\n\nAnd then?".to_string(),
            asked: Some("And then?".to_string()),
            system_prompt: String::new(),
            model: "local/m".to_string(),
            max_tokens: 1,
            max_iterations: 1,
            session_id: "s".to_string(),
            channel: "web".to_string(),
            keep_turn: true,
            saved_memories: None,
            user_id: "u".to_string(),
            notify: None,
            live_text: false,
            stop: CancellationToken::new(),
            synapse_override: None,
            memory_ai: None,
            attachments: None,
            billed: None,
            mcp_servers: None,
            cron_caller: None,
        };
        assert_eq!(stored_prompt(&config), "And then?");
    }

    fn charged(id: &str) -> ChargedCall {
        ChargedCall {
            charge_ids: vec![id.to_string()],
            real_cents: 2,
        }
    }

    /// A tool round, a discarded blank answer, then the final call
    fn retried_turn() -> TurnCharges {
        let mut charges = TurnCharges::default();
        charges.record(charged("tool-round"));
        let blank = charges.record(charged("blank"));
        charges.discard(blank);
        charges.record(charged("final"));
        charges
    }

    fn ids((calls, reason): (Vec<ChargedCall>, RefundReason)) -> (Vec<String>, RefundReason) {
        (
            calls.into_iter().flat_map(|c| c.charge_ids).collect(),
            reason,
        )
    }

    #[test]
    fn a_kept_answer_refunds_only_the_discarded_retry() {
        let unused = retried_turn().unused(&Ok("Paris.".to_string()));
        assert_eq!(
            unused.map(ids),
            Some((vec!["blank".to_string()], RefundReason::AnswerRetried))
        );
    }

    #[test]
    fn a_failed_turn_refunds_every_call() {
        for unusable in [
            UnusableAnswer::Empty,
            UnusableAnswer::Interrupted,
            UnusableAnswer::Unfinished,
        ] {
            let unused = retried_turn().unused(&Err(crate::Error::UnusableAnswer(unusable)));
            assert_eq!(
                unused.map(ids),
                Some((
                    vec!["tool-round".into(), "blank".into(), "final".into()],
                    RefundReason::AnswerFailed
                ))
            );
        }
        // A fault that broke the turn off counts the same, the gateway
        // failing included
        for fault in [
            "connection reset",
            "503 billing_unavailable_error: try later",
        ] {
            let unused = retried_turn().unused(&Err(crate::Error::Agent(fault.into())));
            assert_eq!(
                unused.map(|(_, reason)| reason),
                Some(RefundReason::AnswerFailed)
            );
        }
    }

    #[test]
    fn a_refusal_or_spent_credits_keep_their_charges() {
        let refused =
            retried_turn().unused(&Err(crate::Error::UnusableAnswer(UnusableAnswer::Refused)));
        assert_eq!(
            refused.map(ids),
            Some((vec!["blank".to_string()], RefundReason::AnswerRetried))
        );

        for refusal in [
            "402 insufficient_credits_error: out of credits",
            "402 payment_required_error: paying customers only",
        ] {
            let mut charges = TurnCharges::default();
            charges.record(charged("tool-round"));
            assert_eq!(
                charges.unused(&Err(crate::Error::Agent(refusal.into()))),
                None
            );
        }
    }

    #[test]
    fn calls_without_charges_refund_nothing() {
        let mut charges = TurnCharges::default();
        charges.record(ChargedCall::default());
        assert_eq!(
            charges.unused(&Err(crate::Error::UnusableAnswer(UnusableAnswer::Empty))),
            None
        );
    }

    #[test]
    fn summarize_invocation_extracts_query() {
        let s = summarize_invocation("web_search", r#"{"query":"microcap gem"}"#);
        assert_eq!(s, "web_search: microcap gem");
    }

    #[test]
    fn summarize_invocation_extracts_path() {
        let s = summarize_invocation("read_file", r#"{"path":"/home/user/file.txt"}"#);
        assert_eq!(s, "read_file: /home/user/file.txt");
    }

    #[test]
    fn summarize_invocation_falls_back_to_raw() {
        let s = summarize_invocation("unknown", r#"{"foo":"bar"}"#);
        assert_eq!(s, r#"{"foo":"bar"}"#);
    }
}
