//! `beacon connect`: show a phone how to reach this gateway, as a QR code
//!
//! The code carries the gateway's addresses and its API key, so the Beacon app
//! connects without either being typed. It is plain JSON rather than a link,
//! so the key never lands in a URL, where browsers and servers keep it

use std::net::{IpAddr, Ipv4Addr, UdpSocket};

use serde::Serialize;

use crate::api::exposure;
use crate::config::ApiServerConfig;

/// Version of the code's JSON
const CODE_VERSION: u8 = 1;

/// Most addresses the code carries, so it stays easy to scan
const MAX_URLS: usize = 4;

/// Network interfaces that only reach containers and virtual machines on this
/// machine
const VIRTUAL_INTERFACES: [&str; 7] =
    ["docker", "br-", "veth", "virbr", "cni", "flannel", "podman"];

/// Why there is no code to show
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConnectError {
    /// The gateway listens on this machine only
    #[error(
        "this gateway answers this computer only. Set BEACON_API_KEY to a key of your own and \
         BEACON_API_HOST=0.0.0.0, restart the gateway, then run this again"
    )]
    ThisMachineOnly,
    /// No network address a phone could use
    #[error(
        "this computer has no network address. Connect it to your network, then run this again"
    )]
    NoAddress,
    /// The addresses and key are too long for a QR code
    #[error("the gateway's API key is too long for a QR code")]
    TooLong,
}

/// What the QR code carries
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct ConnectCode {
    beacon: u8,
    /// The gateway's addresses, best first
    pub urls: Vec<String>,
    /// Its API key, left out when it has none
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

impl ConnectCode {
    /// Build the code for a gateway configured as `server`, on a machine with
    /// the network addresses `addresses`, best first
    ///
    /// # Errors
    ///
    /// Fails when a phone could not reach the gateway
    pub fn new(server: &ApiServerConfig, addresses: &[Ipv4Addr]) -> Result<Self, ConnectError> {
        let host = exposure::listen_host(server.host.as_deref(), server.api_key.is_some());
        if exposure::is_loopback(&host) {
            return Err(ConnectError::ThisMachineOnly);
        }

        let hosts: Vec<String> = match host.trim_matches(['[', ']']).parse::<IpAddr>() {
            Ok(ip) if ip.is_unspecified() => addresses
                .iter()
                .take(MAX_URLS)
                .map(ToString::to_string)
                .collect(),
            Ok(IpAddr::V6(ip)) => vec![format!("[{ip}]")],
            _ => vec![host],
        };
        if hosts.is_empty() {
            return Err(ConnectError::NoAddress);
        }

        Ok(Self {
            beacon: CODE_VERSION,
            urls: hosts
                .iter()
                .map(|host| format!("http://{host}:{}", server.port))
                .collect(),
            key: server.api_key.as_deref().map(|key| key.trim().to_string()),
        })
    }

    /// Draw the code in Unicode half blocks. With `colors` it is black on
    /// white whatever the terminal's colors are
    ///
    /// # Errors
    ///
    /// Fails when the code is too long
    pub fn qr_text(&self, colors: bool) -> Result<String, ConnectError> {
        use qrcode::render::unicode::Dense1x2;

        let json = serde_json::to_vec(self).map_err(|_| ConnectError::TooLong)?;
        let code = qrcode::QrCode::new(json).map_err(|_| ConnectError::TooLong)?;
        let image = code.render::<Dense1x2>().quiet_zone(true).build();
        if !colors {
            return Ok(image);
        }
        let lines: Vec<String> = image
            .lines()
            .map(|line| format!("\x1b[30;107m{line}\x1b[0m"))
            .collect();
        Ok(lines.join("\n"))
    }
}

/// This machine's IPv4 addresses a phone on the same network could use, the
/// one it reaches other networks through first
#[must_use]
pub fn network_addresses() -> Vec<Ipv4Addr> {
    let found = if_addrs::get_if_addrs().unwrap_or_default();
    let found = found.iter().filter_map(|interface| match &interface.addr {
        if_addrs::IfAddr::V4(addr) => Some(Found {
            interface: interface.name.as_str(),
            ip: addr.ip,
            // A network of one address, as VPNs give out
            tunnel: addr.netmask == Ipv4Addr::BROADCAST,
        }),
        if_addrs::IfAddr::V6(_) => None,
    });
    usable_addresses(found, main_address())
}

/// An address of this machine
struct Found<'a> {
    interface: &'a str,
    ip: Ipv4Addr,
    /// Whether it belongs to a VPN, which only reaches a phone on the same VPN
    tunnel: bool,
}

/// The addresses in `found` worth trying from a phone: `main` first, and
/// those of a VPN last
fn usable_addresses<'a>(
    found: impl Iterator<Item = Found<'a>>,
    main: Option<Ipv4Addr>,
) -> Vec<Ipv4Addr> {
    let mut addresses: Vec<Found<'a>> = found
        .filter(|address| {
            !address.ip.is_loopback()
                && !address.ip.is_link_local()
                && !VIRTUAL_INTERFACES
                    .iter()
                    .any(|prefix| address.interface.starts_with(prefix))
        })
        .collect();
    addresses.sort_by_key(|address| (address.tunnel, Some(address.ip) != main));
    addresses.into_iter().map(|address| address.ip).collect()
}

/// The address this machine reaches other networks from. Connecting a UDP
/// socket only picks a route, so nothing is sent
fn main_address() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    // An address reserved for documentation, so it is never a real host
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 20);
    const WIRED: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 21);

    fn server(host: Option<&str>, key: Option<&str>) -> ApiServerConfig {
        ApiServerConfig {
            port: 18790,
            api_key: key.map(str::to_string),
            host: host.map(str::to_string),
            cors_origins: None,
            allowed_hosts: Vec::new(),
            public_url: None,
            manifold_url: None,
            vortex_url: None,
            static_dir: None,
        }
    }

    #[test]
    fn the_code_carries_every_address_and_the_key() {
        let code = ConnectCode::new(&server(Some("0.0.0.0"), Some("a-key")), &[HOME, WIRED]);

        // The Beacon app reads exactly this
        assert_eq!(
            serde_json::to_string(&code.unwrap()).unwrap(),
            r#"{"beacon":1,"urls":["http://10.0.0.20:18790","http://10.0.0.21:18790"],"key":"a-key"}"#
        );
    }

    #[test]
    fn a_gateway_with_no_key_leaves_it_out() {
        let code = ConnectCode::new(&server(Some("10.0.0.20"), None), &[]).unwrap();

        assert_eq!(
            serde_json::to_string(&code).unwrap(),
            r#"{"beacon":1,"urls":["http://10.0.0.20:18790"]}"#
        );
    }

    #[test]
    fn a_gateway_a_phone_cannot_reach_says_what_to_do() {
        assert_eq!(
            ConnectCode::new(&server(Some("127.0.0.1"), Some("a-key")), &[HOME]).err(),
            Some(ConnectError::ThisMachineOnly)
        );
        // With neither a host nor a key it listens on this machine only
        assert_eq!(
            ConnectCode::new(&server(None, None), &[HOME]).err(),
            Some(ConnectError::ThisMachineOnly)
        );
        assert_eq!(
            ConnectCode::new(&server(Some("0.0.0.0"), Some("a-key")), &[]).err(),
            Some(ConnectError::NoAddress)
        );
    }

    fn found(interface: &str, ip: Ipv4Addr, tunnel: bool) -> Found<'_> {
        Found {
            interface,
            ip,
            tunnel,
        }
    }

    #[test]
    fn addresses_only_this_machine_uses_are_left_out() {
        let all = [
            found("lo", Ipv4Addr::LOCALHOST, false),
            found("docker0", Ipv4Addr::new(172, 17, 0, 1), false),
            found("br-1a2b", Ipv4Addr::new(172, 18, 0, 1), false),
            found("eth1", Ipv4Addr::new(169, 254, 3, 4), false),
            found("eth0", WIRED, false),
            found("wlan0", HOME, false),
        ];

        assert_eq!(usable_addresses(all.into_iter(), Some(HOME)), [HOME, WIRED]);
    }

    #[test]
    fn a_vpn_comes_last_even_when_it_carries_the_traffic() {
        let vpn = Ipv4Addr::new(10, 64, 0, 2);
        let all = [found("wg0", vpn, true), found("wlan0", HOME, false)];

        assert_eq!(usable_addresses(all.into_iter(), Some(vpn)), [HOME, vpn]);
    }

    #[test]
    fn the_code_is_drawn_black_on_white_in_color() {
        let code = ConnectCode::new(&server(Some("0.0.0.0"), Some("a-key")), &[HOME]).unwrap();

        assert!(!code.qr_text(false).unwrap().contains('\x1b'));
        assert!(
            code.qr_text(true)
                .unwrap()
                .lines()
                .all(|line| line.starts_with("\x1b[30;107m") && line.ends_with("\x1b[0m"))
        );
    }
}
