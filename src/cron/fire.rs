//! Run local cron jobs when they fire
//!
//! An `agent_prompt` job runs as a headless agent turn through the same path
//! as a Vortex `agent_run` callback, so a local schedule checks the delivery,
//! bills the run and delivers the answer exactly as a Vortex one does

use crate::api::ApiState;
use crate::api::webhooks::vortex::{AgentRunPayload, run_agent_job};
use crate::{Error, Result};

use super::{CronAction, CronJob};

/// The `agent_run` payload for a fired job, or `None` for a job that is not
/// an agent turn
///
/// # Errors
///
/// Returns an error for an agent job that records no user or no chat to
/// deliver to: it would run, and bill, as nobody
pub fn agent_run_payload(job: &CronJob) -> Result<Option<AgentRunPayload>> {
    let CronAction::AgentPrompt {
        prompt,
        channel,
        channel_id,
        user_id,
        agent,
        max_iterations,
    } = &job.action
    else {
        return Ok(None);
    };

    let user_id = user_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| Error::Config(format!("cron job {} has no user to run as", job.id)))?;
    let channel_id = channel_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| Error::Config(format!("cron job {} has no chat to deliver to", job.id)))?;

    Ok(Some(AgentRunPayload {
        user_id: user_id.to_string(),
        prompt: prompt.clone(),
        channel: channel.clone(),
        channel_id: channel_id.to_string(),
        max_iterations: *max_iterations,
        persona_id: None,
        agent: agent.clone(),
    }))
}

/// Run one fired job. Failures are logged, never retried: a retried run
/// would bill again
pub async fn run_fired_job(state: &ApiState, job: CronJob) {
    match agent_run_payload(&job) {
        Ok(Some(payload)) => {
            if let Err(e) = run_agent_job(state, payload).await {
                tracing::error!(job_id = %job.id, error = %e, "local cron agent run failed");
            }
        }
        Ok(None) => {
            tracing::info!(job_id = %job.id, schedule = %job.schedule, "local cron job fired");
        }
        Err(e) => tracing::warn!(job_id = %job.id, error = %e, "refused a local cron job"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(user_id: Option<&str>, channel_id: Option<&str>) -> CronJob {
        CronJob {
            id: "job-1".to_string(),
            schedule: "*/15 * * * *".to_string(),
            description: None,
            action: CronAction::AgentPrompt {
                prompt: "Work the review queue".to_string(),
                channel: "telegram".to_string(),
                channel_id: channel_id.map(String::from),
                user_id: user_id.map(String::from),
                agent: Some("moderator".to_string()),
                max_iterations: Some(20),
            },
            timezone: None,
            created_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn a_fired_agent_job_runs_as_its_caller_and_agent() {
        let payload = agent_run_payload(&job(Some("me"), Some("chat-1")))
            .unwrap()
            .unwrap();
        assert_eq!(payload.user_id, "me");
        assert_eq!(payload.channel, "telegram");
        assert_eq!(payload.channel_id, "chat-1");
        assert_eq!(payload.agent.as_deref(), Some("moderator"));
        assert_eq!(payload.max_iterations, Some(20));
    }

    #[test]
    fn a_job_with_no_user_never_runs() {
        assert!(agent_run_payload(&job(None, Some("chat-1"))).is_err());
        assert!(agent_run_payload(&job(Some(""), Some("chat-1"))).is_err());
        assert!(agent_run_payload(&job(Some("me"), None)).is_err());
    }

    #[test]
    fn a_webhook_job_is_not_an_agent_run() {
        let webhook = CronJob {
            action: CronAction::Webhook {
                url: "remind".to_string(),
                payload: None,
            },
            ..job(Some("me"), Some("chat-1"))
        };
        assert!(agent_run_payload(&webhook).unwrap().is_none());
    }
}
