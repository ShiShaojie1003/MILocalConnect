//! Local IPv4 interface enumeration used for multicast and certificate SANs.

use std::net::{IpAddr, SocketAddrV4, UdpSocket};

/// Non-loopback, non-link-local IPv4 addresses of local interfaces.
///
/// Falls back to a routing-table probe (and finally an empty list) when the
/// adapter list cannot be enumerated.
#[must_use]
pub fn local_ipv4_interfaces() -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    if let Ok(adapters) = if_addrs::get_if_addrs() {
        for adapter in adapters {
            if adapter.is_loopback() {
                continue;
            }
            if let if_addrs::IfAddr::V4(v4) = adapter.addr {
                let ip = v4.ip.to_string();
                if !ip.starts_with("169.254.") && !result.contains(&ip) {
                    result.push(ip);
                }
            }
        }
    }
    if result.is_empty()
        && let Some(ip) = primary_via_udp()
    {
        result.push(ip);
    }
    result
}

/// Best-effort primary LAN IPv4 address, preferring typical private ranges.
#[must_use]
pub fn primary_ipv4() -> String {
    let list = local_ipv4_interfaces();
    if list.is_empty() {
        return "127.0.0.1".to_owned();
    }
    let score = |ip: &str| -> u8 {
        if ip.starts_with("192.168.") {
            0
        } else if ip.starts_with("10.") {
            1
        } else if is_172_private(ip) {
            2
        } else {
            3
        }
    };
    let mut best = list[0].clone();
    let mut best_score = score(&best);
    for ip in list.iter().skip(1) {
        let candidate = score(ip);
        if candidate < best_score {
            best.clone_from(ip);
            best_score = candidate;
        }
    }
    best
}

fn is_172_private(ip: &str) -> bool {
    let mut parts = ip.split('.');
    if parts.next() != Some("172") {
        return false;
    }
    parts
        .next()
        .and_then(|part| part.parse::<u8>().ok())
        .is_some_and(|second| (16..=31).contains(&second))
}

#[allow(deprecated)]
fn primary_via_udp() -> Option<String> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    // No packets are sent by connect() on UDP; it only selects the route.
    socket
        .connect(SocketAddrV4::new(std::net::Ipv4Addr::new(8, 8, 8, 8), 80))
        .ok()?;
    match socket.local_addr().ok()? {
        std::net::SocketAddr::V4(addr) => {
            let ip = addr.ip().to_string();
            if ip.starts_with("127.") || ip == "0.0.0.0" {
                None
            } else {
                Some(ip)
            }
        }
        std::net::SocketAddr::V6(_) => None,
    }
}

/// Returns whether `ip` parses as a usable IPv4 address.
#[must_use]
pub fn parse_ipv4(ip: &str) -> Option<std::net::Ipv4Addr> {
    ip.parse::<IpAddr>().ok().and_then(|addr| match addr {
        IpAddr::V4(v4) => Some(v4),
        IpAddr::V6(_) => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_ip_is_not_link_local() {
        let ip = primary_ipv4();
        assert_ne!(ip, "");
        assert!(parse_ipv4(&ip).is_some());
        for iface in local_ipv4_interfaces() {
            assert!(!iface.starts_with("127."));
            assert!(!iface.starts_with("169.254."));
        }
    }
}
