//! SSRF address policy shared by every connector that fetches a merchant-supplied feed URL.
//!
//! A feed URL is untrusted input, so resolving it must never reach loopback, a private network or a
//! cloud metadata endpoint. The check lives here rather than in each connector crate because a
//! connector that forgets one range (for example CGNAT or IPv4-mapped IPv6) is an SSRF hole; the
//! `web-embed` connector reuses this function for the same reason.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// `true` when a feed fetch must refuse to connect to `ip`.
///
/// Includes loopback, RFC 1918 private space, link-local (including the `169.254.169.254` metadata
/// endpoint), CGNAT, broadcasting, multicast and documentation/reserved ranges; for IPv6 the
/// loopback, unspecified, multicast, unique-local and link-local prefixes plus IPv4-mapped
/// addresses whose mapped IPv4 is itself forbidden (so `::ffff:127.0.0.1` cannot slip through).
pub fn is_forbidden_feed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ipv4) => is_forbidden_feed_ipv4(ipv4),
        IpAddr::V6(ipv6) => is_forbidden_feed_ipv6(ipv6),
    }
}

fn is_forbidden_feed_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19))
        || a >= 240
}

fn is_forbidden_feed_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_forbidden_feed_ipv4(mapped);
    }
    let segments = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (segments[0] & 0xfe00) == 0xfc00
        || (segments[0] & 0xffc0) == 0xfe80
}

#[cfg(test)]
mod tests {
    use super::*;

    fn forbidden(raw: &str) -> bool {
        is_forbidden_feed_ip(raw.parse().expect("an IP literal"))
    }

    #[test]
    fn loopback_private_and_metadata_addresses_are_forbidden() {
        for raw in [
            "127.0.0.1",
            "127.255.255.254",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "192.0.2.10",
            "198.51.100.7",
            "203.0.113.9",
            "198.18.0.1",
            "240.0.0.1",
            "::1",
            "::",
            "ff02::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
        ] {
            assert!(forbidden(raw), "{raw} must be refused");
        }
    }

    #[test]
    fn public_addresses_are_allowed() {
        for raw in [
            "93.184.216.34",
            "1.1.1.1",
            "8.8.8.8",
            "172.32.0.1",
            "100.128.0.1",
            "2606:4700:4700::1111",
        ] {
            assert!(!forbidden(raw), "{raw} must be allowed");
        }
    }
}
