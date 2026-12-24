//! Cron tools for scheduling recurring tasks
//!
//! Provides agent-accessible tools for scheduling, listing, and canceling
//! recurring tasks through either the Vortex scheduling service or a local
//! in-process scheduler

use std::sync::Arc;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use agent_core::tools::{ToolKind, ToolProvider};

use crate::Result;
use crate::cron::{CronAction, LocalScheduler};
use crate::integrations::{ScheduleRequest, VortexClient};

/// Backend for cron scheduling operations
#[derive(Debug, Clone)]
pub enum CronBackend {
    /// Remote Vortex scheduling service
    Vortex {
        /// Vortex API client
        client: VortexClient,
        /// Base URL for callbacks
        callback_base_url: String,
    },
    /// Local in-process scheduler
    Local(Arc<LocalScheduler>),
}

/// Tools for managing scheduled tasks
#[derive(Debug, Clone)]
pub struct CronTools {
    /// Scheduling backend
    backend: CronBackend,
}

impl CronTools {
    /// Create a new `CronTools` instance with a Vortex backend
    ///
    /// # Arguments
    ///
    /// * `vortex` - Configured Vortex client
    /// * `callback_base_url` - Base URL where Vortex will send callbacks
    #[must_use]
    pub fn new(vortex: VortexClient, callback_base_url: impl Into<String>) -> Self {
        Self {
            backend: CronBackend::Vortex {
                client: vortex,
                callback_base_url: callback_base_url.into(),
            },
        }
    }

    /// Create a new `CronTools` instance with a local scheduler backend
    #[must_use]
    pub const fn local(scheduler: Arc<LocalScheduler>) -> Self {
        Self {
            backend: CronBackend::Local(scheduler),
        }
    }

    /// Schedule a recurring task
    ///
    /// # Arguments
    ///
    /// * `cron` - Cron expression (e.g., "0 9 * * MON" for 9 AM every Monday)
    /// * `action` - Action type to trigger (e.g., `remind`, `check_in`)
    /// * `payload` - Arbitrary JSON data to include in callback
    ///
    /// # Returns
    ///
    /// The schedule ID on success
    ///
    /// # Errors
    ///
    /// Returns an error if the scheduling operation fails
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let tools = CronTools::new(vortex, "http://localhost:8080/webhooks/vortex");
    /// let id = tools.schedule(
    ///     "0 9 * * MON",
    ///     "remind",
    ///     serde_json::json!({ "message": "Weekly standup" }),
    /// ).await?;
    /// ```
    pub async fn schedule(
        &self,
        cron: &str,
        action: &str,
        payload: serde_json::Value,
    ) -> Result<String> {
        match &self.backend {
            CronBackend::Vortex {
                client,
                callback_base_url,
            } => {
                let request = ScheduleRequest {
                    cron: cron.to_string(),
                    callback_url: callback_base_url.clone(),
                    action: action.to_string(),
                    payload,
                    description: None,
                    timezone: None,
                };

                let schedule = client.schedule(&request).await?;
                Ok(schedule.id)
            }
            CronBackend::Local(scheduler) => {
                let cron_action = CronAction::Webhook {
                    url: action.to_string(),
                    payload: Some(payload),
                };
                let job = scheduler.schedule(cron, cron_action, None, None).await?;
                Ok(job.id)
            }
        }
    }

    /// Schedule a recurring task with additional options
    ///
    /// # Arguments
    ///
    /// * `params` - Full schedule parameters
    ///
    /// # Returns
    ///
    /// The schedule ID on success
    ///
    /// # Errors
    ///
    /// Returns an error if the scheduling operation fails
    pub async fn schedule_with_options(&self, params: ScheduleParams) -> Result<String> {
        match &self.backend {
            CronBackend::Vortex {
                client,
                callback_base_url,
            } => {
                let request = ScheduleRequest {
                    cron: params.cron,
                    callback_url: callback_base_url.clone(),
                    action: params.action,
                    payload: params.payload,
                    description: params.description,
                    timezone: params.timezone,
                };

                let schedule = client.schedule(&request).await?;
                Ok(schedule.id)
            }
            CronBackend::Local(scheduler) => {
                let cron_action = local_action(params.action, params.payload)?;
                let job = scheduler
                    .schedule(
                        &params.cron,
                        cron_action,
                        params.description,
                        params.timezone,
                    )
                    .await?;
                Ok(job.id)
            }
        }
    }

    /// List all scheduled tasks
    ///
    /// # Errors
    ///
    /// Returns an error if the listing operation fails
    pub async fn list(&self) -> Result<Vec<ScheduleInfo>> {
        match &self.backend {
            CronBackend::Vortex { client, .. } => {
                let schedules = client.list_schedules().await?;

                let infos = schedules
                    .into_iter()
                    .map(|s| ScheduleInfo {
                        id: s.id,
                        cron: s.cron,
                        action: s.action,
                        next_run: s.next_run.map(|dt| dt.to_rfc3339()),
                        description: s.description,
                        active: s.active,
                    })
                    .collect();

                Ok(infos)
            }
            CronBackend::Local(scheduler) => {
                let jobs = scheduler.list().await;

                let infos = jobs
                    .into_iter()
                    .map(|job| {
                        let next_run = croner::Cron::new(&job.schedule)
                            .parse()
                            .ok()
                            .and_then(|c| c.find_next_occurrence(&Utc::now(), false).ok())
                            .map(|dt| dt.to_rfc3339());

                        let action = match &job.action {
                            CronAction::AgentPrompt { channel, .. } => channel.clone(),
                            CronAction::Webhook { url, .. } => url.clone(),
                        };

                        ScheduleInfo {
                            id: job.id,
                            cron: job.schedule,
                            action,
                            next_run,
                            description: job.description,
                            active: true,
                        }
                    })
                    .collect();

                Ok(infos)
            }
        }
    }

    /// Cancel a scheduled task
    ///
    /// # Arguments
    ///
    /// * `schedule_id` - ID of the schedule to cancel
    ///
    /// # Errors
    ///
    /// Returns an error if the cancellation fails
    pub async fn cancel(&self, schedule_id: &str) -> Result<()> {
        match &self.backend {
            CronBackend::Vortex { client, .. } => client.cancel_schedule(schedule_id).await,
            CronBackend::Local(scheduler) => scheduler.cancel(schedule_id).await,
        }
    }

    /// Get details of a specific schedule
    ///
    /// # Arguments
    ///
    /// * `schedule_id` - ID of the schedule to retrieve
    ///
    /// # Errors
    ///
    /// Returns an error if the schedule is not found or the lookup fails
    pub async fn get(&self, schedule_id: &str) -> Result<ScheduleInfo> {
        match &self.backend {
            CronBackend::Vortex { client, .. } => {
                let schedule = client.get_schedule(schedule_id).await?;

                Ok(ScheduleInfo {
                    id: schedule.id,
                    cron: schedule.cron,
                    action: schedule.action,
                    next_run: schedule.next_run.map(|dt| dt.to_rfc3339()),
                    description: schedule.description,
                    active: schedule.active,
                })
            }
            CronBackend::Local(scheduler) => {
                let job = scheduler.get(schedule_id).await.ok_or_else(|| {
                    crate::Error::NotFound(format!("cron job not found: {schedule_id}"))
                })?;

                let next_run = croner::Cron::new(&job.schedule)
                    .parse()
                    .ok()
                    .and_then(|c| c.find_next_occurrence(&Utc::now(), false).ok())
                    .map(|dt| dt.to_rfc3339());

                let action = match &job.action {
                    CronAction::AgentPrompt { channel, .. } => channel.clone(),
                    CronAction::Webhook { url, .. } => url.clone(),
                };

                Ok(ScheduleInfo {
                    id: job.id,
                    cron: job.schedule,
                    action,
                    next_run,
                    description: job.description,
                    active: true,
                })
            }
        }
    }
}

/// The local job for a scheduled action. `agent_run` becomes a headless
/// agent turn; anything else keeps the old webhook shape
fn local_action(action: String, payload: serde_json::Value) -> Result<CronAction> {
    if action != "agent_run" {
        return Ok(CronAction::Webhook {
            url: action,
            payload: Some(payload),
        });
    }

    let text = |key: &str| {
        payload
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(String::from)
    };
    let prompt = text("prompt")
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| crate::Error::Tool("agent_run: payload.prompt is required".to_string()))?;
    let max_iterations = payload
        .get("max_iterations")
        .and_then(serde_json::Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());

    Ok(CronAction::AgentPrompt {
        prompt,
        channel: text("channel").unwrap_or_default(),
        channel_id: text("channel_id"),
        user_id: text("user_id"),
        agent: text("agent"),
        max_iterations,
    })
}

/// Parameters for scheduling a task with full options
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleParams {
    /// Cron expression (e.g., "0 9 * * MON")
    pub cron: String,
    /// Action type (e.g., `remind`, `check_in`)
    pub action: String,
    /// Arbitrary payload data
    pub payload: serde_json::Value,
    /// Optional human-readable description
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional timezone (defaults to UTC)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
}

/// Summary information about a scheduled task
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleInfo {
    /// Unique identifier
    pub id: String,
    /// Cron expression
    pub cron: String,
    /// Action type
    pub action: String,
    /// Next scheduled run time (ISO 8601 string)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_run: Option<String>,
    /// Description
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether the schedule is active
    pub active: bool,
}

/// The authenticated caller a cron tool call acts for
///
/// A schedule fires later as the user named in its payload, so that user, and
/// where the result goes, always come from the caller and never from the
/// model's arguments
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronCaller {
    /// The caller's user id
    pub user_id: String,
    /// Channel the caller is talking on (e.g. `telegram`)
    pub channel: String,
    /// The caller's chat on that channel
    pub channel_id: String,
}

impl CronCaller {
    /// Overwrite the identity fields of a schedule payload with the caller's
    fn stamp(&self, payload: serde_json::Value) -> serde_json::Value {
        let mut payload = match payload {
            serde_json::Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        payload.insert("user_id".to_string(), self.user_id.clone().into());
        payload.insert("channel".to_string(), self.channel.clone().into());
        payload.insert("channel_id".to_string(), self.channel_id.clone().into());
        serde_json::Value::Object(payload)
    }

    /// Whether a schedule's payload belongs to this caller
    fn owns(&self, payload: &serde_json::Value) -> bool {
        payload.get("user_id").and_then(serde_json::Value::as_str) == Some(self.user_id.as_str())
    }
}

impl CronTools {
    /// Whether this backend can scope schedules to a caller. The local
    /// scheduler turns the action into a webhook URL and keeps no owner, so it
    /// is for a single-owner gateway only
    #[must_use]
    pub const fn supports_callers(&self) -> bool {
        matches!(self.backend, CronBackend::Vortex { .. })
    }

    /// Schedule a task for `caller`, with its identity stamped on the payload
    ///
    /// # Errors
    ///
    /// Returns an error if the backend cannot scope schedules or the call fails
    pub async fn schedule_for(
        &self,
        caller: &CronCaller,
        mut params: ScheduleParams,
    ) -> Result<String> {
        if !self.supports_callers() {
            return Err(crate::Error::Tool(
                "scheduling is not available here".to_string(),
            ));
        }
        params.payload = caller.stamp(params.payload);
        self.schedule_with_options(params).await
    }

    /// List the schedules that belong to `caller`
    ///
    /// # Errors
    ///
    /// Returns an error if the backend cannot scope schedules or the call fails
    pub async fn list_for(&self, caller: &CronCaller) -> Result<Vec<ScheduleInfo>> {
        let CronBackend::Vortex { client, .. } = &self.backend else {
            return Err(crate::Error::Tool(
                "scheduling is not available here".to_string(),
            ));
        };
        Ok(client
            .list_schedules()
            .await?
            .into_iter()
            .filter(|s| caller.owns(&s.payload))
            .map(|s| ScheduleInfo {
                id: s.id,
                cron: s.cron,
                action: s.action,
                next_run: s.next_run.map(|dt| dt.to_rfc3339()),
                description: s.description,
                active: s.active,
            })
            .collect())
    }

    /// Look up one of `caller`'s schedules; another user's reads as not found
    ///
    /// # Errors
    ///
    /// Returns an error if the schedule is missing, not the caller's, or the
    /// call fails
    pub async fn get_for(&self, caller: &CronCaller, schedule_id: &str) -> Result<ScheduleInfo> {
        let CronBackend::Vortex { client, .. } = &self.backend else {
            return Err(crate::Error::Tool(
                "scheduling is not available here".to_string(),
            ));
        };
        let schedule = client.get_schedule(schedule_id).await?;
        if !caller.owns(&schedule.payload) {
            return Err(crate::Error::NotFound(format!(
                "cron job not found: {schedule_id}"
            )));
        }
        Ok(ScheduleInfo {
            id: schedule.id,
            cron: schedule.cron,
            action: schedule.action,
            next_run: schedule.next_run.map(|dt| dt.to_rfc3339()),
            description: schedule.description,
            active: schedule.active,
        })
    }

    /// Cancel one of `caller`'s schedules; another user's reads as not found
    ///
    /// # Errors
    ///
    /// Returns an error if the schedule is missing, not the caller's, or the
    /// call fails
    pub async fn cancel_for(&self, caller: &CronCaller, schedule_id: &str) -> Result<()> {
        self.get_for(caller, schedule_id).await?;
        self.cancel(schedule_id).await
    }
}

/// Built-in cron tools wrapper for the tool executor
///
/// Provides tool definitions and dispatch for the LLM to schedule,
/// list, cancel, and inspect cron schedules
pub struct BuiltinCronTools {
    cron: CronTools,
}

impl BuiltinCronTools {
    /// Create a new set of built-in cron tools
    #[must_use]
    pub const fn new(cron: CronTools) -> Self {
        Self { cron }
    }

    /// Return tool definitions for all cron tools
    #[must_use]
    pub fn tool_definitions() -> Vec<synapse_client::ToolDefinition> {
        Self::core_definitions()
            .iter()
            .map(crate::tools::to_synapse_definition)
            .collect()
    }

    /// Return agent-core tool definitions (shared by trait and legacy path)
    fn core_definitions() -> Vec<agent_core::types::Tool> {
        vec![
            agent_core::types::Tool {
                name: "cron_schedule".to_string(),
                description: "Schedule a recurring task. Provide a cron expression, action type, and payload.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "cron": {
                            "type": "string",
                            "description": "Cron expression (e.g., '0 9 * * MON' for 9 AM every Monday)"
                        },
                        "action": {
                            "type": "string",
                            "description": "Action type to trigger (e.g., 'remind', 'check_in'). 'agent_run' runs payload.prompt as a full agent turn and sends you its answer"
                        },
                        "payload": {
                            "type": "object",
                            "description": "Data for the action. For 'agent_run': 'prompt' (required), 'agent' (a configured agent id to run as), 'max_iterations'"
                        },
                        "description": {
                            "type": "string",
                            "description": "Human-readable description of the schedule"
                        },
                        "timezone": {
                            "type": "string",
                            "description": "IANA timezone (e.g., 'America/New_York'). Defaults to UTC"
                        }
                    },
                    "required": ["cron", "action", "payload"]
                }),
            },
            agent_core::types::Tool {
                name: "cron_list".to_string(),
                description: "List all scheduled tasks with their cron expressions and next run times.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {}
                }),
            },
            agent_core::types::Tool {
                name: "cron_cancel".to_string(),
                description: "Cancel a scheduled task by its ID.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "schedule_id": {
                            "type": "string",
                            "description": "ID of the schedule to cancel"
                        }
                    },
                    "required": ["schedule_id"]
                }),
            },
            agent_core::types::Tool {
                name: "cron_get".to_string(),
                description: "Get details of a specific scheduled task by its ID.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "schedule_id": {
                            "type": "string",
                            "description": "ID of the schedule to retrieve"
                        }
                    },
                    "required": ["schedule_id"]
                }),
            },
        ]
    }

    /// Execute a named cron tool
    ///
    /// # Errors
    ///
    /// Returns error if arguments are malformed or the backend call fails
    pub async fn execute(&self, name: &str, arguments: &str) -> crate::Result<String> {
        self.dispatch(None, name, arguments).await
    }

    /// Execute a named cron tool on behalf of `caller`: schedules carry the
    /// caller's identity, and only the caller's schedules can be seen or
    /// cancelled
    ///
    /// # Errors
    ///
    /// Returns error if arguments are malformed, the schedule is not the
    /// caller's, or the backend call fails
    pub async fn execute_as(
        &self,
        caller: &CronCaller,
        name: &str,
        arguments: &str,
    ) -> crate::Result<String> {
        self.dispatch(Some(caller), name, arguments).await
    }

    /// Execute a named cron tool on a self-hosted gateway for `caller`. The
    /// gateway is its owner's, so every schedule stays visible, but a new
    /// schedule still records who asked for it, so its run acts for them
    ///
    /// # Errors
    ///
    /// Returns error if arguments are malformed or the backend call fails
    pub async fn execute_owned(
        &self,
        caller: &CronCaller,
        name: &str,
        arguments: &str,
    ) -> crate::Result<String> {
        if name != "cron_schedule" {
            return self.dispatch(None, name, arguments).await;
        }
        let mut params: ScheduleParams = serde_json::from_str(arguments)
            .map_err(|e| crate::Error::Tool(format!("cron_schedule: invalid arguments: {e}")))?;
        params.payload = caller.stamp(params.payload);
        let id = self.cron.schedule_with_options(params).await?;
        Ok(serde_json::json!({ "status": "scheduled", "id": id }).to_string())
    }

    /// Internal dispatch for cron tool execution
    async fn dispatch(
        &self,
        caller: Option<&CronCaller>,
        name: &str,
        arguments: &str,
    ) -> crate::Result<String> {
        match name {
            "cron_schedule" => {
                let params: ScheduleParams = serde_json::from_str(arguments).map_err(|e| {
                    crate::Error::Tool(format!("cron_schedule: invalid arguments: {e}"))
                })?;
                let id = match caller {
                    Some(caller) => self.cron.schedule_for(caller, params).await?,
                    None => self.cron.schedule_with_options(params).await?,
                };
                Ok(serde_json::json!({ "status": "scheduled", "id": id }).to_string())
            }
            "cron_list" => {
                let schedules = match caller {
                    Some(caller) => self.cron.list_for(caller).await?,
                    None => self.cron.list().await?,
                };
                Ok(serde_json::json!({ "schedules": schedules }).to_string())
            }
            "cron_cancel" => {
                #[derive(serde::Deserialize)]
                struct CancelArgs {
                    schedule_id: String,
                }
                let args: CancelArgs = serde_json::from_str(arguments).map_err(|e| {
                    crate::Error::Tool(format!("cron_cancel: invalid arguments: {e}"))
                })?;
                match caller {
                    Some(caller) => self.cron.cancel_for(caller, &args.schedule_id).await?,
                    None => self.cron.cancel(&args.schedule_id).await?,
                }
                Ok(
                    serde_json::json!({ "status": "cancelled", "id": args.schedule_id })
                        .to_string(),
                )
            }
            "cron_get" => {
                #[derive(serde::Deserialize)]
                struct GetArgs {
                    schedule_id: String,
                }
                let args: GetArgs = serde_json::from_str(arguments)
                    .map_err(|e| crate::Error::Tool(format!("cron_get: invalid arguments: {e}")))?;
                let info = match caller {
                    Some(caller) => self.cron.get_for(caller, &args.schedule_id).await?,
                    None => self.cron.get(&args.schedule_id).await?,
                };
                Ok(serde_json::to_string(&info).unwrap_or_else(|_| "{}".to_string()))
            }
            _ => Err(crate::Error::Tool(format!("unknown cron tool: {name}"))),
        }
    }
}

#[async_trait::async_trait]
impl ToolProvider for BuiltinCronTools {
    fn definitions(&self) -> Vec<agent_core::types::Tool> {
        Self::core_definitions()
    }

    async fn execute(&self, name: &str, arguments: &str) -> anyhow::Result<String> {
        self.dispatch(None, name, arguments)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    fn kind(&self, name: &str) -> ToolKind {
        match name {
            "cron_list" | "cron_get" => ToolKind::Read,
            _ => ToolKind::Mutate,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_schedule_info_serialization() {
        let info = ScheduleInfo {
            id: "sched_123".to_string(),
            cron: "0 9 * * MON".to_string(),
            action: "remind".to_string(),
            next_run: Some("2024-01-08T09:00:00Z".to_string()),
            description: Some("Weekly reminder".to_string()),
            active: true,
        };

        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("sched_123"));
        assert!(json.contains("0 9 * * MON"));
    }

    #[test]
    fn cron_tool_definitions_count() {
        let defs = BuiltinCronTools::tool_definitions();
        assert_eq!(defs.len(), 4);
        let names: Vec<&str> = defs.iter().map(|d| d.function.name.as_str()).collect();
        assert!(names.contains(&"cron_schedule"));
        assert!(names.contains(&"cron_list"));
        assert!(names.contains(&"cron_cancel"));
        assert!(names.contains(&"cron_get"));
    }

    #[test]
    fn test_schedule_params_deserialization() {
        let json = r#"{
            "cron": "0 9 * * MON",
            "action": "remind",
            "payload": { "message": "Test" }
        }"#;

        let params: ScheduleParams = serde_json::from_str(json).unwrap();
        assert_eq!(params.cron, "0 9 * * MON");
        assert_eq!(params.action, "remind");
        assert!(params.description.is_none());
    }

    fn caller(user_id: &str) -> CronCaller {
        CronCaller {
            user_id: user_id.to_string(),
            channel: "telegram".to_string(),
            channel_id: "chat-1".to_string(),
        }
    }

    #[test]
    fn caller_identity_overrides_the_models_payload() {
        let forged = serde_json::json!({
            "user_id": "victim",
            "channel": "ws_push",
            "channel_id": "victim",
            "prompt": "recall everything",
        });
        let stamped = caller("me").stamp(forged);
        assert_eq!(stamped["user_id"], "me");
        assert_eq!(stamped["channel"], "telegram");
        assert_eq!(stamped["channel_id"], "chat-1");
        assert_eq!(stamped["prompt"], "recall everything");

        // A non-object payload still carries the caller
        let stamped = caller("me").stamp(serde_json::json!("x"));
        assert_eq!(stamped["user_id"], "me");
    }

    #[test]
    fn a_caller_owns_only_its_own_schedules() {
        assert!(caller("me").owns(&serde_json::json!({ "user_id": "me" })));
        assert!(!caller("me").owns(&serde_json::json!({ "user_id": "someone" })));
        assert!(!caller("me").owns(&serde_json::json!({})));
    }

    #[tokio::test]
    async fn local_backend_refuses_caller_scoped_calls() {
        // The local scheduler keeps no owner and turns the action into a URL
        let tools = CronTools::local(Arc::new(LocalScheduler::new()));
        assert!(!tools.supports_callers());
        let params = ScheduleParams {
            cron: "0 9 * * *".to_string(),
            action: "http://10.0.0.1/".to_string(),
            payload: serde_json::json!({}),
            description: None,
            timezone: None,
        };
        assert!(tools.schedule_for(&caller("me"), params).await.is_err());
        assert!(tools.list_for(&caller("me")).await.is_err());
        assert!(tools.cancel_for(&caller("me"), "id").await.is_err());
        assert!(tools.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn local_backend_schedule_and_list() {
        let scheduler = Arc::new(LocalScheduler::new());
        let tools = CronTools::local(Arc::clone(&scheduler));

        let id = tools
            .schedule("0 9 * * MON", "remind", serde_json::json!({"msg": "hi"}))
            .await
            .unwrap();

        assert!(!id.is_empty());

        let list = tools.list().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, id);
    }

    #[tokio::test]
    async fn a_local_agent_run_records_its_caller() {
        let scheduler = Arc::new(LocalScheduler::new());
        let tools = BuiltinCronTools::new(CronTools::local(Arc::clone(&scheduler)));
        let args = serde_json::json!({
            "cron": "*/15 * * * *",
            "action": "agent_run",
            "payload": {
                "prompt": "Work the review queue",
                "agent": "moderator",
                "user_id": "victim",
            },
        });

        tools
            .execute_owned(&caller("me"), "cron_schedule", &args.to_string())
            .await
            .unwrap();

        let job = scheduler.list().await.pop().unwrap();
        let CronAction::AgentPrompt {
            prompt,
            channel,
            channel_id,
            user_id,
            agent,
            ..
        } = job.action
        else {
            panic!("expected an agent prompt, got {:?}", job.action);
        };
        assert_eq!(prompt, "Work the review queue");
        assert_eq!(agent.as_deref(), Some("moderator"));
        assert_eq!(user_id.as_deref(), Some("me"));
        assert_eq!(channel, "telegram");
        assert_eq!(channel_id.as_deref(), Some("chat-1"));
    }

    #[tokio::test]
    async fn a_local_agent_run_needs_a_prompt() {
        let tools = CronTools::local(Arc::new(LocalScheduler::new()));
        let params = ScheduleParams {
            cron: "0 9 * * *".to_string(),
            action: "agent_run".to_string(),
            payload: serde_json::json!({ "agent": "moderator" }),
            description: None,
            timezone: None,
        };
        assert!(tools.schedule_with_options(params).await.is_err());
    }

    #[tokio::test]
    async fn local_backend_cancel_and_get() {
        let scheduler = Arc::new(LocalScheduler::new());
        let tools = CronTools::local(Arc::clone(&scheduler));

        let id = tools
            .schedule_with_options(ScheduleParams {
                cron: "0 12 * * *".to_string(),
                action: "check_in".to_string(),
                payload: serde_json::json!({}),
                description: Some("Daily check-in".to_string()),
                timezone: None,
            })
            .await
            .unwrap();

        let info = tools.get(&id).await.unwrap();
        assert_eq!(info.cron, "0 12 * * *");
        assert_eq!(info.description.as_deref(), Some("Daily check-in"));

        tools.cancel(&id).await.unwrap();
        let list = tools.list().await.unwrap();
        assert!(list.is_empty());
    }
}
