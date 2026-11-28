//! Host access policy for model-driven tools
//!
//! Some tools act with the gateway's own privileges: the shell, plugin
//! subprocesses, direct MCP servers, the browser, and an external CLI
//! harness can read the process env (service keys, the database password),
//! the filesystem, and reach any address the host can. A self-hosted gateway
//! belongs to one owner, so the owner's model may use them. A cloud gateway
//! serves many users from one process, so it must never hand them to the
//! model, except shell commands that run inside a real container sandbox
//!
//! The policy is fixed once at boot and fails closed: until it is installed,
//! and in cloud mode without a sandbox, every host tool is refused

use std::sync::OnceLock;

use super::sandbox::SandboxConfig;

/// What host-touching tools the model may use on this gateway
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostAccess {
    /// Self-hosted: the owner's model may use every host tool
    Host,
    /// Cloud with a container sandbox: shell commands run only inside the
    /// sandbox, with no network and no host mounts; every other host tool
    /// stays off
    Sandboxed,
    /// Cloud without a sandbox: no host tool is offered or run
    Denied,
}

static POLICY: OnceLock<HostAccess> = OnceLock::new();

/// Built-in tool names that read or write the host filesystem or fetch
/// arbitrary URLs. Beacon does not run these itself, so a call for one would
/// be forwarded elsewhere; refuse them outright off a self-hosted gateway
const HOST_TOOL_NAMES: &[&str] = &[
    "Bash",
    "shell",
    "exec",
    "Read",
    "Write",
    "Edit",
    "MultiEdit",
    "Glob",
    "Grep",
    "LS",
    "ListDir",
    "NotebookRead",
    "NotebookEdit",
    "WebFetch",
];

impl HostAccess {
    /// The policy installed at boot, or `Denied` when none was installed
    #[must_use]
    pub fn current() -> Self {
        POLICY.get().copied().unwrap_or(Self::Denied)
    }

    /// Fix the policy for the life of the process
    ///
    /// # Errors
    ///
    /// Returns an error if a different policy was already installed
    pub fn install(self) -> Result<(), String> {
        match POLICY.set(self) {
            Ok(()) => Ok(()),
            Err(_) if Self::current() == self => Ok(()),
            Err(_) => Err(format!(
                "host tool policy already set to {:?}, refusing to change it to {self:?}",
                Self::current()
            )),
        }
    }

    /// Decide the policy from the gateway mode and sandbox configuration
    ///
    /// `engine_available` reports whether the sandbox's container engine can
    /// be found, so the check stays testable without one installed
    ///
    /// # Errors
    ///
    /// Returns an error, and the gateway must refuse to start, when cloud
    /// mode asks for a sandbox that would not isolate commands
    pub fn resolve(
        cloud_mode: bool,
        sandbox: Option<&SandboxConfig>,
        engine_available: impl FnOnce(&SandboxConfig) -> bool,
    ) -> Result<Self, String> {
        if !cloud_mode {
            return Ok(Self::Host);
        }

        let Some(sandbox) = sandbox else {
            return Ok(Self::Denied);
        };

        if sandbox.network {
            return Err(
                "cloud mode refuses a sandbox with networking enabled: commands could reach internal services"
                    .to_string(),
            );
        }

        if !engine_available(sandbox) {
            return Err(
                "cloud mode sandbox is configured but no container engine was found: commands would run on the host"
                    .to_string(),
            );
        }

        Ok(Self::Sandboxed)
    }

    /// Whether host tools other than a sandboxed shell may run
    #[must_use]
    pub const fn allows_host_tools(self) -> bool {
        matches!(self, Self::Host)
    }

    /// Whether the shell may run at all (sandboxed or on the host)
    #[must_use]
    pub const fn allows_shell(self) -> bool {
        !matches!(self, Self::Denied)
    }
}

/// Whether a tool name runs on, or reads from, the gateway host, or fetches
/// arbitrary URLs (a remote fetch tool can reach internal addresses too)
#[must_use]
pub fn is_host_tool(name: &str) -> bool {
    HOST_TOOL_NAMES.contains(&name)
        || name.starts_with("browser_")
        || name.starts_with("mcp_")
        || name.starts_with("fetch__")
        || name.ends_with("__fetch")
        || name.contains("::")
}

/// Refuse to start a cloud gateway whose config would hand host access to
/// the model
///
/// Direct MCP servers and plugin MCP servers are processes on the host, and
/// a harness agent runs an external CLI with the gateway's privileges, so
/// none of them may be configured in cloud mode
///
/// # Errors
///
/// Returns a description of the first unsafe setting found
pub fn check_cloud_config(
    cloud_mode: bool,
    mcp_server_count: usize,
    harness_agents: &[String],
) -> Result<(), String> {
    if !cloud_mode {
        return Ok(());
    }

    if mcp_server_count > 0 {
        return Err(format!(
            "cloud mode refuses to start with {mcp_server_count} MCP server(s) configured: they run on the host"
        ));
    }

    if let Some(agent) = harness_agents.first() {
        return Err(format!(
            "cloud mode refuses to start with harness agent `{agent}`: it runs a CLI on the host"
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox(network: bool) -> SandboxConfig {
        SandboxConfig {
            network,
            ..SandboxConfig::default()
        }
    }

    #[test]
    fn self_hosted_keeps_host_tools() {
        let access = HostAccess::resolve(false, None, |_| false).unwrap();
        assert_eq!(access, HostAccess::Host);
        assert!(access.allows_host_tools());
        assert!(access.allows_shell());
    }

    #[test]
    fn cloud_without_sandbox_denies_everything() {
        let access = HostAccess::resolve(true, None, |_| true).unwrap();
        assert_eq!(access, HostAccess::Denied);
        assert!(!access.allows_host_tools());
        assert!(!access.allows_shell());
    }

    #[test]
    fn cloud_with_real_sandbox_allows_only_the_sandboxed_shell() {
        let access = HostAccess::resolve(true, Some(&sandbox(false)), |_| true).unwrap();
        assert_eq!(access, HostAccess::Sandboxed);
        assert!(access.allows_shell());
        assert!(!access.allows_host_tools());
    }

    #[test]
    fn cloud_refuses_to_start_without_a_container_engine() {
        assert!(HostAccess::resolve(true, Some(&sandbox(false)), |_| false).is_err());
    }

    #[test]
    fn cloud_refuses_to_start_with_a_networked_sandbox() {
        assert!(HostAccess::resolve(true, Some(&sandbox(true)), |_| true).is_err());
    }

    #[test]
    fn uninstalled_policy_fails_closed() {
        // Unit tests never install a policy, so this is the fallback
        assert_eq!(HostAccess::current(), HostAccess::Denied);
    }

    #[test]
    fn host_tool_names_are_recognized() {
        for name in [
            "Bash",
            "Read",
            "Write",
            "WebFetch",
            "browser_navigate",
            "mcp_fs_read",
            "fetch__fetch",
            "plugin::tool",
        ] {
            assert!(is_host_tool(name), "{name} must count as a host tool");
        }
        for name in [
            "memory_search",
            "memory_store",
            "cron_schedule",
            "brave-search__brave_web_search",
        ] {
            assert!(!is_host_tool(name), "{name} must not count as a host tool");
        }
    }

    #[test]
    fn cloud_refuses_mcp_servers_and_harness_agents() {
        assert!(check_cloud_config(true, 1, &[]).is_err());
        assert!(check_cloud_config(true, 0, &["coder".to_string()]).is_err());
        assert!(check_cloud_config(true, 0, &[]).is_ok());
        assert!(check_cloud_config(false, 3, &["coder".to_string()]).is_ok());
    }
}
