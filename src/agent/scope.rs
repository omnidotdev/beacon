//! What each configured agent may use in a turn: its persona, its skills and
//! its MCP tool servers
//!
//! The daemon builds one [`AgentScopes`] at startup and hands it to every
//! channel handler, so a message resolved to an agent runs with that agent's
//! own prompt and tool whitelist instead of the daemon's defaults

use std::collections::HashMap;
use std::sync::Arc;

use crate::Persona;
use crate::mcp::McpServerManager;
use crate::skills::{InstalledSkill, SkillFilter};

use super::{AgentConfig, AgentRegistry};

/// The prompt an agent runs with
#[derive(Debug, Clone)]
pub struct ScopedPrompt {
    /// Persona id stored on the agent's sessions
    pub persona_id: String,
    /// The persona's own instructions, for the context builder
    pub persona_system_prompt: Option<String>,
    /// The full system prompt: persona plus the agent's skills
    pub system_prompt: String,
}

/// Per-agent prompts and tool scopes, shared by every channel handler
#[derive(Default)]
pub struct AgentScopes {
    mcp_manager: Option<Arc<McpServerManager>>,
    agents: HashMap<String, AgentConfig>,
    prompts: HashMap<String, ScopedPrompt>,
}

impl std::fmt::Debug for AgentScopes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentScopes")
            .field("mcp_manager", &self.mcp_manager.is_some())
            .field("agents", &self.agents.keys().collect::<Vec<_>>())
            .field("prompts", &self.prompts.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl AgentScopes {
    /// Build the scopes for every agent that overrides the persona or skills.
    /// Agents that override neither run with the daemon's default prompt
    #[must_use]
    pub fn build(
        registry: &AgentRegistry,
        default_persona: &Persona,
        skills: &[InstalledSkill],
        mcp_manager: Option<Arc<McpServerManager>>,
    ) -> Self {
        let prompts = registry
            .list()
            .into_iter()
            .filter(|agent| agent.persona.is_some() || agent.skill_filter.is_some())
            .map(|agent| {
                let prompt = agent_prompt(agent, default_persona, skills);
                (agent.id.as_str().to_string(), prompt)
            })
            .collect();

        let agents = registry
            .list()
            .into_iter()
            .map(|agent| (agent.id.as_str().to_string(), agent.clone()))
            .collect();

        Self {
            mcp_manager,
            agents,
            prompts,
        }
    }

    /// A configured agent by id
    #[must_use]
    pub fn agent(&self, agent_id: &str) -> Option<&AgentConfig> {
        self.agents.get(agent_id)
    }

    /// The daemon's MCP server manager, if any servers are configured
    #[must_use]
    pub const fn mcp_manager(&self) -> Option<&Arc<McpServerManager>> {
        self.mcp_manager.as_ref()
    }

    /// The agent's own prompt, or `None` when it uses the daemon's default
    #[must_use]
    pub fn prompt(&self, agent_id: &str) -> Option<&ScopedPrompt> {
        self.prompts.get(agent_id)
    }
}

/// Build one agent's prompt from its persona (or the default) and the skills
/// its whitelist lets through
fn agent_prompt(
    agent: &AgentConfig,
    default_persona: &Persona,
    skills: &[InstalledSkill],
) -> ScopedPrompt {
    let persona = agent.persona.as_ref().unwrap_or(default_persona);
    let skills: Vec<InstalledSkill> = skills
        .iter()
        .filter(|s| skill_allowed(agent.skill_filter.as_deref(), &s.skill.metadata.name))
        .cloned()
        .collect();

    ScopedPrompt {
        persona_id: persona.id().to_string(),
        persona_system_prompt: persona.system_prompt().map(String::from),
        system_prompt: crate::prompt::build_system_prompt(
            persona.name(),
            persona.system_prompt().unwrap_or_default(),
            &skills,
        ),
    }
}

/// Whether a skill passes an agent's skill whitelist. An empty whitelist lets
/// nothing through, unset lets everything through
fn skill_allowed(whitelist: Option<&[String]>, name: &str) -> bool {
    match whitelist {
        None => true,
        Some([]) => false,
        Some(patterns) => SkillFilter {
            include: patterns.to_vec(),
            exclude: vec![],
        }
        .allows(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::{Skill, SkillMetadata, SkillPriority, SkillSource};

    fn skill(name: &str) -> InstalledSkill {
        InstalledSkill {
            skill: Skill {
                id: name.to_string(),
                metadata: SkillMetadata {
                    name: name.to_string(),
                    description: format!("{name} skill"),
                    version: None,
                    author: None,
                    tags: vec![],
                    permissions: vec![],
                    always: false,
                    user_invocable: true,
                    disable_model_invocation: false,
                    emoji: None,
                    requires_env: vec![],
                    os: vec![],
                    requires_bins: vec![],
                    requires_any_bins: vec![],
                    primary_env: None,
                    command_dispatch: None,
                    command_tool: None,
                    install: vec![],
                    requires_config: vec![],
                },
                content: format!("Use the {name} skill"),
                source: SkillSource::Local,
                location: None,
            },
            installed_at: chrono::Utc::now(),
            enabled: true,
            priority: SkillPriority::Standard,
            command_name: None,
            user_id: None,
            command_dispatch_tool: None,
            api_key: None,
            skill_env: HashMap::new(),
        }
    }

    fn agent(id: &str) -> AgentConfig {
        AgentConfig {
            id: super::super::AgentId::new(id),
            persona_id: None,
            persona: None,
            model_override: None,
            skill_filter: None,
            mcp_servers: None,
            workspace_dir: std::path::PathBuf::from("/tmp"),
            dm_policy_override: None,
            enabled_channels: None,
            execution: super::super::Execution::default(),
        }
    }

    fn orin() -> Persona {
        serde_json::from_str(include_str!("../../personas/orin.json")).expect("embedded persona")
    }

    #[test]
    fn an_agent_with_no_overrides_uses_the_default_prompt() {
        let registry = AgentRegistry::new(vec![agent("main")], None);
        let scopes = AgentScopes::build(&registry, &Persona::default(), &[], None);
        assert!(scopes.prompt("main").is_none());
    }

    #[test]
    fn an_agent_runs_as_its_own_persona() {
        let mut moderator = agent("moderator");
        moderator.persona = Some(orin());
        let registry = AgentRegistry::new(vec![agent("main"), moderator], None);

        let scopes = AgentScopes::build(&registry, &Persona::default(), &[], None);
        let prompt = scopes.prompt("moderator").expect("moderator prompt");

        assert_eq!(prompt.persona_id, orin().id());
        assert!(
            prompt
                .system_prompt
                .contains(orin().system_prompt().unwrap_or_default())
        );
    }

    #[test]
    fn an_agent_only_gets_whitelisted_skills() {
        let mut moderator = agent("moderator");
        moderator.skill_filter = Some(vec!["review-*".to_string()]);
        let mut quiet = agent("quiet");
        quiet.skill_filter = Some(vec![]);
        let registry = AgentRegistry::new(vec![moderator, quiet], None);
        let skills = [skill("review-queue"), skill("weather")];

        let scopes = AgentScopes::build(&registry, &Persona::default(), &skills, None);

        let moderator = &scopes.prompt("moderator").expect("prompt").system_prompt;
        assert!(moderator.contains("review-queue"));
        assert!(!moderator.contains("weather"));
        let quiet = &scopes.prompt("quiet").expect("prompt").system_prompt;
        assert!(!quiet.contains("review-queue") && !quiet.contains("weather"));
    }
}
