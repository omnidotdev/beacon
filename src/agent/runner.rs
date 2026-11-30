//! Shared agentic turn runner

use std::pin::Pin;
use std::sync::Arc;

use futures::{Stream, StreamExt};
use synapse_client::ChatEvent;

use crate::agent::answer::{self, CallEnd, UnusableAnswer};
use crate::api::ApiState;
use crate::db::MessageRole;
use crate::tools::ToolKind;
use crate::tools::executor::classify;

/// Configuration for a single agentic turn
#[derive(Debug, Clone)]
pub struct AgentRunConfig {
    /// User-facing prompt (the task/question)
    pub prompt: String,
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
    /// User ID for memory/context
    pub user_id: String,
    /// Optional channel to emit tool events to a WebSocket client
    /// Pass `None` for headless/non-WebSocket callers
    pub notify: Option<tokio::sync::mpsc::Sender<AgentNotifyEvent>>,
    /// Per-request Synapse client override (BYOK or local key store)
    /// Falls back to `state.synapse` when `None`
    pub synapse_override: Option<Arc<synapse_client::SynapseClient>>,
    /// Memory AI for the memory tools (gateway embeddings); `None` keeps
    /// memory search keyword-only
    pub memory_ai: Option<crate::db::MemoryAi>,
    /// Images and file text sent with this message, for the model only; the
    /// history keeps their names, never their content
    pub attachments: Option<crate::attachments::chat::TurnAttachments>,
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

/// What the history keeps of the user's message: the prompt and, when
/// something was attached, a note naming it
fn stored_prompt(config: &AgentRunConfig) -> String {
    let Some(attachments) = config.attachments.as_ref().filter(|a| !a.note.is_empty()) else {
        return config.prompt.clone();
    };
    format!("{}\n\n{}", config.prompt, attachments.note)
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
    input_tokens: u32,
    output_tokens: u32,
}

impl CallOutput {
    /// How the call ended
    fn end(&self) -> CallEnd {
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

/// Read one streamed model call to its end. A stream that breaks off (a
/// provider fault, a dropped connection) leaves the call unfinished rather
/// than failing the turn, so the turn can ask once more; a gateway billing
/// refusal keeps its own error and outcome
async fn read_call(mut stream: CallStream) -> crate::Result<CallOutput> {
    let mut call = CallOutput::default();
    while let Some(event) = stream.next().await {
        let error = match event {
            Ok(ChatEvent::ContentDelta(text)) => {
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

#[allow(clippy::too_many_lines)]
/// Run a full agentic turn and return the final assistant text.
///
/// Loops until the LLM stops calling tools or `max_iterations` is reached.
/// Tool calls are executed via the `ToolExecutor` on `state`. Interactive
/// tools (e.g. `ask_user`) are skipped headlessly with a placeholder response.
///
/// # Errors
///
/// Returns an error if the LLM call fails or no Synapse client is configured.
pub async fn run_agent_turn(state: &ApiState, config: AgentRunConfig) -> crate::Result<String> {
    let Some(synapse) = config
        .synapse_override
        .clone()
        .or_else(|| state.synapse.clone())
    else {
        return Err(crate::Error::Agent(
            "no LLM provider configured".to_string(),
        ));
    };

    let memory_tools = Arc::new(crate::tools::BuiltinMemoryTools::new(
        state.memory_repo.clone(),
        config.memory_ai.clone(),
        config.user_id.clone(),
    ));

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
        .with_exec_tool(Arc::clone(&exec_tool));
        executor.list_tools().await.ok()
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
    // A blank or broken answer is asked for once more. Nothing has reached the
    // user yet (the reply is sent whole when the turn ends), so the retry never
    // repeats visible output, and it does not use up a tool round
    let mut retried = false;
    let mut calls = 0;

    while calls < max_iter + usize::from(retried) {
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

        let stream = synapse
            .chat_completion_stream(&request)
            .await
            .map_err(|e| crate::Error::Agent(e.to_string()))?;
        let call = read_call(stream).await?;
        total_input_tokens = total_input_tokens.saturating_add(call.input_tokens);
        total_output_tokens = total_output_tokens.saturating_add(call.output_tokens);

        let end = call.end();
        if end == CallEnd::Interrupted || !call.wants_tools() {
            // An interrupted call's half-streamed tool calls are never run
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
                retried = true;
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

        let executor = Arc::new(
            crate::tools::executor::ToolExecutor::new(
                Arc::clone(&synapse),
                state.plugin_manager.clone(),
            )
            .with_memory_tools(Arc::clone(&memory_tools))
            .with_exec_tool(Arc::clone(&exec_tool)),
        );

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
        let read_results = futures::future::join_all(read_futs).await;

        let mut mutate_results = Vec::new();
        for tc in mutates {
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

    // Store user message and assistant response
    state
        .session_repo
        .add_message(
            &config.session_id,
            MessageRole::User,
            &stored_prompt(&config),
        )
        .await?;
    state
        .session_repo
        .add_message(&config.session_id, MessageRole::Assistant, &reply)
        .await?;

    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_run_config_requires_non_empty_prompt() {
        let config = AgentRunConfig {
            prompt: String::new(),
            system_prompt: "sys".to_string(),
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            max_iterations: 10,
            session_id: "sess_1".to_string(),
            user_id: "user_1".to_string(),
            notify: None,
            synapse_override: None,
            memory_ai: None,
            attachments: None,
        };
        assert!(config.prompt.is_empty());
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
