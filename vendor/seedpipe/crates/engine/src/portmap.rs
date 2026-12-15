//! NAT-PMP (RFC 6886) and PCP (RFC 6887) port mapping with the default IPv4
//! gateway: one small UDP exchange per protocol and lease, so peers outside the
//! NAT can reach the listener. PCP is asked first; a gateway that answers in
//! NAT-PMP's format (it does not speak PCP) is asked again in NAT-PMP.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use tokio::{net::UdpSocket, sync::watch, time};
use tokio_util::sync::CancellationToken;

/// The port gateways answer NAT-PMP and PCP on.
const SERVER_PORT: u16 = 5351;
/// The lease asked for, renewed at half time.
const LIFETIME: u32 = 7200;
/// The first wait for an answer, doubled for each of [`TRIES`] (RFC 6886 §3.1
/// starts at 250 ms; we stop after about 4 s instead of 64).
const FIRST_WAIT: Duration = Duration::from_millis(250);
const TRIES: u32 = 4;
/// How long after an unanswered or refused request to ask again, unless the
/// network changes first.
const RETRY_AFTER: Duration = Duration::from_secs(30 * 60);

const PCP_VERSION: u8 = 2;
const PCP_MAP: u8 = 1;
const NATPMP_VERSION: u8 = 0;
/// A PCP result asking for another protocol version.
const PCP_UNSUPP_VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Proto {
    Tcp,
    Udp,
}

impl Proto {
    fn iana(self) -> u8 {
        match self {
            Self::Tcp => 6,
            Self::Udp => 17,
        }
    }

    fn natpmp_op(self) -> u8 {
        match self {
            Self::Udp => 1,
            Self::Tcp => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dialect {
    Pcp,
    NatPmp,
}

/// A granted mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mapping {
    pub(crate) dialect: Dialect,
    pub(crate) external_port: u16,
    pub(crate) lifetime: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Mapped(Mapping),
    /// The gateway does not speak PCP: ask in NAT-PMP.
    TryNatPmp,
    Refused(u16),
}

fn pcp_request(
    proto: Proto,
    port: u16,
    lifetime: u32,
    client: Ipv4Addr,
    nonce: &[u8; 12],
) -> [u8; 60] {
    let mut out = [0; 60];
    out[0] = PCP_VERSION;
    out[1] = PCP_MAP;
    out[4..8].copy_from_slice(&lifetime.to_be_bytes());
    out[8..24].copy_from_slice(&client.to_ipv6_mapped().octets());
    out[24..36].copy_from_slice(nonce);
    out[36] = proto.iana();
    out[40..42].copy_from_slice(&port.to_be_bytes());
    out[42..44].copy_from_slice(&port.to_be_bytes());
    // Suggested external address: unspecified (the IPv4-mapped any address).
    out[44..60].copy_from_slice(&Ipv4Addr::UNSPECIFIED.to_ipv6_mapped().octets());
    out
}

/// A deletion (`lifetime` 0) suggests external port 0, as RFC 6886 §3.4 requires.
fn natpmp_request(proto: Proto, port: u16, lifetime: u32) -> [u8; 12] {
    let external = if lifetime == 0 { 0 } else { port };
    let mut out = [0; 12];
    out[0] = NATPMP_VERSION;
    out[1] = proto.natpmp_op();
    out[4..6].copy_from_slice(&port.to_be_bytes());
    out[6..8].copy_from_slice(&external.to_be_bytes());
    out[8..12].copy_from_slice(&lifetime.to_be_bytes());
    out
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// The answer to `pcp_request(proto, port, ..)`, or `None` for a datagram that
/// is not one (another request's, or malformed).
fn pcp_answer(b: &[u8], proto: Proto, port: u16, nonce: &[u8; 12]) -> Option<Answer> {
    // A NAT-PMP gateway answers any version with its own header and
    // "unsupported version" (RFC 6887 §9).
    if b.len() >= 4 && b[0] == NATPMP_VERSION && b[1] & 0x80 != 0 {
        return Some(Answer::TryNatPmp);
    }
    if b.len() < 60 || b[0] != PCP_VERSION || b[1] != 0x80 | PCP_MAP {
        return None;
    }
    if b[24..36] != nonce[..] || b[36] != proto.iana() || u16_at(b, 40) != port {
        return None;
    }
    Some(match b[3] {
        0 => Answer::Mapped(Mapping {
            dialect: Dialect::Pcp,
            external_port: u16_at(b, 42),
            lifetime: u32_at(b, 4),
        }),
        PCP_UNSUPP_VERSION => Answer::TryNatPmp,
        code => Answer::Refused(code.into()),
    })
}

fn natpmp_answer(b: &[u8], proto: Proto, port: u16) -> Option<Answer> {
    if b.len() < 16 || b[0] != NATPMP_VERSION || b[1] != 0x80 | proto.natpmp_op() {
        return None;
    }
    if u16_at(b, 8) != port {
        return None;
    }
    Some(match u16_at(b, 2) {
        0 => Answer::Mapped(Mapping {
            dialect: Dialect::NatPmp,
            external_port: u16_at(b, 10),
            lifetime: u32_at(b, 12),
        }),
        code => Answer::Refused(code),
    })
}

/// Send `request` until an answer `parse` accepts arrives, waiting twice as
/// long each time; `None` after [`TRIES`] without one.
async fn exchange(
    socket: &UdpSocket,
    request: &[u8],
    parse: impl Fn(&[u8]) -> Option<Answer>,
) -> io::Result<Option<Answer>> {
    let mut wait = FIRST_WAIT;
    let mut buf = [0; 128];
    for _ in 0..TRIES {
        socket.send(request).await?;
        let deadline = time::Instant::now() + wait;
        loop {
            match time::timeout_at(deadline, socket.recv(&mut buf)).await {
                Err(_) => break,
                // Nothing listens on the gateway's port (ICMP unreachable): retrying
                // will not help until the network changes.
                Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionRefused => {
                    return Ok(None);
                }
                Ok(Err(error)) => return Err(error),
                Ok(Ok(n)) => {
                    if let Some(answer) = parse(&buf[..n]) {
                        return Ok(Some(answer));
                    }
                }
            }
        }
        wait *= 2;
    }
    Ok(None)
}

/// One gateway's mappings: the dialect it answered in sticks, and PCP's
/// nonce stays the same for renewals and deletion, as RFC 6887 §11.2 asks.
pub(crate) struct Client {
    socket: UdpSocket,
    client: Ipv4Addr,
    nonce: [u8; 12],
    dialect: Option<Dialect>,
}

impl Client {
    pub(crate) async fn connect(gateway: SocketAddr, nonce: [u8; 12]) -> io::Result<Self> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
        socket.connect(gateway).await?;
        let client = match socket.local_addr()?.ip() {
            IpAddr::V4(ip) => ip,
            IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
        };
        Ok(Self {
            socket,
            client,
            nonce,
            dialect: None,
        })
    }

    /// Map `port` for `proto` for `lifetime` seconds (0 deletes the mapping).
    /// `Ok(None)`: the gateway did not answer.
    pub(crate) async fn map(
        &mut self,
        proto: Proto,
        port: u16,
        lifetime: u32,
    ) -> io::Result<Option<Result<Mapping, u16>>> {
        if self.dialect != Some(Dialect::NatPmp) {
            let request = pcp_request(proto, port, lifetime, self.client, &self.nonce);
            let nonce = self.nonce;
            let answer = exchange(&self.socket, &request, |b| {
                pcp_answer(b, proto, port, &nonce)
            })
            .await?;
            match answer {
                None => return Ok(None),
                Some(Answer::Mapped(mapping)) => {
                    self.dialect = Some(Dialect::Pcp);
                    return Ok(Some(Ok(mapping)));
                }
                Some(Answer::Refused(code)) => {
                    self.dialect = Some(Dialect::Pcp);
                    return Ok(Some(Err(code)));
                }
                Some(Answer::TryNatPmp) => self.dialect = Some(Dialect::NatPmp),
            }
        }
        let request = natpmp_request(proto, port, lifetime);
        Ok(
            match exchange(&self.socket, &request, |b| natpmp_answer(b, proto, port)).await? {
                Some(Answer::Mapped(mapping)) => Some(Ok(mapping)),
                Some(Answer::Refused(code)) => Some(Err(code)),
                Some(Answer::TryNatPmp) | None => None,
            },
        )
    }
}

/// The default IPv4 gateway. Linux and Android name it in `/proc/net/route`;
/// elsewhere (and on Android versions that hide that file from apps) it is
/// taken to be the first address of the subnet holding the address we route
/// out from, where home routers sit.
pub(crate) async fn gateway() -> Option<Ipv4Addr> {
    if let Some(gateway) = std::fs::read_to_string("/proc/net/route")
        .ok()
        .and_then(|table| proc_route_gateway(&table))
    {
        return Some(gateway);
    }
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?;
    // A UDP connect selects a route and local address without sending a datagram.
    socket.connect((Ipv4Addr::new(1, 1, 1, 1), 53)).await.ok()?;
    let IpAddr::V4(local) = socket.local_addr().ok()?.ip() else {
        return None;
    };
    let interfaces = {
        use network_interface::NetworkInterfaceConfig;
        network_interface::NetworkInterface::show().ok()?
    };
    let mask = interfaces
        .iter()
        .flat_map(|nic| &nic.addr)
        .find_map(|addr| match (addr.ip(), addr.netmask()) {
            (IpAddr::V4(ip), Some(IpAddr::V4(mask))) if ip == local => Some(mask),
            _ => None,
        })?;
    first_host(local, mask)
}

fn first_host(local: Ipv4Addr, mask: Ipv4Addr) -> Option<Ipv4Addr> {
    // A /31 or /32 has no router address to guess.
    (mask.to_bits().count_ones() <= 30 && local.is_private())
        .then(|| Ipv4Addr::from_bits((local.to_bits() & mask.to_bits()) + 1))
}

/// The gateway of the default route in a `/proc/net/route` table, whose hex
/// fields are the network-order address read as a native integer.
fn proc_route_gateway(table: &str) -> Option<Ipv4Addr> {
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (destination, gateway, mask) = (fields.get(1)?, fields.get(2)?, fields.get(7)?);
        if *destination != "00000000" || *mask != "00000000" {
            return None;
        }
        let gateway = u32::from_str_radix(gateway, 16).ok()?;
        let gateway = Ipv4Addr::from(gateway.to_ne_bytes());
        (!gateway.is_unspecified()).then_some(gateway)
    })
}

/// Keep `port` mapped for TCP and uTP while the engine runs: ask again at half
/// the lease, on a network change, and [`RETRY_AFTER`] a gateway that did not
/// answer. The mappings are deleted on shutdown, best effort.
pub(crate) async fn run(
    port: u16,
    nonce: [u8; 12],
    mut changes: watch::Receiver<()>,
    cancel: CancellationToken,
) {
    let mut client: Option<Client> = None;
    loop {
        let wait = match renew(&mut client, port, nonce).await {
            Some(lifetime) => Duration::from_secs(u64::from(lifetime.max(120) / 2)),
            None => RETRY_AFTER,
        };
        tokio::select! {
            () = cancel.cancelled() => break,
            changed = changes.changed() => {
                if changed.is_err() {
                    break;
                }
                // Another network may have another gateway.
                client = None;
            }
            () = time::sleep(wait) => {}
        }
    }
    if let Some(mut client) = client {
        let _ = time::timeout(Duration::from_secs(2), async {
            for proto in [Proto::Tcp, Proto::Udp] {
                let _ = client.map(proto, port, 0).await;
            }
        })
        .await;
    }
}

/// Map both protocols; the shortest lease granted, or `None` when the gateway
/// granted nothing.
async fn renew(client: &mut Option<Client>, port: u16, nonce: [u8; 12]) -> Option<u32> {
    if client.is_none() {
        let gateway = gateway().await?;
        match Client::connect((gateway, SERVER_PORT).into(), nonce).await {
            Ok(connected) => *client = Some(connected),
            Err(error) => {
                tracing::debug!(%gateway, %error, "NAT-PMP/PCP socket failed");
                return None;
            }
        }
    }
    let gateway = client.as_ref()?.socket.peer_addr().ok();
    let mut lease: Option<u32> = None;
    for proto in [Proto::Tcp, Proto::Udp] {
        let answer = client.as_mut()?.map(proto, port, LIFETIME).await;
        match answer {
            Ok(Some(Ok(mapping))) => {
                if mapping.external_port != port {
                    tracing::info!(
                        ?gateway,
                        ?proto,
                        port,
                        external = mapping.external_port,
                        "the gateway mapped another external port; peers learn only the listening port"
                    );
                } else {
                    tracing::debug!(?gateway, ?proto, port, dialect = ?mapping.dialect, lifetime = mapping.lifetime, "port mapped");
                }
                lease = Some(lease.map_or(mapping.lifetime, |l| l.min(mapping.lifetime)));
            }
            Ok(Some(Err(code))) => {
                tracing::debug!(
                    ?gateway,
                    ?proto,
                    port,
                    code,
                    "gateway refused the port mapping"
                )
            }
            Ok(None) => {
                tracing::debug!(?gateway, "no NAT-PMP/PCP answer from the gateway");
                break;
            }
            Err(error) => {
                tracing::debug!(?gateway, %error, "NAT-PMP/PCP request failed");
                *client = None;
                break;
            }
        }
    }
    lease
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const NONCE: [u8; 12] = *b"seedpipe-pcp";

    #[test]
    fn requests_follow_the_rfcs() {
        let pcp = pcp_request(
            Proto::Udp,
            6881,
            7200,
            Ipv4Addr::new(192, 168, 1, 20),
            &NONCE,
        );
        assert_eq!(&pcp[..4], &[2, 1, 0, 0]);
        assert_eq!(u32_at(&pcp, 4), 7200);
        assert_eq!(
            &pcp[8..24],
            &Ipv4Addr::new(192, 168, 1, 20).to_ipv6_mapped().octets()
        );
        assert_eq!(&pcp[24..36], &NONCE);
        assert_eq!(pcp[36], 17);
        assert_eq!((u16_at(&pcp, 40), u16_at(&pcp, 42)), (6881, 6881));
        let natpmp = natpmp_request(Proto::Tcp, 6881, 7200);
        assert_eq!(
            natpmp,
            [0, 2, 0, 0, 0x1a, 0xe1, 0x1a, 0xe1, 0, 0, 0x1c, 0x20]
        );
        let delete = natpmp_request(Proto::Tcp, 6881, 0);
        assert_eq!(delete, [0, 2, 0, 0, 0x1a, 0xe1, 0, 0, 0, 0, 0, 0]);
    }

    fn pcp_response(result: u8, port: u16, nonce: &[u8; 12]) -> [u8; 60] {
        let mut b = [0; 60];
        b[0] = 2;
        b[1] = 0x81;
        b[3] = result;
        b[4..8].copy_from_slice(&3600u32.to_be_bytes());
        b[24..36].copy_from_slice(nonce);
        b[36] = 6;
        b[40..42].copy_from_slice(&port.to_be_bytes());
        b[42..44].copy_from_slice(&40000u16.to_be_bytes());
        b
    }

    #[test]
    fn pcp_answers_are_matched_to_their_request() {
        let ok = pcp_response(0, 6881, &NONCE);
        assert_eq!(
            pcp_answer(&ok, Proto::Tcp, 6881, &NONCE),
            Some(Answer::Mapped(Mapping {
                dialect: Dialect::Pcp,
                external_port: 40000,
                lifetime: 3600
            }))
        );
        assert_eq!(
            pcp_answer(&ok, Proto::Udp, 6881, &NONCE),
            None,
            "other protocol"
        );
        assert_eq!(
            pcp_answer(&ok, Proto::Tcp, 6882, &NONCE),
            None,
            "other port"
        );
        let other = pcp_response(0, 6881, b"another-nonc");
        assert_eq!(
            pcp_answer(&other, Proto::Tcp, 6881, &NONCE),
            None,
            "other nonce"
        );
        let refused = pcp_response(8, 6881, &NONCE);
        assert_eq!(
            pcp_answer(&refused, Proto::Tcp, 6881, &NONCE),
            Some(Answer::Refused(8))
        );
        let old = pcp_response(PCP_UNSUPP_VERSION, 6881, &NONCE);
        assert_eq!(
            pcp_answer(&old, Proto::Tcp, 6881, &NONCE),
            Some(Answer::TryNatPmp)
        );
        let natpmp = [0, 0x81, 0, 1, 0, 0, 0, 0];
        assert_eq!(
            pcp_answer(&natpmp, Proto::Tcp, 6881, &NONCE),
            Some(Answer::TryNatPmp)
        );
    }

    #[cfg(target_endian = "little")]
    #[test]
    fn the_default_route_is_read_from_proc() {
        let table = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
            wlan0\t0001A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n\
            wlan0\t00000000\t0101A8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0\n";
        assert_eq!(
            proc_route_gateway(table),
            Some(Ipv4Addr::new(192, 168, 1, 1))
        );
        assert_eq!(proc_route_gateway("Iface\tDestination\n"), None);
    }

    #[test]
    fn the_guessed_gateway_is_the_subnets_first_host() {
        let mask = Ipv4Addr::new(255, 255, 255, 0);
        assert_eq!(
            first_host(Ipv4Addr::new(192, 168, 7, 42), mask),
            Some(Ipv4Addr::new(192, 168, 7, 1))
        );
        assert_eq!(
            first_host(Ipv4Addr::new(100, 64, 7, 42), mask),
            None,
            "not a home LAN"
        );
        assert_eq!(
            first_host(
                Ipv4Addr::new(10, 0, 0, 9),
                Ipv4Addr::new(255, 255, 255, 255)
            ),
            None
        );
    }

    /// A NAT-PMP-only gateway: PCP gets "unsupported version", then the
    /// NAT-PMP request maps both protocols, and a lease of 0 deletes.
    #[tokio::test]
    async fn falls_back_to_natpmp_and_keeps_the_dialect() {
        let gateway = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = gateway.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            let mut buf = [0; 128];
            while seen.len() < 4 {
                let (n, from) = gateway.recv_from(&mut buf).await.unwrap();
                let request = buf[..n].to_vec();
                let reply: Vec<u8> = if request[0] == 2 {
                    vec![0, 0x80 | request[1], 0, 1, 0, 0, 0, 0]
                } else {
                    let mut r = vec![0, 0x80 | request[1], 0, 0, 0, 0, 0, 1];
                    r.extend_from_slice(&request[4..6]);
                    r.extend_from_slice(&request[6..8]);
                    r.extend_from_slice(&request[8..12]);
                    r
                };
                gateway.send_to(&reply, from).await.unwrap();
                seen.push(request);
            }
            seen
        });
        let mut client = Client::connect(addr, NONCE).await.unwrap();
        let tcp = client.map(Proto::Tcp, 6881, LIFETIME).await.unwrap();
        assert_eq!(
            tcp,
            Some(Ok(Mapping {
                dialect: Dialect::NatPmp,
                external_port: 6881,
                lifetime: LIFETIME
            }))
        );
        let udp = client.map(Proto::Udp, 6881, LIFETIME).await.unwrap();
        assert!(matches!(udp, Some(Ok(m)) if m.dialect == Dialect::NatPmp));
        let deleted = client.map(Proto::Tcp, 6881, 0).await.unwrap();
        assert!(matches!(deleted, Some(Ok(m)) if m.lifetime == 0));
        let seen = server.await.unwrap();
        let versions: Vec<u8> = seen.iter().map(|r| r[0]).collect();
        assert_eq!(versions, [2, 0, 0, 0], "PCP once, then NAT-PMP only");
        assert_eq!(seen[2][1], 1, "UDP mapping op");
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_gateway_gives_up_after_the_retries() {
        let gateway = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut client = Client::connect(gateway.local_addr().unwrap(), NONCE)
            .await
            .unwrap();
        let start = time::Instant::now();
        assert_eq!(client.map(Proto::Tcp, 6881, LIFETIME).await.unwrap(), None);
        assert_eq!(
            start.elapsed(),
            Duration::from_millis(250 + 500 + 1000 + 2000)
        );
    }
}
