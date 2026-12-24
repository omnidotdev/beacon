//! Node registry for tracking connected devices

use std::collections::HashMap;
use std::net::IpAddr;

use tokio::sync::oneshot;
use uuid::Uuid;

use super::types::{InvokeResult, NodeRegistration, NodeSession};

/// Most nodes connected at once. The node socket takes connections before
/// any credential, so this bounds what clients can hold open
pub const MAX_NODES: usize = 32;

/// Most nodes connected at once from one address, so one client cannot
/// take every slot. IPv6 addresses count by /64, the block one host or
/// network usually holds
pub const MAX_NODES_PER_ADDRESS: usize = 8;

/// The address that counts toward [`MAX_NODES_PER_ADDRESS`] for `ip`: an
/// IPv4 address itself (also when mapped into IPv6), an IPv6 address's /64
#[must_use]
pub fn address_group(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or_else(
            || {
                IpAddr::V6(std::net::Ipv6Addr::from(
                    u128::from(v6) & !u128::from(u64::MAX),
                ))
            },
            IpAddr::V4,
        ),
    }
}

/// Why a registration was refused
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// [`MAX_NODES`] are connected
    Full,
    /// [`MAX_NODES_PER_ADDRESS`] are connected from the same address
    AddressFull,
}

/// An accepted registration
#[derive(Debug)]
pub struct Registered {
    /// The node ID assigned to the new session
    pub node_id: String,
    /// The node ID of the session this one replaced, if the device was
    /// already connected
    pub replaced: Option<String>,
    /// Fires when a later registration from the same device replaces this
    /// session, so its socket can close
    pub superseded: oneshot::Receiver<()>,
}

/// The connection behind a registered node
#[derive(Debug)]
struct Connection {
    /// The [`address_group`] the node connected from
    address: Option<IpAddr>,
    supersede: oneshot::Sender<()>,
}

/// Registry of connected nodes
#[derive(Debug)]
pub struct NodeRegistry {
    nodes: HashMap<String, NodeSession>,
    connections: HashMap<String, Connection>,
    /// Pending invocation responses keyed by correlation ID, with the node
    /// each one waits on
    pending: HashMap<String, (String, oneshot::Sender<InvokeResult>)>,
}

impl Default for NodeRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl NodeRegistry {
    /// Create a new empty registry
    #[must_use]
    pub fn new() -> Self {
        Self {
            nodes: HashMap::new(),
            connections: HashMap::new(),
            pending: HashMap::new(),
        }
    }

    /// Register a node connected from `remote_ip`. A device that is already
    /// connected replaces its old session, which frees that slot and fires
    /// the old session's `superseded`
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] when [`MAX_NODES`] are connected, or
    /// [`MAX_NODES_PER_ADDRESS`] from `remote_ip`, not counting the session
    /// this one would replace
    pub fn try_register(
        &mut self,
        registration: NodeRegistration,
        remote_ip: Option<IpAddr>,
    ) -> Result<Registered, Refused> {
        let replaced = self
            .nodes
            .values()
            .find(|node| node.device_id == registration.device_id)
            .map(|node| node.node_id.clone());
        let others = |id: &String| replaced.as_ref() != Some(id);

        if self.nodes.keys().filter(|id| others(id)).count() >= MAX_NODES {
            return Err(Refused::Full);
        }
        let address = remote_ip.map(address_group);
        if let Some(address) = address {
            let from_address = self
                .connections
                .iter()
                .filter(|(id, connection)| others(id) && connection.address == Some(address))
                .count();
            if from_address >= MAX_NODES_PER_ADDRESS {
                return Err(Refused::AddressFull);
            }
        }

        if let Some(old) = &replaced
            && let Some(connection) = self.connections.remove(old)
        {
            self.unregister(old);
            let _ = connection.supersede.send(());
        }

        let (supersede, superseded) = oneshot::channel();
        let node_id = self.register(registration);
        self.connections
            .insert(node_id.clone(), Connection { address, supersede });
        Ok(Registered {
            node_id,
            replaced,
            superseded,
        })
    }

    /// Register a node with no connection behind it and return its node ID
    fn register(&mut self, registration: NodeRegistration) -> String {
        let node_id = format!("node_{}", Uuid::new_v4());
        let session = NodeSession {
            node_id: node_id.clone(),
            device_id: registration.device_id,
            display_name: registration.display_name,
            platform: registration.platform,
            device_family: registration.device_family,
            caps: registration.caps,
            commands: registration.commands,
            connected_at: chrono::Utc::now(),
        };
        self.nodes.insert(node_id.clone(), session);
        node_id
    }

    /// Unregister a node. Its pending invocations are dropped, so whoever
    /// waits on one learns the node is gone instead of waiting out the
    /// timeout
    pub fn unregister(&mut self, node_id: &str) -> Option<NodeSession> {
        self.connections.remove(node_id);
        self.pending.retain(|_, (node, _)| node != node_id);
        self.nodes.remove(node_id)
    }

    /// Get a node by ID
    #[must_use]
    pub fn get(&self, node_id: &str) -> Option<&NodeSession> {
        self.nodes.get(node_id)
    }

    /// List all connected nodes
    #[must_use]
    pub fn list(&self) -> Vec<&NodeSession> {
        self.nodes.values().collect()
    }

    /// Find a node that has the given capability
    #[must_use]
    pub fn find_by_cap(&self, cap: &str) -> Option<&NodeSession> {
        self.nodes
            .values()
            .find(|n| n.caps.iter().any(|c| c == cap))
    }

    /// Find a node that supports the given command
    #[must_use]
    pub fn find_by_command(&self, command: &str) -> Option<&NodeSession> {
        self.nodes
            .values()
            .find(|n| n.commands.iter().any(|c| c == command))
    }

    /// Prepare an invocation, returning (`correlation_id`, receiver)
    ///
    /// The caller should send the request to the node and await the receiver
    ///
    /// # Errors
    ///
    /// Returns error if the node is not found
    pub fn prepare_invoke(
        &mut self,
        node_id: &str,
    ) -> anyhow::Result<(String, oneshot::Receiver<InvokeResult>)> {
        if !self.nodes.contains_key(node_id) {
            anyhow::bail!("node '{node_id}' not found");
        }

        let correlation_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.pending
            .insert(correlation_id.clone(), (node_id.to_string(), tx));

        Ok((correlation_id, rx))
    }

    /// Handle a response from `node_id` for a pending invocation
    ///
    /// Returns true if the correlation ID was found, was sent to `node_id`,
    /// and resolved. A node cannot answer another node's invocation
    pub fn handle_response(
        &mut self,
        node_id: &str,
        correlation_id: &str,
        result: InvokeResult,
    ) -> bool {
        if self
            .pending
            .get(correlation_id)
            .is_none_or(|(node, _)| node != node_id)
        {
            return false;
        }
        self.pending
            .remove(correlation_id)
            .is_some_and(|(_, tx)| tx.send(result).is_ok())
    }

    /// Number of connected nodes
    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether the registry is empty
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_registration() -> NodeRegistration {
        NodeRegistration {
            device_id: "device_123".to_string(),
            display_name: Some("My MacBook".to_string()),
            platform: "darwin".to_string(),
            device_family: Some("laptop".to_string()),
            caps: vec!["audio".to_string(), "display".to_string()],
            commands: vec!["system.run".to_string(), "device.info".to_string()],
        }
    }

    fn from_device(device_id: &str) -> NodeRegistration {
        NodeRegistration {
            device_id: device_id.to_string(),
            ..sample_registration()
        }
    }

    fn address(last: u8) -> IpAddr {
        IpAddr::from([192, 0, 2, last])
    }

    #[test]
    fn registration_stops_at_the_cap() {
        let mut registry = NodeRegistry::new();
        for n in 0..MAX_NODES {
            let ip = Some(address(u8::try_from(n / MAX_NODES_PER_ADDRESS).unwrap()));
            assert!(
                registry
                    .try_register(from_device(&format!("d{n}")), ip)
                    .is_ok()
            );
        }
        assert_eq!(
            registry
                .try_register(from_device("one-more"), Some(address(200)))
                .err(),
            Some(Refused::Full)
        );
        assert_eq!(registry.len(), MAX_NODES);
    }

    #[test]
    fn one_address_holds_a_few_nodes_at_most() {
        let mut registry = NodeRegistry::new();
        for n in 0..MAX_NODES_PER_ADDRESS {
            assert!(
                registry
                    .try_register(from_device(&format!("d{n}")), Some(address(1)))
                    .is_ok()
            );
        }
        assert_eq!(
            registry
                .try_register(from_device("one-more"), Some(address(1)))
                .err(),
            Some(Refused::AddressFull)
        );
        assert!(
            registry
                .try_register(from_device("elsewhere"), Some(address(2)))
                .is_ok()
        );
    }

    #[test]
    fn reregistering_a_device_replaces_its_old_session() {
        let mut registry = NodeRegistry::new();
        let mut first = registry
            .try_register(from_device("phone"), Some(address(1)))
            .unwrap();
        let second = registry
            .try_register(from_device("phone"), Some(address(1)))
            .unwrap();

        assert_eq!(second.replaced.as_deref(), Some(first.node_id.as_str()));
        assert!(
            first.superseded.try_recv().is_ok(),
            "the old socket is told to close"
        );
        assert!(registry.get(&first.node_id).is_none());
        assert!(registry.get(&second.node_id).is_some());
        assert_eq!(registry.len(), 1);

        // The old socket's cleanup leaves the new session alone
        registry.unregister(&first.node_id);
        assert!(registry.get(&second.node_id).is_some());
    }

    #[test]
    fn a_device_reconnecting_to_a_full_gateway_takes_its_own_slot() {
        let mut registry = NodeRegistry::new();
        for n in 0..MAX_NODES {
            let ip = Some(address(u8::try_from(n / MAX_NODES_PER_ADDRESS).unwrap()));
            registry
                .try_register(from_device(&format!("d{n}")), ip)
                .unwrap();
        }
        assert!(
            registry
                .try_register(from_device("d0"), Some(address(0)))
                .is_ok()
        );
        assert_eq!(registry.len(), MAX_NODES);
    }

    #[test]
    fn register_and_get() {
        let mut registry = NodeRegistry::new();
        let node_id = registry.register(sample_registration());

        let node = registry.get(&node_id).unwrap();
        assert_eq!(node.device_id, "device_123");
        assert_eq!(node.platform, "darwin");
    }

    #[test]
    fn unregister_removes_node() {
        let mut registry = NodeRegistry::new();
        let node_id = registry.register(sample_registration());
        assert_eq!(registry.len(), 1);

        let removed = registry.unregister(&node_id);
        assert!(removed.is_some());
        assert!(registry.is_empty());
    }

    #[test]
    fn find_by_cap() {
        let mut registry = NodeRegistry::new();
        registry.register(sample_registration());

        assert!(registry.find_by_cap("audio").is_some());
        assert!(registry.find_by_cap("camera").is_none());
    }

    #[test]
    fn find_by_command() {
        let mut registry = NodeRegistry::new();
        registry.register(sample_registration());

        assert!(registry.find_by_command("system.run").is_some());
        assert!(registry.find_by_command("browser.proxy").is_none());
    }

    #[test]
    fn prepare_invoke_unknown_node() {
        let mut registry = NodeRegistry::new();
        assert!(registry.prepare_invoke("nonexistent").is_err());
    }

    #[test]
    fn invoke_round_trip() {
        let mut registry = NodeRegistry::new();
        let node_id = registry.register(sample_registration());

        let (corr_id, mut rx) = registry.prepare_invoke(&node_id).unwrap();

        let result = InvokeResult {
            ok: true,
            payload: Some(serde_json::json!({"status": "done"})),
            error: None,
        };

        let other = registry.register(from_device("other"));
        assert!(!registry.handle_response(&other, &corr_id, result.clone()));
        assert!(registry.handle_response(&node_id, &corr_id, result));

        let received = rx.try_recv().unwrap();
        assert!(received.ok);
    }

    #[test]
    fn unregistering_a_node_drops_its_pending_invocations() {
        let mut registry = NodeRegistry::new();
        let node_id = registry.register(sample_registration());
        let other = registry.register(from_device("other"));
        let (_, mut gone) = registry.prepare_invoke(&node_id).unwrap();
        let (_, mut kept) = registry.prepare_invoke(&other).unwrap();

        registry.unregister(&node_id);
        assert!(matches!(
            gone.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert!(matches!(
            kept.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn ipv6_peers_count_by_their_64() {
        let host = |last: u16| IpAddr::from([0x2001, 0xdb8, 0, 1, 0, 0, 0, last]);
        assert_eq!(address_group(host(1)), address_group(host(2)));
        assert_ne!(
            address_group(host(1)),
            address_group(IpAddr::from([0x2001, 0xdb8, 0, 2, 0, 0, 0, 1]))
        );
        let mapped = IpAddr::from(std::net::Ipv4Addr::new(192, 0, 2, 1).to_ipv6_mapped());
        assert_eq!(address_group(mapped), IpAddr::from([192, 0, 2, 1]));

        let mut registry = NodeRegistry::new();
        for n in 0..MAX_NODES_PER_ADDRESS {
            let ip = Some(host(u16::try_from(n).unwrap()));
            assert!(
                registry
                    .try_register(from_device(&format!("d{n}")), ip)
                    .is_ok()
            );
        }
        assert_eq!(
            registry
                .try_register(from_device("one-more"), Some(host(999)))
                .err(),
            Some(Refused::AddressFull)
        );
    }
}
