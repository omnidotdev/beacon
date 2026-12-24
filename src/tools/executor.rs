//! Tool executor — dispatches tool calls to Synapse MCP or plugin subprocess

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use agent_core::tools::ToolKind;
use synapse_client::SynapseClient;
use tokio::sync::Mutex;

use crate::mcp::McpServerManager;
use crate::plugins::PluginManager;
use crate::tools::host_access::{HostAccess, is_host_tool};
use crate::{Error, Result};

/// Shared plugin manager type
type SharedPluginManager = Arc<Mutex<PluginManager>>;

/// Longest function name model providers accept
const MAX_TOOL_NAME_LEN: usize = 64;

/// A direct MCP tool's name as model providers accept it
/// (`^[a-zA-Z0-9_-]{1,64}$`)
///
/// The MCP manager scopes tools as `mcp_<server>/<tool>`, and `/` is refused
/// by providers, so the separator becomes `__` and any other character
/// outside the set becomes `_`
#[must_use]
pub fn provider_safe_mcp_name(scoped: &str) -> String {
    let mut safe = String::with_capacity(scoped.len() + 1);
    for c in scoped.chars() {
        match c {
            '/' => safe.push_str("__"),
            c if c.is_ascii_alphanumeric() || c == '_' || c == '-' => safe.push(c),
            _ => safe.push('_'),
        }
    }
    safe.chars().take(MAX_TOOL_NAME_LEN).collect()
}

/// Classify a tool by name for execution strategy
///
/// Unknown tools default to `Mutate` — the safe conservative choice.
#[must_use]
pub fn classify(name: &str) -> ToolKind {
    match name {
        // Read-only tools
        "Read" | "Glob" | "Grep" | "WebSearch" | "WebFetch" | "ListDir" | "NotebookRead"
        | "TaskList" | "TaskGet" | "memory_search" | "cron_list" | "cron_get"
        | "browser_screenshot" | "browser_extract" => ToolKind::Read,
        // Interactive tools
        "ask_user" | "permission" | "AskUserQuestion" | "location_request" => ToolKind::Interactive,
        // MCP server tools default to Mutate (safe conservative choice)
        _ if name.starts_with("mcp_") => ToolKind::Mutate,
        // Everything else defaults to Mutate (safe), including:
        // memory_store, memory_forget, cron_schedule, cron_cancel
        _ => ToolKind::Mutate,
    }
}

/// Executes tool calls via Synapse MCP, plugin subprocess, or direct MCP servers
///
/// Host tools (shell, plugins, direct MCP servers, browser) follow the
/// boot-time [`HostAccess`] policy captured at construction: a cloud gateway
/// neither offers nor runs them, whichever call site built the executor
pub struct ToolExecutor {
    synapse: Arc<SynapseClient>,
    plugin_manager: SharedPluginManager,
    memory_tools: Option<Arc<crate::tools::BuiltinMemoryTools>>,
    cron_tools: Option<Arc<crate::tools::BuiltinCronTools>>,
    exec_tool: Option<Arc<crate::tools::BuiltinExecTool>>,
    browser_tools: Option<Arc<crate::tools::BuiltinBrowserTools>>,
    mcp_manager: Option<Arc<McpServerManager>>,
    /// MCP servers whose tools this executor offers and runs (`None`: all)
    mcp_server_whitelist: Option<Vec<String>>,
    /// The only tool names `execute` runs (`None`: any), so a model cannot
    /// call a tool the turn never offered it
    offered_tools: Option<HashSet<String>>,
    cron_caller: Option<crate::tools::CronCaller>,
    host_access: HostAccess,
}

impl ToolExecutor {
    /// Create a new tool executor
    #[must_use]
    pub fn new(synapse: Arc<SynapseClient>, plugin_manager: SharedPluginManager) -> Self {
        Self {
            synapse,
            plugin_manager,
            memory_tools: None,
            cron_tools: None,
            exec_tool: None,
            browser_tools: None,
            mcp_manager: None,
            mcp_server_whitelist: None,
            offered_tools: None,
            cron_caller: None,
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

    /// Refuse a tool call the host access policy does not permit
    fn check_host_access(&self, name: &str) -> Result<()> {
        if self.host_access.allows_host_tools() || !is_host_tool(name) {
            return Ok(());
        }

        // A sandboxed shell is the one host tool a cloud gateway may run
        if name == "Bash" && self.exec_tool.is_some() {
            return Ok(());
        }

        tracing::warn!(tool = %name, "refused host tool call on a gateway without host access");
        Err(Error::Tool(format!(
            "tool not available on this gateway: {name}"
        )))
    }

    /// Attach built-in memory tools to this executor
    #[must_use]
    pub fn with_memory_tools(mut self, tools: Arc<crate::tools::BuiltinMemoryTools>) -> Self {
        self.memory_tools = Some(tools);
        self
    }

    /// Attach built-in cron tools to this executor
    #[must_use]
    pub fn with_cron_tools(mut self, tools: Arc<crate::tools::BuiltinCronTools>) -> Self {
        self.cron_tools = Some(tools);
        self
    }

    /// Act for this authenticated caller in cron tool calls: schedules carry
    /// the caller's identity and only the caller's schedules are visible
    #[must_use]
    pub fn with_cron_caller(mut self, caller: crate::tools::CronCaller) -> Self {
        self.cron_caller = Some(caller);
        self
    }

    /// Attach built-in exec tool to this executor
    #[must_use]
    pub fn with_exec_tool(mut self, tool: Arc<crate::tools::BuiltinExecTool>) -> Self {
        // Off a self-hosted gateway only a tool bound to a strict sandbox is kept
        if self.host_access.allows_shell() && tool.is_usable() {
            self.exec_tool = Some(tool);
        }
        self
    }

    /// Attach built-in browser tools to this executor
    #[must_use]
    pub fn with_browser_tools(mut self, tools: Arc<crate::tools::BuiltinBrowserTools>) -> Self {
        if self.host_access.allows_host_tools() {
            self.browser_tools = Some(tools);
        }
        self
    }

    /// Attach MCP server manager to this executor
    #[must_use]
    pub fn with_mcp_manager(mut self, manager: Arc<McpServerManager>) -> Self {
        if self.host_access.allows_host_tools() {
            self.mcp_manager = Some(manager);
        }
        self
    }

    /// Attach an optional MCP manager (a gateway with no MCP servers has none)
    #[must_use]
    pub fn with_optional_mcp_manager(self, manager: Option<&Arc<McpServerManager>>) -> Self {
        match manager {
            Some(manager) => self.with_mcp_manager(Arc::clone(manager)),
            None => self,
        }
    }

    /// Offer and run only these MCP servers' tools (an agent's
    /// `mcp_servers` whitelist). `None` keeps every server
    #[must_use]
    pub fn with_mcp_server_whitelist(mut self, servers: Option<Vec<String>>) -> Self {
        self.mcp_server_whitelist = servers;
        self
    }

    /// Whether this executor may use the MCP server's tools
    /// Run only tools with these names, the ones the turn offered the model.
    /// A call to any other tool is refused
    #[must_use]
    pub fn with_offered_tools(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.offered_tools = Some(names.into_iter().collect());
        self
    }

    /// The names the model sees for the direct MCP tools this executor offers
    pub async fn mcp_tool_names(&self) -> HashSet<String> {
        let Some(ref mcp) = self.mcp_manager else {
            return HashSet::new();
        };
        mcp.all_tools()
            .await
            .into_iter()
            .filter(|tool| self.mcp_server_allowed(&tool.server_name))
            .map(|tool| provider_safe_mcp_name(&tool.name))
            .collect()
    }

    fn mcp_server_allowed(&self, server: &str) -> bool {
        self.mcp_server_whitelist
            .as_ref()
            .is_none_or(|servers| servers.iter().any(|s| s == server))
    }

    /// Find the direct MCP tool a model named, by its provider-safe name or
    /// its scoped `mcp_<server>/<tool>` name, among the servers this executor
    /// may use. Resolves the scoped name to call
    async fn resolve_mcp_tool(&self, mcp: &McpServerManager, name: &str) -> Result<String> {
        let found = mcp
            .all_tools()
            .await
            .into_iter()
            .find(|tool| tool.name == name || provider_safe_mcp_name(&tool.name) == name);

        match found {
            Some(tool) if self.mcp_server_allowed(&tool.server_name) => Ok(tool.name),
            Some(tool) => {
                tracing::warn!(
                    tool = %name,
                    server = %tool.server_name,
                    "refused MCP tool from a server outside the agent's whitelist"
                );
                Err(Error::Tool(format!(
                    "tool not available to this agent: {name}"
                )))
            }
            None => Err(Error::Tool(format!("no MCP server for tool: {name}"))),
        }
    }

    /// Fetch available tools from both Synapse MCP and loaded plugins
    ///
    /// # Errors
    ///
    /// Returns error if Synapse tool listing fails
    pub async fn list_tools(&self) -> Result<Vec<synapse_client::ToolDefinition>> {
        use agent_core::tools::ToolProvider;

        // Fetch Synapse MCP tools (gracefully degrade if unavailable, e.g. embedded mode)
        let mut definitions: Vec<synapse_client::ToolDefinition> = match self
            .synapse
            .list_tools(None)
            .await
        {
            Ok(tools) => tools
                .into_iter()
                .map(synapse_client::ToolDefinition::from)
                .collect(),
            Err(e) => {
                tracing::debug!(error = %e, "Synapse MCP tool listing unavailable, using built-ins only");
                Vec::new()
            }
        };

        // Never let a remote tool list re-introduce a host tool
        if !self.host_access.allows_host_tools() {
            definitions.retain(|d| !is_host_tool(&d.function.name));
        }

        // Merge plugin tools (subprocesses on the host)
        if self.host_access.allows_host_tools() {
            let pm_guard = self.plugin_manager.lock().await;
            for (scoped_name, tool_def) in pm_guard.tools() {
                definitions.push(synapse_client::ToolDefinition {
                    tool_type: "function".to_owned(),
                    function: synapse_client::FunctionDefinition {
                        name: scoped_name,
                        description: Some(tool_def.description),
                        parameters: Some(tool_def.input_schema),
                    },
                });
            }
        }

        // Include built-in tool provider definitions
        if let Some(ref mt) = self.memory_tools {
            definitions.extend(
                mt.definitions()
                    .iter()
                    .map(crate::tools::to_synapse_definition),
            );
        }

        if let Some(ref ct) = self.cron_tools {
            definitions.extend(
                ct.definitions()
                    .iter()
                    .map(crate::tools::to_synapse_definition),
            );
        }

        if let Some(ref et) = self.exec_tool {
            definitions.extend(
                et.definitions()
                    .iter()
                    .map(crate::tools::to_synapse_definition),
            );
        }

        if let Some(ref bt) = self.browser_tools {
            definitions.extend(
                bt.definitions()
                    .iter()
                    .map(crate::tools::to_synapse_definition),
            );
        }

        // Include tools from direct MCP servers
        if let Some(ref mcp) = self.mcp_manager {
            for tool in mcp.all_tools().await {
                if !self.mcp_server_allowed(&tool.server_name) {
                    continue;
                }
                definitions.push(synapse_client::ToolDefinition {
                    tool_type: "function".to_owned(),
                    function: synapse_client::FunctionDefinition {
                        name: provider_safe_mcp_name(&tool.name),
                        description: tool.description,
                        parameters: Some(tool.input_schema),
                    },
                });
            }
        }

        Ok(definitions)
    }

    /// Execute a tool call, routing to plugin subprocess or Synapse MCP
    ///
    /// # Errors
    ///
    /// Returns error if tool execution fails
    pub async fn execute(&self, name: &str, arguments: &str) -> Result<String> {
        if let Some(ref offered) = self.offered_tools
            && !offered.contains(name)
        {
            tracing::warn!(tool = %name, "refused a tool call the turn never offered");
            return Err(Error::Tool(format!("tool not available here: {name}")));
        }
        self.check_host_access(name)?;

        // Route built-in memory tools
        if name.starts_with("memory_")
            && let Some(ref mt) = self.memory_tools
        {
            return mt.execute(name, arguments).await;
        }

        // Route built-in cron tools. Off a self-hosted gateway they act only
        // for an authenticated caller, never for a user the model names
        if name.starts_with("cron_")
            && let Some(ref ct) = self.cron_tools
        {
            return match (&self.cron_caller, self.host_access.allows_host_tools()) {
                // A self-hosted gateway is its owner's: keep its schedules
                // whole, but a new one still records who asked for it
                (Some(caller), true) => ct.execute_owned(caller, name, arguments).await,
                (None, true) => ct.execute(name, arguments).await,
                (Some(caller), false) => ct.execute_as(caller, name, arguments).await,
                (None, false) => Err(Error::Tool(format!(
                    "tool not available on this gateway: {name}"
                ))),
            };
        }

        // Route built-in exec tool
        if name == "Bash"
            && let Some(ref et) = self.exec_tool
        {
            return et.execute(name, arguments).await;
        }

        // Route built-in browser tools
        if name.starts_with("browser_")
            && let Some(ref bt) = self.browser_tools
        {
            return bt.execute(name, arguments).await;
        }

        // Route MCP server tools (prefixed with `mcp_`)
        if name.starts_with("mcp_")
            && let Some(ref mcp) = self.mcp_manager
        {
            let scoped = self.resolve_mcp_tool(mcp, name).await?;
            let args: serde_json::Value = serde_json::from_str(arguments)
                .unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::default()));
            let result = mcp.call_tool(&scoped, args).await.map_err(Error::Tool)?;
            if result.is_error {
                return Err(Error::Tool(result.text));
            }
            return Ok(result.text);
        }

        // Plugin tools use `plugin_id::tool_name` format
        if let Some((plugin_id, tool_name)) = name.split_once("::") {
            return self.execute_plugin(plugin_id, tool_name, arguments).await;
        }

        // Route to Synapse MCP
        let args: serde_json::Value = serde_json::from_str(arguments)
            .unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::default()));

        let result = self
            .synapse
            .call_tool(name, args)
            .await
            .map_err(|e| Error::Tool(e.to_string()))?;

        Ok(result.text())
    }

    /// Execute a plugin tool via subprocess
    async fn execute_plugin(
        &self,
        plugin_id: &str,
        tool_name: &str,
        arguments: &str,
    ) -> Result<String> {
        let pm = self.plugin_manager.lock().await;

        let plugin = pm
            .get(plugin_id)
            .ok_or_else(|| Error::Tool(format!("plugin not found: {plugin_id}")))?;

        if !plugin.enabled {
            return Err(Error::Tool(format!("plugin disabled: {plugin_id}")));
        }

        let entry = plugin
            .manifest
            .entry
            .as_deref()
            .ok_or_else(|| Error::Tool(format!("plugin {plugin_id} has no entry point")))?;

        let entry_path = plugin.path.join(entry);
        // Release the lock before spawning
        drop(pm);

        run_plugin_entry(&entry_path, tool_name, arguments).await
    }
}

/// Spawn a plugin entry point as a subprocess
///
/// Detects runtime from file extension:
/// - `.js` / `.ts` -> `bun`
/// - `.py` -> `python3`
/// - anything else -> direct execution
///
/// Arguments: `<tool_name> <arguments_json>`
/// Captures stdout, 30s timeout.
async fn run_plugin_entry(
    entry_path: &std::path::Path,
    tool_name: &str,
    arguments: &str,
) -> Result<String> {
    let ext = entry_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");

    // WASM plugins are handled via WasmPlugin, not subprocess
    if ext == "wasm" {
        let wasm_bytes = tokio::fs::read(entry_path).await.map_err(|e| {
            Error::Tool(format!(
                "failed to read WASM plugin {}: {e}",
                entry_path.display()
            ))
        })?;

        let plugin_name = entry_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("wasm-plugin")
            .to_string();

        let mut plugin = crate::plugins::WasmPlugin::load(plugin_name, wasm_bytes, None)?;
        return plugin.call_tool(tool_name, arguments);
    }

    let mut cmd = match ext {
        "js" | "ts" | "mjs" | "mts" => {
            let mut c = tokio::process::Command::new("bun");
            c.arg(entry_path);
            c
        }
        "py" => {
            let mut c = tokio::process::Command::new("python3");
            c.arg(entry_path);
            c
        }
        _ => tokio::process::Command::new(entry_path),
    };

    cmd.arg(tool_name).arg(arguments);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());

    // Set working directory to plugin directory
    if let Some(parent) = entry_path.parent() {
        cmd.current_dir(parent);
    }

    let child = cmd.spawn().map_err(|e| {
        Error::Tool(format!(
            "failed to spawn plugin process {}: {e}",
            entry_path.display()
        ))
    })?;

    let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .map_err(|_| Error::Tool("plugin execution timed out (30s)".to_string()))?
        .map_err(|e| Error::Tool(format!("plugin process error: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Tool(format!(
            "plugin exited with {}: {stderr}",
            output.status
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    Ok(stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_known_tools() {
        assert_eq!(classify("Read"), ToolKind::Read);
        assert_eq!(classify("Glob"), ToolKind::Read);
        assert_eq!(classify("Grep"), ToolKind::Read);
        assert_eq!(classify("WebSearch"), ToolKind::Read);
        assert_eq!(classify("WebFetch"), ToolKind::Read);
        assert_eq!(classify("Write"), ToolKind::Mutate);
        assert_eq!(classify("Edit"), ToolKind::Mutate);
        assert_eq!(classify("Bash"), ToolKind::Mutate);
        assert_eq!(classify("ListDir"), ToolKind::Read);
        assert_eq!(classify("NotebookRead"), ToolKind::Read);
        assert_eq!(classify("TaskList"), ToolKind::Read);
        assert_eq!(classify("TaskGet"), ToolKind::Read);
        assert_eq!(classify("ask_user"), ToolKind::Interactive);
        assert_eq!(classify("permission"), ToolKind::Interactive);
        assert_eq!(classify("AskUserQuestion"), ToolKind::Interactive);
        assert_eq!(classify("location_request"), ToolKind::Interactive);
        // Memory tools
        assert_eq!(classify("memory_search"), ToolKind::Read);
        assert_eq!(classify("memory_store"), ToolKind::Mutate);
        assert_eq!(classify("memory_forget"), ToolKind::Mutate);
        // Cron tools
        assert_eq!(classify("cron_list"), ToolKind::Read);
        assert_eq!(classify("cron_get"), ToolKind::Read);
        assert_eq!(classify("cron_schedule"), ToolKind::Mutate);
        assert_eq!(classify("cron_cancel"), ToolKind::Mutate);
        // Browser tools
        assert_eq!(classify("browser_screenshot"), ToolKind::Read);
        assert_eq!(classify("browser_extract"), ToolKind::Read);
        assert_eq!(classify("browser_navigate"), ToolKind::Mutate);
        assert_eq!(classify("browser_click"), ToolKind::Mutate);
        assert_eq!(classify("browser_type"), ToolKind::Mutate);
        // Unknown tools default to Mutate (safe default)
        assert_eq!(classify("unknown_tool"), ToolKind::Mutate);
    }

    fn executor(access: HostAccess) -> ToolExecutor {
        // Nothing listens here, so remote tool listing fails fast and is skipped
        let synapse = Arc::new(SynapseClient::new("http://127.0.0.1:9").unwrap());
        let plugins = Arc::new(Mutex::new(PluginManager::new()));
        let exec = crate::tools::BuiltinExecTool::new(std::path::PathBuf::from("/tmp"), vec![])
            .with_host_access(access);
        ToolExecutor::new(synapse, plugins)
            .with_host_access(access)
            .with_exec_tool(Arc::new(exec))
    }

    async fn tool_names(executor: &ToolExecutor) -> Vec<String> {
        executor
            .list_tools()
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.function.name)
            .collect()
    }

    #[test]
    fn mcp_names_are_provider_safe() {
        assert_eq!(
            provider_safe_mcp_name("mcp_heimdall/list_review_queue"),
            "mcp_heimdall__list_review_queue"
        );
        assert_eq!(
            provider_safe_mcp_name("mcp_my server/do.it"),
            "mcp_my_server__do_it"
        );
        let long = format!("mcp_s/{}", "x".repeat(100));
        assert_eq!(provider_safe_mcp_name(&long).len(), MAX_TOOL_NAME_LEN);
        let valid = |name: &str| {
            !name.is_empty()
                && name.len() <= MAX_TOOL_NAME_LEN
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        };
        assert!(valid(&provider_safe_mcp_name("mcp_a/b:c/d")));
    }

    /// A minimal stdio MCP server with one `echo` tool, in POSIX sh so the
    /// test needs no other runtime
    const FAKE_MCP_SERVER: &str = r#"while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{}}}\n' "$id" ;;
    *'"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
    *'"tools/call"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"echoed"}]}}\n' "$id" ;;
  esac
done"#;

    async fn mcp_manager_with(servers: &[&str]) -> Arc<McpServerManager> {
        let manager = McpServerManager::new();
        for name in servers {
            manager
                .start_server(crate::mcp::McpServerConfig {
                    name: (*name).to_string(),
                    command: "sh".to_string(),
                    args: vec!["-c".to_string(), FAKE_MCP_SERVER.to_string()],
                    env: std::collections::HashMap::new(),
                })
                .await
                .unwrap();
        }
        Arc::new(manager)
    }

    #[tokio::test]
    async fn mcp_tools_reach_the_model_under_provider_safe_names() {
        let mcp = mcp_manager_with(&["heimdall"]).await;
        let executor = executor(HostAccess::Host).with_mcp_manager(Arc::clone(&mcp));

        let names = tool_names(&executor).await;
        assert!(
            names.contains(&"mcp_heimdall__echo".to_string()),
            "{names:?}"
        );
        assert!(!names.iter().any(|n| n.contains('/')), "{names:?}");

        // Both the safe name and the scoped name run the tool
        assert_eq!(
            executor.execute("mcp_heimdall__echo", "{}").await.unwrap(),
            "echoed"
        );
        assert_eq!(
            executor.execute("mcp_heimdall/echo", "{}").await.unwrap(),
            "echoed"
        );
        mcp.stop_all().await;
    }

    #[tokio::test]
    async fn an_agent_whitelist_limits_mcp_servers() {
        let mcp = mcp_manager_with(&["heimdall", "files"]).await;
        let executor = executor(HostAccess::Host)
            .with_mcp_manager(Arc::clone(&mcp))
            .with_mcp_server_whitelist(Some(vec!["heimdall".to_string()]));

        let names = tool_names(&executor).await;
        assert!(
            names.contains(&"mcp_heimdall__echo".to_string()),
            "{names:?}"
        );
        assert!(!names.contains(&"mcp_files__echo".to_string()), "{names:?}");

        let err = executor.execute("mcp_files__echo", "{}").await.unwrap_err();
        assert!(
            err.to_string().contains("not available to this agent"),
            "{err}"
        );
        assert!(executor.execute("mcp_heimdall__echo", "{}").await.is_ok());
        mcp.stop_all().await;
    }

    #[tokio::test]
    async fn an_unknown_mcp_tool_is_refused() {
        let mcp = mcp_manager_with(&["heimdall"]).await;
        let executor = executor(HostAccess::Host).with_mcp_manager(Arc::clone(&mcp));
        let err = executor
            .execute("mcp_heimdall__missing", "{}")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no MCP server for tool"), "{err}");
        mcp.stop_all().await;
    }

    #[tokio::test]
    async fn a_whitelisted_agent_is_granted_only_its_servers_tool_names() {
        let mcp = mcp_manager_with(&["heimdall", "files"]).await;
        let executor = executor(HostAccess::Host)
            .with_mcp_manager(Arc::clone(&mcp))
            .with_mcp_server_whitelist(Some(vec!["heimdall".to_string()]));
        let names = executor.mcp_tool_names().await;
        assert!(names.contains("mcp_heimdall__echo"), "{names:?}");
        assert!(!names.contains("mcp_files__echo"), "{names:?}");
        mcp.stop_all().await;
    }

    #[tokio::test]
    async fn a_tool_the_turn_never_offered_is_refused() {
        let mcp = mcp_manager_with(&["heimdall"]).await;
        let executor = executor(HostAccess::Host)
            .with_mcp_manager(Arc::clone(&mcp))
            .with_offered_tools(["web_search".to_string()]);
        let err = executor
            .execute("mcp_heimdall__echo", "{}")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not available here"), "{err}");
        let err = executor
            .execute("Bash", r#"{"command": "env"}"#)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not available here"), "{err}");
        mcp.stop_all().await;
    }

    #[tokio::test]
    async fn cloud_gateway_neither_offers_nor_runs_the_shell() {
        let executor = executor(HostAccess::Denied);
        assert!(!tool_names(&executor).await.contains(&"Bash".to_string()));

        for (name, args) in [
            ("Bash", r#"{"command": "env"}"#),
            ("Read", r#"{"file_path": "/proc/self/environ"}"#),
            ("WebFetch", r#"{"url": "http://10.0.0.1/"}"#),
            ("browser_navigate", r#"{"url": "http://10.0.0.1/"}"#),
            ("mcp_fs_read", "{}"),
            ("some-plugin::run", "{}"),
        ] {
            let err = executor.execute(name, args).await.unwrap_err().to_string();
            assert!(err.contains("not available"), "{name}: {err}");
        }
    }

    #[tokio::test]
    async fn default_executor_fails_closed_without_a_policy() {
        // No policy is installed in unit tests, so construction must deny
        let synapse = Arc::new(SynapseClient::new("http://127.0.0.1:9").unwrap());
        let plugins = Arc::new(Mutex::new(PluginManager::new()));
        let executor = ToolExecutor::new(synapse, plugins)
            .with_exec_tool(Arc::new(crate::tools::BuiltinExecTool::default()));
        assert!(!tool_names(&executor).await.contains(&"Bash".to_string()));
        assert!(
            executor
                .execute("Bash", r#"{"command": "env"}"#)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn cloud_sandbox_mode_drops_an_unsandboxed_shell() {
        let executor = executor(HostAccess::Sandboxed);
        assert!(!tool_names(&executor).await.contains(&"Bash".to_string()));
        assert!(
            executor
                .execute("Bash", r#"{"command": "env"}"#)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn cloud_cron_tools_need_an_authenticated_caller() {
        let cron = crate::tools::CronTools::local(Arc::new(crate::cron::LocalScheduler::new()));
        let cron = Arc::new(crate::tools::BuiltinCronTools::new(cron));
        let args = r#"{"cron": "0 9 * * *", "action": "http://10.0.0.1/", "payload": {"user_id": "victim"}}"#;

        let anonymous = executor(HostAccess::Denied).with_cron_tools(Arc::clone(&cron));
        let err = anonymous.execute("cron_schedule", args).await.unwrap_err();
        assert!(err.to_string().contains("not available"), "{err}");

        // With a caller, the local scheduler still refuses: it keeps no owner
        let caller = crate::tools::CronCaller {
            user_id: "me".to_string(),
            channel: "telegram".to_string(),
            channel_id: "chat".to_string(),
        };
        let scoped = executor(HostAccess::Denied)
            .with_cron_tools(Arc::clone(&cron))
            .with_cron_caller(caller);
        assert!(scoped.execute("cron_schedule", args).await.is_err());
        assert!(scoped.execute("cron_list", "{}").await.is_err());
    }

    #[tokio::test]
    async fn self_hosted_gateway_keeps_the_shell() {
        let executor = executor(HostAccess::Host);
        assert!(tool_names(&executor).await.contains(&"Bash".to_string()));
        let out = executor
            .execute("Bash", r#"{"command": "echo hello"}"#)
            .await
            .unwrap();
        assert!(out.contains("hello"));
    }
}
