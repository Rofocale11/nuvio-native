//! Peer sockets: the dual-stack listener and binding helpers.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use librqbit_dualstack_sockets::{
    BindDevice, BindOpts, Error as SocketError, TcpListener, UdpSocket,
};
use tokio::net::TcpStream;

/// The `io::Error` inside `error`, so callers can match its kind (a port in use).
pub(crate) fn socket_error(error: SocketError) -> io::Error {
    use SocketError::*;
    match error {
        SocketNew(e)
        | Bind(e)
        | ReuseAddress(e)
        | ReusePort(e)
        | LocalAddr(e)
        | SetNonblocking(e)
        | Listen(e)
        | TokioFromStd(e)
        | BindDeviceInvalidError(e)
        | BindDeviceSetDeviceError(e)
        | Connect(e) => e,
        OnlyV6 { source, .. } => source,
        other => io::Error::other(other),
    }
}

fn in_use(error: &SocketError) -> bool {
    matches!(error, SocketError::Bind(e) if e.kind() == io::ErrorKind::AddrInUse)
}

fn is_ipv6_wildcard(addr: SocketAddr) -> bool {
    addr.ip() == IpAddr::V6(Ipv6Addr::UNSPECIFIED)
}

fn ipv4_wildcard(port: u16) -> SocketAddr {
    SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port)
}

/// The TCP side of the peer listener. On `[::]` it is two sockets on one
/// port, IPv4 and IPv6-only: a dual-stack socket would bind beside another
/// program's IPv4 listener on macOS and the BSDs and lose IPv4 peers to it,
/// and OpenBSD has no dual-stack sockets. Without IPv6 it is IPv4 alone.
pub(crate) struct PeerTcpListener {
    addr: SocketAddr,
    main: TcpListener,
    v6: Option<TcpListener>,
}

impl PeerTcpListener {
    /// `device`: accept only through this interface.
    pub(crate) fn bind(addr: SocketAddr, device: Option<&BindDevice>) -> io::Result<Self> {
        let opts = BindOpts {
            device,
            ..BindOpts::default()
        };
        if !is_ipv6_wildcard(addr) {
            tcp_free(addr)?;
            let main = TcpListener::bind_tcp(addr, opts).map_err(socket_error)?;
            let addr = main.bind_addr();
            return Ok(Self {
                addr,
                main,
                v6: None,
            });
        }
        tcp_free(ipv4_wildcard(addr.port()))?;
        let main = TcpListener::bind_tcp(ipv4_wildcard(addr.port()), opts).map_err(socket_error)?;
        let addr = SocketAddr::new(addr.ip(), main.bind_addr().port());
        let only_v6 = BindOpts {
            request_dualstack: false,
            ..opts
        };
        if let Err(error) = tcp_free(addr)
            && error.kind() == io::ErrorKind::AddrInUse
        {
            return Err(error);
        }
        let v6 = match TcpListener::bind_tcp(addr, only_v6) {
            Ok(v6) => Some(v6),
            Err(error) if in_use(&error) => return Err(socket_error(error)),
            Err(error) => {
                tracing::debug!(%addr, %error, "no IPv6 TCP listener");
                None
            }
        };
        Ok(Self { addr, main, v6 })
    }

    /// The address asked for, with the port bound.
    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Whether IPv6 peers can connect.
    pub(crate) fn accepts_ipv6(&self) -> bool {
        self.main.bind_addr().is_ipv6() || self.v6.is_some()
    }

    /// The next peer; IPv4-mapped addresses come back as IPv4.
    pub(crate) async fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        let (stream, addr) = match &self.v6 {
            None => self.main.accept().await,
            Some(v6) => tokio::select! {
                accepted = self.main.accept() => accepted,
                accepted = v6.accept() => accepted,
            },
        }?;
        // As for outgoing peers (TcpTransport): small, latency-bound messages.
        let _ = stream.set_nodelay(true);
        Ok((stream, addr))
    }
}

/// The uTP socket. On `[::]` one dual-stack socket takes IPv6 and IPv4 peers
/// (uTP runs on a single socket), after checking that no other program holds
/// the IPv4 port, which macOS and the BSDs would let it bind beside. Where a
/// dual-stack socket fails (OpenBSD, IPv6 off) it is IPv4 only.
pub(crate) fn bind_udp(addr: SocketAddr, device: Option<&BindDevice>) -> io::Result<UdpSocket> {
    let opts = BindOpts {
        device,
        ..BindOpts::default()
    };
    if !is_ipv6_wildcard(addr) {
        return UdpSocket::bind_udp(addr, opts).map_err(socket_error);
    }
    if addr.port() != 0 {
        ipv4_udp_free(addr.port())?;
    }
    match UdpSocket::bind_udp(addr, opts) {
        Ok(socket) => Ok(socket),
        Err(error) if in_use(&error) => Err(socket_error(error)),
        Err(error) => {
            tracing::debug!(%addr, %error, "no dual-stack UDP socket; using IPv4");
            UdpSocket::bind_udp(ipv4_wildcard(addr.port()), opts).map_err(socket_error)
        }
    }
}

/// Fails with `AddrInUse` while another socket holds TCP `addr`. Windows only:
/// the listener sets `SO_REUSEADDR`, which on Windows lets it bind over a port
/// in use instead of failing; the probe sets nothing, so it fails. Elsewhere
/// the listener's own bind fails, and a probe without `SO_REUSEADDR` would
/// trip over the last run's `TIME_WAIT` connections.
#[cfg(windows)]
fn tcp_free(addr: SocketAddr) -> io::Result<()> {
    if addr.port() == 0 {
        return Ok(());
    }
    let probe = socket2::Socket::new(
        socket2::Domain::for_address(addr),
        socket2::Type::STREAM,
        None,
    )?;
    if addr.is_ipv6() {
        probe.set_only_v6(true)?;
    }
    probe.bind(&addr.into()).map_err(|error| {
        // WSAEACCES: held with SO_EXCLUSIVEADDRUSE.
        if error.kind() == io::ErrorKind::PermissionDenied {
            io::Error::new(io::ErrorKind::AddrInUse, error)
        } else {
            error
        }
    })
}

#[cfg(not(windows))]
#[allow(clippy::unnecessary_wraps)]
fn tcp_free(_: SocketAddr) -> io::Result<()> {
    Ok(())
}

/// Fails with `AddrInUse` while any socket holds UDP `port` on IPv4: the probe
/// does not set `SO_REUSEADDR`, so it collides with sockets that do as well.
fn ipv4_udp_free(port: u16) -> io::Result<()> {
    let probe = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
    probe.bind(&ipv4_wildcard(port).into())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_wildcard_listener_takes_ipv4_and_ipv6_peers() {
        let listener = PeerTcpListener::bind((Ipv6Addr::UNSPECIFIED, 0).into(), None).unwrap();
        let port = listener.local_addr().port();
        assert_ne!(port, 0);
        assert_eq!(listener.local_addr().ip(), Ipv6Addr::UNSPECIFIED);
        let v4 = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let (_, remote) = listener.accept().await.unwrap();
        assert_eq!(
            remote,
            v4.local_addr().unwrap(),
            "an IPv4 peer, not IPv4-mapped"
        );
        if listener.accepts_ipv6()
            && let Ok(v6) = TcpStream::connect((Ipv6Addr::LOCALHOST, port)).await
        {
            let (_, remote) = listener.accept().await.unwrap();
            assert_eq!(remote, v6.local_addr().unwrap());
        }
    }

    /// Another program's IPv4 listener on the port is a port in use, not a
    /// silent split of the peers between it and us.
    #[tokio::test]
    async fn an_ipv4_holder_of_the_wildcard_port_is_detected() {
        let tcp = std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = tcp.local_addr().unwrap().port();
        let error = PeerTcpListener::bind((Ipv6Addr::UNSPECIFIED, port).into(), None)
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse, "{error}");
        let udp = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = udp.local_addr().unwrap().port();
        let error = bind_udp((Ipv6Addr::UNSPECIFIED, port).into(), None)
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse, "{error}");
    }

    #[tokio::test]
    async fn a_port_in_use_is_reported_as_in_use() {
        let held = std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        let error = PeerTcpListener::bind((Ipv4Addr::UNSPECIFIED, port).into(), None)
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse, "{error}");
    }
}
