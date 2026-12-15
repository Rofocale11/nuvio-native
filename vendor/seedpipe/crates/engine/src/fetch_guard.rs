//! Where a request made for a client may go (NEW-API-2): only to public
//! unicast addresses, unless [`EngineConfig::fetch_private`] allows the rest.
//! A client that hands the server a URL must not reach the server's own
//! loopback services, its LAN, or a cloud metadata endpoint through it.
//!
//! The check runs on the addresses a name resolves to, inside the client's
//! resolver, so the client connects only to the addresses checked: a name
//! cannot pass the check and then resolve elsewhere (DNS rebinding). Addresses
//! written in a URL never reach a resolver; [`allowed_host`] checks those on
//! every hop.
//!
//! [`EngineConfig::fetch_private`]: crate::EngineConfig::fetch_private

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// The error a refused destination fails with, found in a request error's
/// source chain.
#[derive(Debug)]
pub struct PrivateAddress;

impl std::fmt::Display for PrivateAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the host is a loopback, LAN or other non-public address")
    }
}

impl std::error::Error for PrivateAddress {}

/// Whether `ip` is a public unicast address: not loopback, private (RFC 1918,
/// ULA), shared (CGNAT), link-local (cloud metadata included), unspecified,
/// multicast or reserved, nor one of those inside an IPv6 address that embeds
/// an IPv4 one (mapped, compatible, NAT64, 6to4).
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => embedded_v4(v6).map_or_else(|| public_v6(v6), public_v4),
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0 // this network
        || a == 10
        || a == 127
        || a >= 224 // multicast, reserved, broadcast
        || (a == 100 && b & 0xc0 == 64) // shared 100.64/10
        || (a == 169 && b == 254) // link-local, metadata
        || (a == 172 && b & 0xf0 == 16)
        || (a == 192 && b == 168)
        || (a == 192 && b == 0 && c == 0) // protocol assignments
        || (a == 198 && b & 0xfe == 18)) // benchmarking
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let top = ip.segments()[0];
    !(ip.is_unspecified()
        || ip.is_loopback()
        || top & 0xfe00 == 0xfc00 // unique local
        || top & 0xff80 == 0xfe80 // link-local, and deprecated site-local
        || top & 0xff00 == 0xff00) // multicast
}

/// The IPv4 address an IPv6 one carries: IPv4-mapped (`::ffff:a.b.c.d`),
/// IPv4-compatible (`::a.b.c.d`, so `::` and `::1` too), NAT64
/// (`64:ff9b::a.b.c.d`) or 6to4 (`2002:aabb:ccdd::`).
fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let o = ip.octets();
    let tail = Ipv4Addr::new(o[12], o[13], o[14], o[15]);
    match ip.segments() {
        [0, 0, 0, 0, 0, 0 | 0xffff, ..] | [0x64, 0xff9b, 0, 0, 0, 0, ..] => Some(tail),
        [0x2002, ..] => Some(Ipv4Addr::new(o[2], o[3], o[4], o[5])),
        _ => None,
    }
}

/// Whether a URL's host may be fetched: an address written in it must be
/// public, and `localhost` names are refused too (behind a SOCKS5 proxy the
/// proxy resolves names, so this is all that can be checked there).
pub fn allowed_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Ipv4(ip) => public_v4(*ip),
        url::Host::Ipv6(ip) => is_public(IpAddr::V6(*ip)),
        url::Host::Domain(name) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            name != "localhost" && !name.ends_with(".localhost")
        }
    }
}

/// A resolver that yields only the public addresses of a name, and fails with
/// [`PrivateAddress`] when it has none.
pub(crate) struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|addr| is_public(addr.ip()))
                .collect();
            if addrs.is_empty() {
                return Err(PrivateAddress.into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_unicast_addresses_pass() {
        for refused in [
            "0.0.0.0",
            "127.0.0.1",
            "127.255.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.255",
            "192.0.0.170",
            "198.18.0.1",
            "224.0.0.251",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
            "::127.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "2002:c0a8:0101::1",
        ] {
            assert!(!is_public(refused.parse().unwrap()), "{refused}");
        }
        for public in [
            "1.1.1.1",
            "8.8.8.8",
            "100.128.0.1",
            "172.32.0.1",
            "192.0.2.1",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
            "2002:0808:0808::1",
        ] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn hosts_written_in_a_url_are_checked() {
        let allowed = |url: &str| allowed_host(&url::Url::parse(url).unwrap().host().unwrap());
        for refused in [
            "http://127.0.0.1/",
            "http://127.1/",
            "http://2130706433/",
            "http://[::ffff:7f00:1]/",
            "http://localhost:9117/",
            "http://LOCALHOST./",
            "http://api.localhost/",
        ] {
            assert!(!allowed(refused), "{refused}");
        }
        assert!(allowed("https://indexer.example/dl/1"));
        assert!(allowed("http://93.184.216.34/"));
    }

    /// A name that resolves only to loopback fails the request with
    /// [`PrivateAddress`] in its source chain, which callers report.
    #[tokio::test]
    async fn names_resolving_to_private_addresses_are_refused() {
        let client = crate::http_client()
            .no_proxy()
            .dns_resolver(PublicOnly)
            .build()
            .unwrap();
        // Straight to the client, past the name check: the resolver refuses.
        let error = client.get("http://localhost:9/").send().await.unwrap_err();
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&error);
        let mut found = false;
        while let Some(error) = source {
            found |= error.is::<PrivateAddress>();
            source = error.source();
        }
        assert!(found, "{error:?}");
    }
}
