use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::error::{Error, Result};
use crate::types::Family;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalAddress {
    pub interface: String,
    pub addr: IpAddr,
}

pub fn list_local_addresses() -> Result<Vec<LocalAddress>> {
    let interfaces = if_addrs::get_if_addrs()
        .map_err(|e| Error::IpSource(format!("enumerate interfaces: {e}")))?;
    let mut out: Vec<LocalAddress> = interfaces
        .into_iter()
        .map(|iface| LocalAddress {
            interface: iface.name,
            addr: iface.addr.ip(),
        })
        .collect();
    out.sort_by(|a, b| {
        a.interface
            .cmp(&b.interface)
            .then_with(|| a.addr.cmp(&b.addr))
    });
    Ok(out)
}

pub fn select_public_local_address(
    addresses: &[LocalAddress],
    family: Family,
    ignored_interfaces: &[String],
) -> Option<IpAddr> {
    let order: &[Family] = match family {
        Family::Ipv4 => &[Family::Ipv4],
        Family::Ipv6 => &[Family::Ipv6],
        Family::Auto => &[Family::Ipv4, Family::Ipv6],
    };
    for &family in order {
        let candidate = addresses
            .iter()
            .filter(|entry| !interface_ignored(&entry.interface, ignored_interfaces))
            .filter(|entry| family.matches(&entry.addr))
            .filter(|entry| usable_address(&entry.addr, false))
            .min_by(|a, b| {
                a.interface
                    .cmp(&b.interface)
                    .then_with(|| a.addr.cmp(&b.addr))
            })
            .map(|entry| entry.addr);
        if candidate.is_some() {
            return candidate;
        }
    }
    None
}

pub fn usable_address(addr: &IpAddr, allow_private: bool) -> bool {
    match addr {
        IpAddr::V4(v4) => usable_v4(v4, allow_private),
        IpAddr::V6(v6) => usable_v6(v6, allow_private),
    }
}

fn usable_v4(addr: &Ipv4Addr, allow_private: bool) -> bool {
    if addr.is_unspecified() || addr.is_loopback() || addr.is_multicast() || addr.is_broadcast() {
        return false;
    }
    let octets = addr.octets();
    // link-local 169.254.0.0/16
    if octets[0] == 169 && octets[1] == 254 {
        return false;
    }
    // special-purpose ranges: 0.0.0.0/8, 240.0.0.0/4, benchmarking
    // 198.18.0.0/15, and documentation 192.0.2.0/24, 198.51.100.0/24,
    // 203.0.113.0/24.
    if octets[0] == 0
        || octets[0] >= 240
        || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 2)
        || (octets[0] == 198 && octets[1] == 51 && octets[2] == 100)
        || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113)
    {
        return false;
    }
    if !allow_private {
        if addr.is_private() {
            return false;
        }
        // RFC 6598 CGNAT 100.64.0.0/10
        if octets[0] == 100 && (64..=127).contains(&octets[1]) {
            return false;
        }
    }
    true
}

fn usable_v6(addr: &Ipv6Addr, allow_private: bool) -> bool {
    if addr.is_unspecified() || addr.is_loopback() || addr.is_multicast() {
        return false;
    }
    let segments = addr.segments();
    // link-local fe80::/10
    if segments[0] & 0xffc0 == 0xfe80 {
        return false;
    }
    // documentation 2001:db8::/32
    if segments[0] == 0x2001 && segments[1] == 0x0db8 {
        return false;
    }
    // unique local fc00::/7
    if !allow_private && segments[0] & 0xfe00 == 0xfc00 {
        return false;
    }
    if addr.to_ipv4_mapped().is_some() {
        return false;
    }
    true
}

fn interface_ignored(name: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| glob_match(name, pattern))
}

fn glob_match(value: &str, pattern: &str) -> bool {
    // Interface patterns are intentionally tiny: literal names plus `*`
    // wildcards (prefix/suffix/contains).
    if !pattern.contains('*') {
        return value == pattern;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.first().is_some_and(|p| !p.is_empty()) && !value.starts_with(parts[0]) {
        return false;
    }
    if parts.last().is_some_and(|p| !p.is_empty()) && !value.ends_with(parts[parts.len() - 1]) {
        return false;
    }
    let mut rest = value;
    for part in &parts {
        if part.is_empty() {
            continue;
        }
        match rest.find(part) {
            Some(idx) => rest = &rest[idx + part.len()..],
            None => return false,
        }
    }
    true
}

pub fn parse_egress_ip(body: &str) -> Option<IpAddr> {
    let trimmed = body.trim();
    if let Ok(addr) = trimmed.parse::<IpAddr>() {
        return Some(addr);
    }
    let value: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    for key in ["ip", "origin", "query"] {
        if let Some(text) = value.get(key).and_then(|v| v.as_str())
            && let Ok(addr) = text
                .split(',')
                .next()
                .unwrap_or(text)
                .trim()
                .parse::<IpAddr>()
        {
            return Some(addr);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    fn addr(iface: &str, ip: &str) -> LocalAddress {
        LocalAddress {
            interface: iface.to_string(),
            addr: ip.parse().unwrap(),
        }
    }

    #[test]
    fn selects_public_local_address_by_family_and_ignored_interfaces() {
        let addrs = vec![
            addr("lo", "127.0.0.1"),
            addr("wlan0", "192.168.31.114"),
            addr("eth1", "8.8.8.8"),
            addr("tun0", "2001:4860:4860::8888"),
            addr("tailscale0", "100.64.1.2"),
            addr("enp2s0", "2001:db8::1"),
        ];
        let ignored = vec![
            "lo".to_string(),
            "tailscale*".to_string(),
            "tun*".to_string(),
        ];
        let v4: IpAddr = "8.8.8.8".parse().unwrap();
        let v6: IpAddr = "2001:4860:4860::8888".parse().unwrap();
        assert_eq!(
            select_public_local_address(&addrs, Family::Ipv4, &ignored),
            Some(v4)
        );
        assert_eq!(
            select_public_local_address(&addrs, Family::Ipv6, &ignored),
            None
        );
        assert_eq!(
            select_public_local_address(&addrs, Family::Auto, &ignored),
            Some(v4)
        );

        let ignored_without_tun = vec!["lo".to_string(), "tailscale*".to_string()];
        assert_eq!(
            select_public_local_address(&addrs, Family::Ipv6, &ignored_without_tun),
            Some(v6)
        );
        assert_eq!(
            select_public_local_address(&addrs, Family::Auto, &ignored_without_tun),
            Some(v4)
        );

        let all_ignored = vec!["*".to_string()];
        assert_eq!(
            select_public_local_address(&addrs, Family::Auto, &all_ignored),
            None
        );
        let private_or_special = vec![
            addr("lo", "127.0.0.1"),
            addr("wlan0", "192.168.31.114"),
            addr("tailscale0", "100.64.1.2"),
            addr("enp2s0", "2001:db8::1"),
        ];
        assert_eq!(
            select_public_local_address(&private_or_special, Family::Auto, &ignored),
            None
        );
    }

    #[test]
    fn rejects_special_purpose_addresses() {
        for addr in [
            "0.0.0.1",
            "198.18.0.1",
            "203.0.113.5",
            "240.0.0.1",
            "2001:db8::1",
        ] {
            let ip: IpAddr = addr.parse().unwrap();
            assert!(!usable_address(&ip, false), "{addr} should not be usable");
        }
    }

    #[test]
    fn parses_egress_text_and_json() {
        assert_eq!(
            parse_egress_ip("203.0.113.10\n"),
            Some("203.0.113.10".parse().unwrap())
        );
        assert_eq!(
            parse_egress_ip("{\"ip\":\"2001:4860:4860::8888\"}"),
            Some("2001:4860:4860::8888".parse().unwrap())
        );
        assert_eq!(parse_egress_ip("not-an-ip"), None);
    }
}
