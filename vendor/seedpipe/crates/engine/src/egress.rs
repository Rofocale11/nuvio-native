//! Egress control (the `proxy` feature): with [`EngineConfig::egress`] set,
//! every peer, tracker and DHT socket leaves through that interface, address
//! or SOCKS5 proxy, or not at all. LSD and port mapping, which talk to the
//! LAN, are off; so is everything a SOCKS5 proxy cannot carry here (inbound
//! peers, uTP, UDP trackers, the DHT).

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
};

use seedpipe_discovery::TrackerEgress;
use seedpipe_wire::{BindDevice, Egress, EgressTransport, Transport};

use crate::EngineConfig;

/// Fit the listen address to `egress`: none behind a proxy (peers would reach
/// us outside it), the bound address when bound to one.
pub(crate) fn prepare(cfg: &mut EngineConfig) {
    match &cfg.egress {
        Some(Egress::Socks5(_)) => cfg.listen = None,
        Some(Egress::Address(ip)) => {
            cfg.listen = cfg.listen.map(|addr| SocketAddr::new(*ip, addr.port()));
        }
        Some(Egress::Interface(_)) | None => {}
    }
}

/// The interface the listener binds to; an error when it is missing (the
/// engine then does not listen).
pub(crate) fn listen_device(egress: &Egress) -> std::io::Result<Option<BindDevice>> {
    egress.device()
}

pub(crate) fn tcp(egress: &Egress) -> Arc<dyn Transport> {
    Arc::new(EgressTransport(egress.clone()))
}

/// Where the DHT may bind, and through which interface; `None`: no DHT.
pub(crate) fn dht(egress: &Egress) -> Option<(Vec<SocketAddr>, Option<BindDevice>)> {
    let any = || {
        vec![
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        ]
    };
    match egress {
        Egress::Socks5(_) => None,
        Egress::Address(ip) => Some((vec![SocketAddr::new(*ip, 0)], None)),
        Egress::Interface(_) => match egress.device() {
            Ok(device) => Some((any(), device)),
            Err(error) => {
                tracing::warn!(%error, "no DHT: the bound interface is missing");
                None
            }
        },
    }
}

/// How trackers announce: HTTP(S) as `egress` says, UDP through the bound
/// interface, never behind a proxy. The UDP tracker client binds the wildcard
/// address, so with a bound address it goes through that address's interface
/// only when nothing else could be the source: the address is the interface's
/// only routable one. Otherwise (an alias, an address of the other family,
/// Windows) UDP trackers are not asked.
pub(crate) fn trackers(egress: &Egress) -> TrackerEgress {
    let udp_device = match egress {
        Egress::Socks5(_) => None,
        Egress::Interface(_) => egress.device().ok().flatten(),
        Egress::Address(ip) => {
            sole_holder(*ip).and_then(|name| Egress::Interface(name).device().ok().flatten())
        }
    };
    TrackerEgress {
        egress: egress.clone(),
        udp_device,
    }
}

/// The name of the interface holding `ip` as its only routable address.
fn sole_holder(ip: IpAddr) -> Option<String> {
    use network_interface::NetworkInterfaceConfig;
    network_interface::NetworkInterface::show()
        .ok()?
        .into_iter()
        .find(|nic| nic.addr.iter().any(|addr| addr.ip() == ip))
        .filter(|nic| only_routable(ip, nic.addr.iter().map(|addr| addr.ip())))
        .map(|nic| nic.name)
}

/// `ip` is the only address in `addrs` that is not link-local (a link-local
/// source cannot reach a tracker off the link).
fn only_routable(ip: IpAddr, addrs: impl IntoIterator<Item = IpAddr>) -> bool {
    let link_local = |addr: &IpAddr| match addr {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => v6.segments()[0] & 0xffc0 == 0xfe80,
    };
    addrs
        .into_iter()
        .filter(|addr| !link_local(addr))
        .all(|addr| addr == ip)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn listen_follows_the_egress() {
        let proxy =
            Egress::Socks5(seedpipe_wire::Socks5Proxy::parse("socks5://127.0.0.1").unwrap());
        let mut cfg = EngineConfig {
            egress: Some(proxy.clone()),
            ..EngineConfig::default()
        };
        prepare(&mut cfg);
        assert_eq!(cfg.listen, None, "no inbound peers behind a proxy");
        assert!(dht(&proxy).is_none());
        assert!(trackers(&proxy).udp_device.is_none());

        let bound = Egress::Address([127, 0, 0, 1].into());
        let mut cfg = EngineConfig {
            egress: Some(bound.clone()),
            listen: Some(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 6881))),
            ..EngineConfig::default()
        };
        prepare(&mut cfg);
        assert_eq!(cfg.listen, Some(SocketAddr::from(([127, 0, 0, 1], 6881))));
        assert_eq!(
            dht(&bound).unwrap().0,
            [SocketAddr::from(([127, 0, 0, 1], 0))]
        );

        let missing = Egress::Interface("seedpipe-none0".into());
        assert!(listen_device(&missing).is_err());
        assert!(dht(&missing).is_none());
        assert!(trackers(&missing).udp_device.is_none());
    }

    /// UDP trackers go through a bound address's interface only when no other
    /// address there could be the source.
    #[test]
    fn udp_trackers_need_the_sole_routable_address() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let bound = ip("192.168.1.10");
        assert!(only_routable(bound, [bound]));
        assert!(only_routable(
            bound,
            [bound, ip("fe80::1"), ip("169.254.0.7")]
        ));
        assert!(
            !only_routable(bound, [bound, ip("2001:db8::10")]),
            "other family"
        );
        assert!(
            !only_routable(bound, [ip("192.168.1.9"), bound]),
            "an alias"
        );
        let v6 = ip("2001:db8::10");
        assert!(only_routable(v6, [ip("fe80::1"), v6]));
        assert!(!only_routable(v6, [v6, ip("fd00::10")]));
        assert!(
            sole_holder(ip("192.0.2.123")).is_none(),
            "no interface holds it"
        );
    }

    /// Whether a GET through the engine's HTTP client for `egress` reaches a
    /// local server that never answers. When the request fails first, a
    /// connection made before it would be waiting to be accepted by then.
    async fn fetch_reaches_server(egress: Option<Egress>) -> bool {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/a.torrent", server.local_addr().unwrap());
        let cfg = EngineConfig {
            egress,
            ..EngineConfig::default()
        };
        let Ok(client) = crate::user_http_client(&cfg) else {
            return false;
        };
        let get = client
            .get(url)
            .timeout(std::time::Duration::from_secs(5))
            .send();
        tokio::select! {
            accepted = server.accept() => accepted.is_ok(),
            sent = get => {
                assert!(sent.is_err(), "the server never answers");
                futures::FutureExt::now_or_never(server.accept()).is_some()
            }
        }
    }

    /// HTTP fetches (`.torrent` links) leave as the egress says or not at all:
    /// an unreachable proxy, an address of the other family or a missing
    /// interface means no connection, never a direct one.
    #[tokio::test]
    async fn http_fetches_follow_the_egress() {
        assert!(fetch_reaches_server(None).await, "direct without an egress");
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!("socks5://{}", closed.local_addr().unwrap());
        drop(closed);
        let proxy = Egress::Socks5(seedpipe_wire::Socks5Proxy::parse(&proxy).unwrap());
        assert!(
            !fetch_reaches_server(Some(proxy)).await,
            "unreachable proxy"
        );
        let v4 = Egress::Address(Ipv4Addr::LOCALHOST.into());
        assert!(
            fetch_reaches_server(Some(v4)).await,
            "from the bound address"
        );
        let v6 = Egress::Address(Ipv6Addr::LOCALHOST.into());
        assert!(!fetch_reaches_server(Some(v6)).await, "an IPv6 source");
        let missing = Egress::Interface("seedpipe-none0".into());
        assert!(
            !fetch_reaches_server(Some(missing)).await,
            "missing interface"
        );
        let nul = EngineConfig {
            egress: Some(Egress::Interface("tun\0".into())),
            ..EngineConfig::default()
        };
        assert!(crate::user_http_client(&nul).is_err(), "a NUL in the name");
    }
}
