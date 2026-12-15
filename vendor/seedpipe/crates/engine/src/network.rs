//! Route and peer-loss signals for reconnecting discovery and port mapping.

use std::{
    collections::{BTreeSet, HashMap},
    net::{IpAddr, SocketAddr},
    sync::{Weak, atomic::Ordering},
    time::Duration,
};

use seedpipe_wire::Id20;
use tokio::{net::UdpSocket, time};
use tokio_util::sync::CancellationToken;

use crate::{Engine, EngineInner};

const ROUTE_CHECK: Duration = Duration::from_secs(5);
/// How often the interface addresses are read (one `getifaddrs` or
/// `GetAdaptersAddresses`).
const ADDRESS_CHECK: Duration = Duration::from_secs(30);
const DHT_SETTLE: Duration = Duration::from_millis(500);
const DHT_MAX_SETTLE: Duration = Duration::from_secs(2);
const DHT_RECHECK: Duration = Duration::from_millis(125);

type Routes = (Option<IpAddr>, Option<IpAddr>);

struct DhtDeadline {
    stable_at: time::Instant,
    limit: time::Instant,
}

#[derive(Default)]
struct DhtSettle {
    routes: Option<Routes>,
    pending: Option<DhtDeadline>,
}

impl DhtSettle {
    fn next_probe(&self, now: time::Instant) -> Option<time::Instant> {
        self.pending.as_ref().map(|pending| {
            (now + DHT_RECHECK)
                .min(pending.stable_at)
                .min(pending.limit)
        })
    }

    fn observe(&mut self, routes: Routes, bulk_loss: bool, now: time::Instant) -> bool {
        let changed = self.routes.replace(routes).is_some_and(|old| old != routes);
        if routes == (None, None) {
            self.pending = None;
            return false;
        }
        if changed || bulk_loss {
            self.pending = Some(DhtDeadline {
                stable_at: now + DHT_SETTLE,
                limit: self
                    .pending
                    .as_ref()
                    .map_or(now + DHT_MAX_SETTLE, |pending| pending.limit),
            });
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| now >= pending.stable_at || now >= pending.limit)
        {
            self.pending = None;
            return true;
        }
        false
    }
}

/// The addresses of this host's interfaces that peers could reach.
type Addresses = BTreeSet<IpAddr>;

/// The interface addresses other hosts could reach us at: not loopback,
/// link-local, multicast or unspecified. `None` when they cannot be read.
fn local_addresses() -> Option<Addresses> {
    use network_interface::{NetworkInterface, NetworkInterfaceConfig};
    let interfaces = NetworkInterface::show()
        .inspect_err(|error| tracing::debug!(%error, "cannot list interface addresses"))
        .ok()?;
    Some(reachable(
        interfaces
            .iter()
            .flat_map(|i| i.addr.iter().map(|a| a.ip())),
    ))
}

fn reachable(ips: impl IntoIterator<Item = IpAddr>) -> Addresses {
    ips.into_iter()
        .filter(|ip| {
            !(ip.is_unspecified() || ip.is_multicast() || seedpipe_discovery::is_local(*ip))
        })
        .collect()
}

/// The address set last seen. A change is reported from the second reading on;
/// an unreadable set is no change.
#[derive(Default)]
struct AddressWatch(Option<Addresses>);

impl AddressWatch {
    fn observe(&mut self, now: Option<Addresses>) -> bool {
        let Some(now) = now else { return false };
        self.0.replace(now.clone()).is_some_and(|old| old != now)
    }
}

pub(crate) async fn monitor(engine: Weak<EngineInner>, cancel: CancellationToken) {
    let mut interval = time::interval(ROUTE_CHECK);
    interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut address_check = time::interval(ADDRESS_CHECK);
    address_check.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut addresses = AddressWatch::default();
    let mut previous = None;
    let mut peer_counts = HashMap::<Id20, (usize, usize)>::new();
    let mut dht = DhtSettle::default();
    loop {
        let next_probe = dht.next_probe(time::Instant::now());
        let regular_poll = tokio::select! {
            () = cancel.cancelled() => return,
            _ = address_check.tick() => {
                // An address came or went without moving the default route (a
                // second interface, a VPN, a renumbered prefix): peers stay, but the
                // swarm should hear the new address.
                // Listing interfaces is a blocking system call (GetAdaptersAddresses
                // can take a while on Windows): keep it off the runtime's workers.
                let now = tokio::task::spawn_blocking(local_addresses).await.ok().flatten();
                if addresses.observe(now) {
                    let Some(inner) = engine.upgrade() else { return };
                    tracing::debug!("local addresses changed");
                    Engine { inner }.reannounce();
                }
                continue;
            }
            _ = interval.tick() => true,
            () = async {
                match next_probe {
                    Some(at) => time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => false,
        };
        let routes = public_routes(tokio::join!(
            route(SocketAddr::from(([1, 1, 1, 1], 53))),
            route(SocketAddr::from((
                [0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111],
                53
            ))),
        ));
        let Some(inner) = engine.upgrade() else {
            return;
        };
        let engine = Engine { inner };
        // The extra samples only settle DHT. Keep peer redial and UPnP on
        // the regular monitor cadence and notify them as soon as it sees a change.
        let bulk_loss = if regular_poll {
            let route_changed = previous.replace(routes).is_some_and(|old| old != routes);
            let bulk_loss = sample_peer_loss(&engine, &mut peer_counts);
            if route_changed || bulk_loss {
                tracing::debug!(route_changed, bulk_loss, "network changed");
                // Going offline has nobody to tell; coming back does.
                if route_changed && routes != (None, None) {
                    engine.reannounce();
                }
                engine.notify_peers_network_changed();
                peer_counts.clear();
            }
            bulk_loss
        } else {
            false
        };
        if engine.config().dht && dht.observe(routes, bulk_loss, time::Instant::now()) {
            engine.rebootstrap_dht();
        }
    }
}

fn sample_peer_loss(engine: &Engine, peer_counts: &mut HashMap<Id20, (usize, usize)>) -> bool {
    let mut bulk_loss = false;
    let mut current = HashMap::new();
    for torrent in engine.list() {
        let counters = torrent.counters();
        if counters.readers.load(Ordering::Relaxed)
            <= counters.readers_paused.load(Ordering::Relaxed)
        {
            continue;
        }
        let peers = counters.peers.load(Ordering::Relaxed);
        let hash = torrent.info_hash();
        let (last, older) = peer_counts.get(&hash).copied().unwrap_or((peers, peers));
        let before = last.max(older);
        // Single-peer flaps use the connector's ordinary redial backoff.
        bulk_loss |= before >= 5 && peers <= before / 5;
        current.insert(hash, (peers, last));
    }
    *peer_counts = current;
    bulk_loss
}

/// The sampled routes to public hosts, with a link-local IPv6 source taken as no
/// route: it reaches no public host, and macOS picks one now and then while a
/// network without IPv6 comes up, which must not cost us the IPv4 peers.
fn public_routes((v4, v6): Routes) -> Routes {
    (
        v4,
        v6.filter(|ip| !matches!(ip, IpAddr::V6(ip) if ip.is_unicast_link_local())),
    )
}

pub(crate) async fn route(target: SocketAddr) -> Option<IpAddr> {
    let bind = if target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind).await.ok()?;
    // A UDP connect selects a route and local address without sending a datagram.
    socket.connect(target).await.ok()?;
    let address = socket.local_addr().ok()?.ip();
    (!address.is_unspecified()).then_some(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dht_waits_for_a_route_to_stabilize_and_restarts_once() {
        let now = time::Instant::now();
        let ms = |n| now + Duration::from_millis(n);
        let ipv4 = (Some([192, 0, 2, 1].into()), None);
        let dual = (ipv4.0, Some(std::net::Ipv6Addr::LOCALHOST.into()));
        let offline = (None, None);
        let mut dht = DhtSettle::default();

        assert!(!dht.observe(dual, false, ms(0)));
        assert!(!dht.observe(offline, true, ms(5000)));
        assert_eq!(dht.next_probe(ms(5000)), None);
        assert!(!dht.observe(ipv4, false, ms(10000)));
        assert_eq!(dht.next_probe(ms(10000)), Some(ms(10125)));
        assert!(!dht.observe(dual, false, ms(10250)));
        assert!(!dht.observe(dual, false, ms(10749)));
        assert!(dht.observe(dual, false, ms(10750)));
        assert_eq!(dht.next_probe(ms(10750)), None);
        assert!(!dht.observe(dual, false, ms(15000)));
    }

    #[test]
    fn an_address_set_change_is_seen_from_the_second_reading() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap_or_else(|_| panic!("{s}"));
        let lan = reachable(
            [
                "127.0.0.1",
                "::1",
                "169.254.3.4",
                "fe80::1",
                "0.0.0.0",
                "192.168.1.20",
                "2001:db8::20",
            ]
            .map(ip),
        );
        assert_eq!(
            lan,
            Addresses::from([ip("192.168.1.20"), ip("2001:db8::20")])
        );
        let mut watch = AddressWatch::default();
        assert!(
            !watch.observe(Some(lan.clone())),
            "the first reading is no change"
        );
        assert!(!watch.observe(Some(lan.clone())));
        assert!(!watch.observe(None), "unreadable is no change");
        let mut vpn = lan.clone();
        vpn.insert(ip("10.8.0.2"));
        assert!(watch.observe(Some(vpn)));
        assert!(watch.observe(Some(lan)), "and back");
    }

    #[test]
    fn a_link_local_ipv6_source_is_no_route() {
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap_or_else(|_| panic!("{s}")));
        let (lan, global) = (ip("192.168.1.20"), ip("2001:db8::20"));
        assert_eq!(
            public_routes((lan, ip("fe80::1"))),
            public_routes((lan, None)),
            "its coming and going is no change"
        );
        assert_eq!(public_routes((None, ip("fe80::1"))), (None, None));
        // Real changes still show.
        assert_eq!(public_routes((lan, global)), (lan, global));
        assert_eq!(public_routes((None, global)), (None, global));
    }

    #[test]
    fn continuous_flaps_do_not_delay_dht_forever_while_a_route_exists() {
        let now = time::Instant::now();
        let ms = |n| now + Duration::from_millis(n);
        let ipv4 = (Some([192, 0, 2, 1].into()), None);
        let dual = (ipv4.0, Some(std::net::Ipv6Addr::LOCALHOST.into()));
        let mut dht = DhtSettle::default();

        assert!(!dht.observe(ipv4, true, now));
        for step in 1..8 {
            let routes = if step % 2 == 0 { ipv4 } else { dual };
            assert!(!dht.observe(routes, false, ms(step * 250)));
        }
        assert!(dht.observe(ipv4, false, ms(2000)));
        assert_eq!(dht.next_probe(ms(2000)), None);
    }
}
