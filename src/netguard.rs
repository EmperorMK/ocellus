use std::env;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};

pub const ALLOW_PRIVATE_ENV: &str = "OCELLUS_ALLOW_PRIVATE_NET";

fn metadata_host(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "metadata.google.internal" | "metadata.goog" | "instance-data"
    )
}

pub fn validate_browser_url(raw: &str, allow_local: bool) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("url is required".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err(non_web_refusal(trimmed));
    }
    if allow_local {
        return Ok(());
    }
    check_url(trimmed)
}

fn non_web_refusal(raw: &str) -> String {
    if let Some(idx) = raw.find(':') {
        let candidate = &raw[..idx];
        if !candidate.is_empty()
            && candidate
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.')
            && !raw[idx + 1..].chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
        {
            return format!(
                "the {}: scheme is refused by design; only http:// and https:// URLs may be opened. For a local file, use ocellus open --file <path>.",
                candidate.to_ascii_lowercase()
            );
        }
    }
    format!(
        "{:?} does not look like a URL: a scheme such as https:// is required. For a local file, use ocellus open --file <path>.",
        raw
    )
}

fn parse_host_port(raw: &str) -> Result<(String, u16), String> {
    let lower = raw.to_ascii_lowercase();
    let default_port = if lower.starts_with("https://") { 443 } else { 80 };
    let after_scheme = raw
        .split_once("://")
        .map(|(_, r)| r)
        .ok_or_else(|| "url must start with http:// or https://".to_string())?;
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    if host_port.is_empty() {
        return Err("url has no host".to_string());
    }
    if host_port.starts_with('[') {
        if let Some(end) = host_port.find(']') {
            let host = host_port[1..end].to_string();
            let rest = &host_port[end + 1..];
            let port = rest
                .strip_prefix(':')
                .and_then(|p| p.parse::<u16>().ok())
                .unwrap_or(default_port);
            return Ok((host, port));
        }
        return Err("url has invalid IPv6 host".to_string());
    }
    if let Some((h, p)) = host_port.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return Ok((h.to_string(), port));
        }
    }
    Ok((host_port.to_string(), default_port))
}

fn overrides() -> Vec<String> {
    let raw = env::var(ALLOW_PRIVATE_ENV).unwrap_or_default();
    raw.split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn matches_cidr(ip: IpAddr, cidr: &str) -> bool {
    let Some((net_str, prefix_str)) = cidr.split_once('/') else {
        return false;
    };
    let Ok(prefix) = prefix_str.parse::<u32>() else {
        return false;
    };
    match (ip, net_str.parse::<IpAddr>()) {
        (IpAddr::V4(v4), Ok(IpAddr::V4(net4))) if prefix <= 32 => {
            let mask = if prefix == 0 { 0u32 } else { !0u32 << (32 - prefix) };
            (u32::from(v4) & mask) == (u32::from(net4) & mask)
        }
        (IpAddr::V6(v6), Ok(IpAddr::V6(net6))) if prefix <= 128 => {
            let mask = if prefix == 0 { 0u128 } else { !0u128 << (128 - prefix) };
            (u128::from(v6) & mask) == (u128::from(net6) & mask)
        }
        _ => false,
    }
}

fn matches_override(addr: Option<IpAddr>, host: &str) -> bool {
    let list = overrides();
    if list.is_empty() {
        return false;
    }
    let lower_host = host.to_ascii_lowercase();
    for entry in list {
        if let Some(ip) = addr {
            if matches_cidr(ip, &entry) {
                return true;
            }
            if let Ok(parsed_ip) = entry.parse::<IpAddr>() {
                if parsed_ip == ip {
                    return true;
                }
            }
        }
        if entry == lower_host {
            return true;
        }
    }
    false
}

fn private_reason_v4(v4: Ipv4Addr) -> Option<&'static str> {
    let o = v4.octets();
    if v4.is_loopback() {
        Some("loopback (this machine)")
    } else if v4.is_unspecified() {
        Some("the unspecified address")
    } else if v4.is_link_local() {
        Some("link-local, which includes cloud instance metadata")
    } else if v4.is_private() {
        Some("private address space")
    } else if o[0] == 100 && (o[1] & 0b1100_0000) == 64 {
        Some("carrier-grade NAT, often a hypervisor management interface")
    } else if v4.is_multicast() || v4.is_broadcast() {
        Some("multicast")
    } else {
        None
    }
}

fn private_reason_v6(v6: Ipv6Addr) -> Option<&'static str> {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return private_reason_v4(v4);
    }
    let segs = v6.segments();
    if v6.is_loopback() {
        Some("loopback (this machine)")
    } else if v6.is_unspecified() {
        Some("the unspecified address")
    } else if (segs[0] & 0xffc0) == 0xfe80 {
        Some("link-local, which includes cloud instance metadata")
    } else if (segs[0] & 0xfe00) == 0xfc00 {
        Some("private address space")
    } else if v6.is_multicast() {
        Some("multicast")
    } else {
        None
    }
}

pub fn check_addr(addr: IpAddr, host: &str) -> Result<(), String> {
    if matches_override(Some(addr), host) {
        return Ok(());
    }
    let reason = match addr {
        IpAddr::V4(v4) => private_reason_v4(v4),
        IpAddr::V6(v6) => private_reason_v6(v6),
    };
    if let Some(r) = reason {
        return Err(format!("destination is on this host's own network: {} is {}", addr, r));
    }
    Ok(())
}

pub fn check_url(raw: &str) -> Result<(), String> {
    let (host, port) = parse_host_port(raw)?;
    if metadata_host(&host) && !matches_override(None, &host) {
        return Err(format!(
            "destination is on this host's own network: {} is the cloud instance metadata service",
            host
        ));
    }
    if matches_override(None, &host) {
        return Ok(());
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return check_addr(ip, &host);
    }
    if let Ok(addrs) = (host.as_str(), port).to_socket_addrs() {
        for sa in addrs {
            check_addr(sa.ip(), &host)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_private_and_non_http() {
        assert!(validate_browser_url("file:///etc/passwd", false).is_err());
        assert!(validate_browser_url("javascript:alert(1)", false).is_err());
        assert!(validate_browser_url("http://127.0.0.1:8080/", false).is_err());
        assert!(validate_browser_url("http://169.254.169.254/latest", false).is_err());
        assert!(validate_browser_url("http://100.64.0.1/", false).is_err());
        assert!(validate_browser_url("http://127.0.0.1:8080/", true).is_ok());
        assert!(validate_browser_url("file:///etc/passwd", true).is_err());
    }
}
