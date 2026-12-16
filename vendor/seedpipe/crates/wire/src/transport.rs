use std::{future::Future, io, net::SocketAddr, pin::Pin, sync::Arc, time::Duration};

use dontfrag::UdpSocketExt;
use futures::{StreamExt, stream::FuturesUnordered};
use librqbit_dualstack_sockets::{BindDevice, PollSendToVectored, UdpSocket};
use librqbit_utp::{SocketOpts, UtpSocket, UtpSocketUdp};
use socket2::SockRef;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::Semaphore,
    time::{sleep, timeout},
};
use tokio_util::sync::{CancellationToken, DropGuard};

pub trait Connection: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Connection for T {}

pub type BoxConn = Box<dyn Connection>;
pub type ConnectFuture<'a> = Pin<Box<dyn Future<Output = io::Result<BoxConn>> + Send + 'a>>;

pub trait Transport: Send + Sync + 'static {
    fn connect(&self, addr: SocketAddr) -> ConnectFuture<'_>;

    /// Adapt a connection this transport's listener accepted, before
    /// protocol encryption and the BitTorrent handshake
    /// ([`Dialer::wrap_inbound`] picks the transport).
    fn wrap_inbound(&self, connection: BoxConn) -> ConnectFuture<'_> {
        Box::pin(async { Ok(connection) })
    }
}

pub struct TcpTransport;

impl Transport for TcpTransport {
    fn connect(&self, addr: SocketAddr) -> ConnectFuture<'_> {
        Box::pin(async move {
            let stream = TcpStream::connect(addr).await?;
            // Requests and haves are small and latency-bound (a seek's first
            // request, Interested before an unchoke); writes are already batched.
            let _ = stream.set_nodelay(true);
            Ok(Box::new(stream) as BoxConn)
        })
    }
}

// Reuse the environment from the upstream UDP alias with our receive adapter.
trait SocketEnvironment {
    type Environment;
}

impl<T, E> SocketEnvironment for UtpSocket<T, E> {
    type Environment = E;
}

type UtpEnvironment = <UtpSocketUdp as SocketEnvironment>::Environment;

pub struct UtpTransport {
    socket: Arc<UtpSocket<ResilientUdp, UtpEnvironment>>,
    _shutdown: DropGuard,
}

impl UtpTransport {
    /// On `[::]` the socket takes IPv6 and IPv4 peers, or IPv4 only where the
    /// host cannot have both on one socket.
    pub async fn bind(addr: SocketAddr) -> io::Result<Self> {
        Self::bind_on(addr, None).await
    }

    /// As [`bind`](Self::bind), sending and receiving only through `device`.
    pub async fn bind_on(addr: SocketAddr, device: Option<&BindDevice>) -> io::Result<Self> {
        let udp = crate::net::bind_udp(addr, device)?;
        let local = udp.bind_addr();
        let raw = SockRef::from(udp.socket());
        let dont_fragment = if local.is_ipv4() {
            udp.socket().set_dontfrag_v4(true)
        } else {
            udp.socket().set_dontfrag_v6(true)
        };
        if let Err(error) = dont_fragment {
            tracing::debug!(%addr, %error, "could not set UDP fragmentation policy");
        }
        // Match the upstream UDP constructor's receive buffer target.
        if let Err(error) = raw.set_recv_buffer_size(160 * 1024 * 1024) {
            tracing::debug!(%addr, %error, "could not enlarge uTP receive buffer");
        }
        let shutdown = CancellationToken::new();
        let options = SocketOpts {
            cancellation_token: shutdown.clone(),
            ..SocketOpts::default()
        };
        let socket =
            UtpSocket::new_with_opts(ResilientUdp(udp), UtpEnvironment::default(), options)
                .map_err(io::Error::other)?;
        Ok(Self {
            socket,
            _shutdown: shutdown.drop_guard(),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.socket.bind_addr()
    }

    pub async fn accept(&self) -> io::Result<(BoxConn, SocketAddr)> {
        let stream = self.socket.accept().await.map_err(io::Error::other)?;
        let addr = stream.remote_addr();
        Ok((Box::new(stream), addr))
    }
}

impl Transport for UtpTransport {
    fn connect(&self, addr: SocketAddr) -> ConnectFuture<'_> {
        Box::pin(async move {
            let stream = self.socket.connect(addr).await.map_err(io::Error::other)?;
            Ok(Box::new(stream) as BoxConn)
        })
    }
}

pub struct Dialer {
    tcp: Arc<dyn Transport>,
    utp: Option<Arc<dyn Transport>>,
    pending: Semaphore,
    /// Applied by [`Dialer::open_peer`].
    pub(crate) encryption: crate::Encryption,
}

impl Dialer {
    pub fn desktop(tcp: Arc<dyn Transport>, utp: Option<Arc<dyn Transport>>) -> Self {
        Self::with_limit(tcp, utp, 32)
    }

    /// At most `attempts` connection attempts at once (a raced dial uses two).
    pub fn with_limit(
        tcp: Arc<dyn Transport>,
        utp: Option<Arc<dyn Transport>>,
        attempts: usize,
    ) -> Self {
        Self {
            tcp,
            utp,
            pending: Semaphore::new(attempts.clamp(1, Semaphore::MAX_PERMITS)),
            encryption: crate::Encryption::Off,
        }
    }

    /// Encrypt peer connections made with [`Dialer::open_peer`] as
    /// `encryption` says (needs the `mse` feature).
    pub fn with_encryption(mut self, encryption: crate::Encryption) -> Self {
        self.encryption = encryption;
        self
    }

    /// The policy [`Dialer::with_encryption`] set.
    pub fn encryption(&self) -> crate::Encryption {
        self.encryption
    }

    pub fn tv(tcp: Arc<dyn Transport>, utp: Option<Arc<dyn Transport>>) -> Self {
        Self::with_limit(tcp, utp, 16)
    }

    /// Race connections only, with [`Patience::Full`]. The caller handshakes the
    /// winning connection.
    pub async fn connect(&self, addr: SocketAddr) -> io::Result<BoxConn> {
        self.connect_with(addr, Patience::Full).await
    }

    /// [`Dialer::connect`], waiting as `patience` says.
    pub async fn connect_with(&self, addr: SocketAddr, patience: Patience) -> io::Result<BoxConn> {
        Ok(self.race(addr, patience, false).await?.0)
    }

    /// Race TCP and uTP to `addr`, TCP first, or uTP first when `utp_first`
    /// (the address answered only over uTP before); the other joins after
    /// [`UTP_HEAD_START`]. Returns the winner, its transport, and whether the
    /// other transport failed (rather than lost the race or never started).
    pub(crate) async fn race(
        &self,
        addr: SocketAddr,
        patience: Patience,
        utp_first: bool,
    ) -> io::Result<(BoxConn, crate::TransportKind, bool)> {
        use crate::TransportKind;
        let (tcp_limit, utp_limit) = patience.limits();
        let tcp = async {
            let attempt = self.attempt(self.tcp.as_ref(), addr, tcp_limit, None);
            Ok((attempt.await?, TransportKind::Tcp))
        };
        let Some(utp) = &self.utp else {
            let (connection, kind) = tcp.await?;
            return Ok((connection, kind, false));
        };
        let resend = (patience == Patience::Long).then_some(UTP_SYN_EVERY);
        let utp = async {
            let attempt = self.attempt(utp.as_ref(), addr, utp_limit, resend);
            Ok((attempt.await?, TransportKind::Utp))
        };
        let ((connection, kind), other_failed) = if utp_first {
            head_start(utp, tcp).await?
        } else {
            head_start(tcp, utp).await?
        };
        Ok((connection, kind, other_failed))
    }

    /// Pass an accepted connection through the [`Transport::wrap_inbound`] of
    /// the transport `kind` names (TCP's when there is no uTP transport).
    pub async fn wrap_inbound(
        &self,
        kind: crate::TransportKind,
        connection: BoxConn,
    ) -> io::Result<BoxConn> {
        let transport = match (kind, &self.utp) {
            (crate::TransportKind::Utp, Some(utp)) => utp,
            _ => &self.tcp,
        };
        transport.wrap_inbound(connection).await
    }

    /// One connection attempt within `limit`. With `resend`, a fresh attempt
    /// starts that often while the earlier ones still wait, and the first to
    /// connect wins: a lost uTP SYN is never sent again otherwise.
    async fn attempt(
        &self,
        transport: &dyn Transport,
        addr: SocketAddr,
        limit: Duration,
        resend: Option<Duration>,
    ) -> io::Result<BoxConn> {
        let _permit = self.pending.acquire().await.map_err(io::Error::other)?;
        let connect = async {
            let Some(every) = resend else {
                return transport.connect(addr).await;
            };
            let mut tries = FuturesUnordered::new();
            let mut next = tokio::time::Instant::now();
            // None at the limit itself: the timeout would drop it unsent, or
            // librqbit-utp (4 connects per address at most) refuse it.
            let last = next + limit;
            loop {
                tokio::select! {
                    () = tokio::time::sleep_until(next), if next < last => {
                        tries.push(transport.connect(addr));
                        next += every;
                    }
                    // An error is an answer (a reset): no use asking again.
                    Some(result) = tries.next() => return result,
                    else => return std::future::pending().await,
                }
            }
        };
        timeout(limit, connect)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "peer connection timed out"))?
    }
}

/// Run `first`, and `second` too once `first` has had [`UTP_HEAD_START`] or
/// failed; the first to connect wins, and a failure waits for the other.
/// Returns the winner and whether the other one failed.
async fn head_start<T>(
    first: impl Future<Output = io::Result<T>>,
    second: impl Future<Output = io::Result<T>>,
) -> io::Result<(T, bool)> {
    tokio::pin!(first);
    tokio::pin!(second);
    tokio::select! {
        biased;
        result = &mut first => match result {
            Ok(connection) => return Ok((connection, false)),
            Err(_) => return Ok((second.await?, true)),
        },
        () = sleep(UTP_HEAD_START) => {}
    }
    tokio::select! {
        result = &mut first => match result {
            Ok(connection) => Ok((connection, false)),
            Err(_) => Ok((second.await?, true)),
        },
        result = &mut second => match result {
            Ok(connection) => Ok((connection, false)),
            Err(_) => Ok((first.await?, true)),
        },
    }
}

/// TCP connect limit for an address worth waiting for.
const TCP_CONNECT: Duration = Duration::from_secs(4);
/// uTP connect limit. librqbit-utp sends its SYN once and never again, so a
/// live peer answers within a round trip or not at all: waiting longer only
/// keeps a dial slot from the next address.
const UTP_CONNECT: Duration = Duration::from_secs(2);
/// How often a [`Patience::Long`] dial sends a fresh uTP SYN.
const UTP_SYN_EVERY: Duration = Duration::from_secs(1);
/// Both limits for a first try at an address nobody has reached yet. Most such
/// addresses (stale DHT values) never answer; a peer that misses it is backed
/// off for a second and then dialled with [`Patience::Full`].
const PROBE_CONNECT: Duration = Duration::from_millis(1500);
/// The first transport's head start before the other joins the race: TCP's,
/// or uTP's for an address that answered only over uTP before.
const UTP_HEAD_START: Duration = Duration::from_millis(300);

/// How long [`Dialer::connect_with`] waits for an address to answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Patience {
    /// A first try at an address not known to be live: give up soon.
    Probe,
    /// An address that answered before, or a second try.
    Full,
    /// Nothing else is waiting for the dial slot: wait as long as TCP's
    /// limit on both transports, and send a fresh uTP SYN every second, so
    /// a lossy link or a slow host does not lose a peer of a small swarm.
    Long,
}

impl Patience {
    /// The TCP and uTP connect limits.
    const fn limits(self) -> (Duration, Duration) {
        match self {
            Self::Probe => (PROBE_CONNECT, PROBE_CONNECT),
            Self::Full => (TCP_CONNECT, UTP_CONNECT),
            Self::Long => (TCP_CONNECT, TCP_CONNECT),
        }
    }
}

struct ResilientUdp(UdpSocket);

impl PollSendToVectored for ResilientUdp {
    fn poll_send_to_vectored(
        &self,
        cx: &mut std::task::Context<'_>,
        bufs: &[io::IoSlice<'_>],
        target: SocketAddr,
    ) -> std::task::Poll<io::Result<usize>> {
        self.0.poll_send_to_vectored(cx, bufs, target)
    }
}

impl librqbit_utp::Transport for ResilientUdp {
    async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        loop {
            match self.0.recv_from(buf).await {
                Err(error) if crate::supervisor::transient(&error) => {
                    tracing::debug!(%error, "ignoring transient uTP receive error");
                    sleep(Duration::from_millis(10)).await;
                }
                result => return result,
            }
        }
    }

    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> io::Result<usize> {
        self.0.send_to(buf, target).await
    }

    fn poll_send_to(
        &self,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
        target: SocketAddr,
    ) -> std::task::Poll<io::Result<usize>> {
        self.0.poll_send_to(cx, buf, target)
    }

    fn bind_addr(&self) -> SocketAddr {
        self.0.bind_addr()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::TransportKind;
    use std::sync::Mutex;

    /// Answers at once, and notes when it was asked.
    struct Answering(Arc<Mutex<Vec<Duration>>>, tokio::time::Instant);

    impl Transport for Answering {
        fn connect(&self, _: SocketAddr) -> ConnectFuture<'_> {
            self.0.lock().unwrap().push(self.1.elapsed());
            Box::pin(async { Ok(Box::new(tokio::io::duplex(8).0) as BoxConn) })
        }
    }

    /// Never answers: TCP blocked on the way.
    struct Silent;

    impl Transport for Silent {
        fn connect(&self, _: SocketAddr) -> ConnectFuture<'_> {
            Box::pin(std::future::pending())
        }
    }

    /// Never answers, and counts how often it was asked.
    struct Counting(Arc<Mutex<usize>>);

    impl Transport for Counting {
        fn connect(&self, _: SocketAddr) -> ConnectFuture<'_> {
            *self.0.lock().unwrap() += 1;
            Box::pin(std::future::pending())
        }
    }

    /// Refuses at once.
    struct Refusing;

    impl Transport for Refusing {
        fn connect(&self, _: SocketAddr) -> ConnectFuture<'_> {
            Box::pin(async { Err(io::ErrorKind::ConnectionRefused.into()) })
        }
    }

    /// A long dial to a silent address sends a uTP SYN each second of its
    /// 4 s, none at the limit: four, as many as librqbit-utp tracks.
    #[tokio::test(start_paused = true)]
    async fn a_long_dial_sends_at_most_four_utp_syns() {
        let addr = SocketAddr::from(([127, 0, 0, 1], 6881));
        for tcp in [Arc::new(Refusing) as Arc<dyn Transport>, Arc::new(Silent)] {
            let asked = Arc::new(Mutex::new(0));
            let dialer = Dialer::tv(tcp, Some(Arc::new(Counting(asked.clone()))));
            assert!(dialer.connect_with(addr, Patience::Long).await.is_err());
            assert_eq!(*asked.lock().unwrap(), 4);
        }
    }

    /// A peer that answered over uTP before gets uTP at once; otherwise uTP
    /// waits for TCP's head start. The race says which transport won.
    #[tokio::test(start_paused = true)]
    async fn a_known_utp_peer_gets_utp_without_tcp_s_head_start() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let start = tokio::time::Instant::now();
        let utp = Arc::new(Answering(asked.clone(), start));
        let dialer = Dialer::tv(Arc::new(Silent), Some(utp));
        let addr = SocketAddr::from(([127, 0, 0, 1], 6881));
        let (_, kind, tcp_failed) = dialer.race(addr, Patience::Full, false).await.unwrap();
        assert_eq!((kind, tcp_failed), (TransportKind::Utp, false));
        let at = start.elapsed();
        let (_, kind, _) = dialer.race(addr, Patience::Full, true).await.unwrap();
        assert_eq!(kind, TransportKind::Utp);
        let asked = asked.lock().unwrap().clone();
        assert_eq!(asked, [UTP_HEAD_START, at]);
    }
}
