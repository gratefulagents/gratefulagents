//! Whether an address is on the public internet. What a run has the cloud
//! reach for it must be: a clone, one of the user's web servers through the
//! gratefulagents server, or a sign-in refreshed there, would otherwise reach the
//! cluster, the cloud's own services, or the machine itself.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Why an address is not reached.
#[derive(Debug, PartialEq, Eq)]
pub enum Unreached {
    /// Its host could not be found, which may pass.
    NotFound(String),
    /// Its host is not on the public internet.
    Private(String),
    /// It names no host.
    NoHost,
}

impl std::fmt::Display for Unreached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(host) => write!(f, "could not find {host}"),
            Self::Private(host) => write!(f, "{host} is not on the public internet"),
            Self::NoHost => f.write_str("the address names no host"),
        }
    }
}

impl std::error::Error for Unreached {}

/// The addresses the host of `url` has now, all on the public internet
/// unless `private` allows others: where to reach it, and nowhere else, so a
/// name that resolves elsewhere later changes nothing. An address written as
/// numbers is judged as it is.
pub async fn addresses(url: &reqwest::Url, private: bool) -> Result<Vec<SocketAddr>, Unreached> {
    let host = url.host_str().ok_or(Unreached::NoHost)?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port = url.port_or_known_default().unwrap_or(443);
    let found: Vec<SocketAddr> = match tokio::net::lookup_host((host, port)).await {
        Ok(found) => found.collect(),
        Err(_) => Vec::new(),
    };
    if found.is_empty() {
        return Err(Unreached::NotFound(host.to_owned()));
    }
    if !private && !found.iter().all(|address| public(address.ip())) {
        return Err(Unreached::Private(host.to_owned()));
    }
    Ok(found)
}

/// Whether `ip` is on the public internet: not this machine, a private or
/// shared network, a link, or a block set aside.
pub fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(ip) => public_v4(ip),
            None => public_v6(ip),
        },
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        || a >= 240
        // Shared by carriers, and inside some clouds.
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19)))
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    let embedded = |high: u16, low: u16| {
        let [a, b] = high.to_be_bytes();
        let [c, d] = low.to_be_bytes();
        public_v4(Ipv4Addr::new(a, b, c, d))
    };
    if s[0] == 0x64 && s[1] == 0xff9b {
        return embedded(s[6], s[7]);
    }
    if s[0] == 0x2002 {
        return embedded(s[1], s[2]);
    }
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
        // Site-local, Teredo, documentation, discard, and the old v4 form.
        || (s[0] & 0xffc0) == 0xfec0
        || (s[0] == 0x2001 && (s[1] == 0 || s[1] == 0x0db8))
        || (s[0] == 0x0100 && s[1..4] == [0, 0, 0])
        || s[..6] == [0; 6])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_are_public() {
        for private in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "::ffff:127.0.0.1",
            "fd00::1",
            "fe80::1",
            "64:ff9b::a00:1",
            "2002:a00:1::",
            "::10.0.0.1",
        ] {
            assert!(!public(private.parse().unwrap()), "{private}");
        }
        for open in ["140.82.112.3", "2606:50c0:8000::153", "64:ff9b::8c52:7003"] {
            assert!(public(open.parse().unwrap()), "{open}");
        }
    }

    #[tokio::test]
    async fn an_address_is_judged_by_where_its_name_leads() {
        let url = |url: &str| reqwest::Url::parse(url).unwrap();
        for private in [
            "http://localhost:9/x",
            "http://127.0.0.1/x",
            "http://2130706433/x",
            "http://0x7f.0.0.1/x",
            "http://169.254.169.254/latest",
            "http://[::ffff:10.0.0.1]/x",
        ] {
            let refused = addresses(&url(private), false).await;
            assert!(
                matches!(refused, Err(Unreached::Private(_))),
                "{private}: {refused:?}"
            );
            assert!(addresses(&url(private), true).await.is_ok(), "{private}");
        }
        let found = addresses(&url("https://140.82.112.3/x"), false).await;
        assert_eq!(found.unwrap(), ["140.82.112.3:443".parse().unwrap()]);
    }
}
