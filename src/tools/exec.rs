//! Built-in shell execution tool for the LLM
//!
//! Wraps `agent_core::tools::shell::ShellTool` and adds
//! Synapse-compatible tool definitions and JSON argument parsing

use std::path::PathBuf;

use agent_core::tools::shell::ShellTool;
use agent_core::tools::{ToolKind, ToolProvider};

use super::host_access::HostAccess;
use super::sandbox::{SandboxConfig, execute_sandboxed};
use crate::{Error, Result};

/// Built-in shell execution tool for LLM command execution
///
/// Every command is checked against the boot-time [`HostAccess`] policy: off
/// a self-hosted gateway it runs only inside a strict container sandbox, and
/// is refused when no sandbox is attached
#[derive(Debug, Clone)]
pub struct BuiltinExecTool {
    inner: ShellTool,
    /// Working directory (tracked separately for sandbox use)
    working_dir: PathBuf,
    /// Optional sandbox configuration for container-isolated execution
    sandbox: Option<SandboxConfig>,
    /// Host access policy captured when the tool was built
    host_access: HostAccess,
}

impl Default for BuiltinExecTool {
    fn default() -> Self {
        Self {
            inner: ShellTool::default(),
            working_dir: PathBuf::default(),
            sandbox: None,
            host_access: HostAccess::current(),
        }
    }
}

impl BuiltinExecTool {
    /// Create a new exec tool with the given working directory and extra PATH entries
    #[must_use]
    pub fn new(working_dir: PathBuf, extra_path: Vec<PathBuf>) -> Self {
        Self {
            inner: ShellTool::new(working_dir.clone(), extra_path),
            working_dir,
            sandbox: None,
            host_access: HostAccess::current(),
        }
    }

    /// Override the captured host access policy (tests only)
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn with_host_access(mut self, access: HostAccess) -> Self {
        self.host_access = access;
        self
    }

    /// Whether this tool may run commands under its host access policy
    #[must_use]
    pub const fn is_usable(&self) -> bool {
        match self.host_access {
            HostAccess::Host => true,
            HostAccess::Sandboxed => self.sandbox.is_some(),
            HostAccess::Denied => false,
        }
    }

    /// Enable container sandboxing for shell execution
    #[must_use]
    pub fn with_sandbox(mut self, config: SandboxConfig) -> Self {
        self.sandbox = Some(config);
        self
    }

    /// Return the tool definition for the `Bash` tool
    #[must_use]
    pub fn tool_definitions() -> Vec<synapse_client::ToolDefinition> {
        let provider = Self::default();
        provider
            .definitions()
            .iter()
            .map(crate::tools::to_synapse_definition)
            .collect()
    }

    /// Execute the `Bash` tool from LLM JSON arguments
    ///
    /// # Errors
    ///
    /// Returns error if arguments are malformed or execution fails
    pub async fn execute(&self, name: &str, arguments: &str) -> Result<String> {
        ToolProvider::execute(self, name, arguments)
            .await
            .map_err(|e| Error::Tool(e.to_string()))
    }
}

#[async_trait::async_trait]
impl ToolProvider for BuiltinExecTool {
    fn definitions(&self) -> Vec<agent_core::types::Tool> {
        vec![agent_core::types::Tool {
            name: "Bash".to_string(),
            description:
                "Execute a shell command and return its output. Commands run via /bin/sh -c."
                    .to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The shell command to execute"
                    },
                    "timeout": {
                        "type": "integer",
                        "description": "Timeout in seconds (default: 120, max: 600)"
                    }
                },
                "required": ["command"]
            }),
        }]
    }

    async fn execute(&self, name: &str, arguments: &str) -> anyhow::Result<String> {
        #[derive(serde::Deserialize)]
        struct ExecArgs {
            command: Option<String>,
            #[serde(default)]
            timeout: Option<u64>,
        }

        if name != "Bash" {
            anyhow::bail!("unknown exec tool: {name}");
        }

        let args: ExecArgs = serde_json::from_str(arguments)
            .map_err(|e| anyhow::anyhow!("Bash: invalid arguments: {e}"))?;

        let command = args
            .command
            .filter(|c| !c.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("Bash: `command` parameter is required"))?;

        if !self.is_usable() {
            anyhow::bail!("Bash: shell commands are not available on this gateway");
        }

        // Use sandbox if configured, otherwise run directly. Off a self-hosted
        // gateway the sandbox is strict: no host fallback, mounts or network
        if let Some(ref sandbox_config) = self.sandbox {
            let working_dir = self.working_dir.clone();
            let strict = !self.host_access.allows_host_tools();
            let sandbox_output =
                execute_sandboxed(&command, &working_dir, sandbox_config, args.timeout, strict)
                    .await
                    .map_err(|e| anyhow::anyhow!("Bash: {e}"))?;

            let response = serde_json::json!({
                "exit_code": sandbox_output.exit_code,
                "stdout": sandbox_output.stdout,
                "stderr": sandbox_output.stderr,
                "sandboxed": sandbox_output.sandboxed,
            });

            return Ok(response.to_string());
        }

        let output = self
            .inner
            .execute(&command, args.timeout)
            .await
            .map_err(|e| anyhow::anyhow!("Bash: {e}"))?;

        let response = serde_json::json!({
            "exit_code": output.exit_code,
            "stdout": output.stdout,
            "stderr": output.stderr,
        });

        Ok(response.to_string())
    }

    fn kind(&self, _name: &str) -> ToolKind {
        ToolKind::Mutate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tool() -> BuiltinExecTool {
        BuiltinExecTool::new(PathBuf::from("/tmp"), vec![]).with_host_access(HostAccess::Host)
    }

    #[tokio::test]
    async fn default_tool_fails_closed_without_a_policy() {
        // No policy is installed in unit tests, so the default must refuse
        let tool = BuiltinExecTool::default();
        assert!(!tool.is_usable());
        let err = tool
            .execute("Bash", r#"{"command": "env"}"#)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not available"), "error: {err}");
    }

    #[tokio::test]
    async fn cloud_without_sandbox_refuses_commands() {
        let tool = BuiltinExecTool::new(PathBuf::from("/tmp"), vec![])
            .with_host_access(HostAccess::Denied);
        assert!(tool.execute("Bash", r#"{"command": "env"}"#).await.is_err());
    }

    #[tokio::test]
    async fn cloud_sandbox_mode_refuses_an_unsandboxed_tool() {
        let tool = BuiltinExecTool::new(PathBuf::from("/tmp"), vec![])
            .with_host_access(HostAccess::Sandboxed);
        assert!(!tool.is_usable());
        assert!(
            tool.execute("Bash", r#"{"command": "cat /proc/self/environ"}"#)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn cloud_sandbox_never_runs_on_the_host() {
        let tool = BuiltinExecTool::new(PathBuf::from("/tmp"), vec![])
            .with_host_access(HostAccess::Sandboxed)
            .with_sandbox(SandboxConfig {
                engine: "beacon-no-such-container-engine".to_string(),
                ..SandboxConfig::default()
            });
        assert!(tool.is_usable());
        assert!(tool.execute("Bash", r#"{"command": "env"}"#).await.is_err());
    }

    #[tokio::test]
    async fn simple_command_returns_stdout() {
        let tool = make_tool();
        let result = tool
            .execute("Bash", r#"{"command": "echo hello"}"#)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(v["exit_code"], 0);
        assert!(v["stdout"].as_str().unwrap().contains("hello"));
    }

    #[tokio::test]
    async fn stderr_is_captured() {
        let tool = make_tool();
        let result = tool
            .execute("Bash", r#"{"command": "echo err >&2"}"#)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert!(v["stderr"].as_str().unwrap().contains("err"));
    }

    #[tokio::test]
    async fn exit_code_is_reported() {
        let tool = make_tool();
        let result = tool
            .execute("Bash", r#"{"command": "exit 42"}"#)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(v["exit_code"], 42);
    }

    #[tokio::test]
    async fn timeout_is_enforced() {
        let tool = make_tool();
        let result = tool
            .execute("Bash", r#"{"command": "sleep 10", "timeout": 1}"#)
            .await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("timed out"), "error: {err}");
    }

    #[tokio::test]
    async fn missing_command_is_rejected() {
        let tool = make_tool();
        assert!(tool.execute("Bash", "{}").await.is_err());
        assert!(tool.execute("Bash", r#"{"command": "  "}"#).await.is_err());
    }

    #[test]
    fn tool_definition_is_valid() {
        let defs = BuiltinExecTool::tool_definitions();
        assert_eq!(defs.len(), 1);

        let def = &defs[0];
        assert_eq!(def.function.name, "Bash");
        assert_eq!(def.tool_type, "function");

        let params = def.function.parameters.as_ref().unwrap();
        let required = params["required"].as_array().unwrap();
        assert!(required.iter().any(|v| v == "command"));

        let props = &params["properties"];
        assert!(props.get("command").is_some());
        assert!(props.get("timeout").is_some());
        assert_eq!(props["command"]["type"], "string");
        assert_eq!(props["timeout"]["type"], "integer");
    }
}
