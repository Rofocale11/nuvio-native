use std::{
    future::Future,
    io,
    net::SocketAddr,
    sync::{Arc, Weak},
    time::Duration,
};

use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
    time::sleep,
};

use librqbit_dualstack_sockets::BindDevice;

use crate::{
    BoxConn, ConnectFuture, Transport, UtpTransport,
    net::{PeerTcpListener, bind_udp},
};

const RETRY_MIN: Duration = Duration::from_millis(100);
const RETRY_MAX: Duration = Duration::from_secs(5);
const EXHAUSTED_BACKOFF: Duration = Duration::from_millis(500);
const EPHEMERAL_BIND_ATTEMPTS: usize = 16;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum TransportKind {
    Tcp,
    Utp,
}

pub struct InboundConnection {
    pub io: BoxConn,
    pub remote: SocketAddr,
    pub kind: TransportKind,
}

pub struct SocketSupervisor {
    addr: SocketAddr,
    inbound: mpsc::Receiver<InboundConnection>,
    utp: Arc<SupervisedUtp>,
    _tasks: JoinSet<()>,
}

impl SocketSupervisor {
    /// Bind TCP and uTP on the same port. On `[::]` both take IPv6 and IPv4
    /// peers (see [`PeerTcpListener`]). With port 0, retry when the IPv6 or UDP
    /// side of the port picked is taken or refused.
    pub async fn bind(addr: SocketAddr) -> io::Result<Self> {
        Self::bind_on(addr, None).await
    }

    /// As [`bind`](Self::bind), accepting only through `device` (rebinds too).
    pub async fn bind_on(addr: SocketAddr, device: Option<BindDevice>) -> io::Result<Self> {
        let device_ref = device.as_ref();
        let (tcp, addr, utp) = bind_pair(
            addr,
            |addr| {
                let tcp = PeerTcpListener::bind(addr, device_ref)?;
                let bound = tcp.local_addr();
                Ok((tcp, bound))
            },
            |addr| UtpTransport::bind_on(addr, device_ref),
            || Ok(bind_udp(addr, device_ref)?.bind_addr().port()),
        )
        .await?;
        tracing::debug!(%addr, ipv6 = tcp.accepts_ipv6(), "listening for peers");
        let utp = Arc::new(utp);
        let (listeners, current) = watch::channel(Some(Arc::downgrade(&utp)));
        let (sender, inbound) = mpsc::channel(64);
        let mut tasks = JoinSet::new();
        tasks.spawn(supervise(
            addr,
            device.clone(),
            Arc::new(tcp),
            sender.clone(),
            None,
        ));
        tasks.spawn(supervise(addr, device, utp, sender, Some(listeners)));
        Ok(Self {
            addr,
            inbound,
            utp: Arc::new(SupervisedUtp(current)),
            _tasks: tasks,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn utp(&self) -> Arc<dyn Transport> {
        self.utp.clone()
    }

    pub async fn accept(&mut self) -> Option<InboundConnection> {
        self.inbound.recv().await
    }
}

/// Bind `tcp`, then `utp` on the port it got. A fixed port gets one attempt.
/// With port 0, another port is tried while the one picked is in use, or
/// refused: Windows reserves port ranges for TCP and UDP apart (Hyper-V, WSL
/// and Docker do), and binding inside one fails with `PermissionDenied`. The
/// system may pick the next TCP port from the same UDP range, so after a
/// refusal `udp_port` names one that UDP can have.
async fn bind_pair<T, U, F: Future<Output = io::Result<U>>>(
    addr: SocketAddr,
    tcp: impl Fn(SocketAddr) -> io::Result<(T, SocketAddr)>,
    utp: impl Fn(SocketAddr) -> F,
    udp_port: impl Fn() -> io::Result<u16>,
) -> io::Result<(T, SocketAddr, U)> {
    use io::ErrorKind::{AddrInUse, PermissionDenied};
    let mut wanted = addr;
    let mut attempt = 0;
    loop {
        attempt += 1;
        let retry = |error: &io::Error| {
            addr.port() == 0
                && attempt < EPHEMERAL_BIND_ATTEMPTS
                && matches!(error.kind(), AddrInUse | PermissionDenied)
        };
        let (listener, bound) = match tcp(wanted) {
            Ok(listener) => listener,
            Err(error) if retry(&error) => {
                tracing::debug!(%wanted, %error, "TCP port unavailable, retrying another port");
                wanted = addr;
                continue;
            }
            Err(error) => return Err(error),
        };
        match utp(bound).await {
            Ok(utp) => return Ok((listener, bound, utp)),
            Err(error) if retry(&error) => {
                tracing::debug!(%bound, %error, "UDP port unavailable, retrying another port");
                wanted = addr;
                if error.kind() == PermissionDenied
                    && let Ok(port) = udp_port()
                {
                    wanted.set_port(port);
                }
            }
            Err(error) => return Err(error),
        }
    }
}

struct SupervisedUtp(watch::Receiver<Option<Weak<UtpTransport>>>);

impl Transport for SupervisedUtp {
    fn connect(&self, addr: SocketAddr) -> ConnectFuture<'_> {
        let listener = self.0.borrow().as_ref().and_then(Weak::upgrade);
        Box::pin(async move {
            match listener {
                Some(utp) => utp.connect(addr).await,
                None => Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "uTP listener is rebinding",
                )),
            }
        })
    }
}

trait Listener: Send + Sync + Sized + 'static {
    const KIND: TransportKind;
    fn bind(
        addr: SocketAddr,
        device: Option<&BindDevice>,
    ) -> impl Future<Output = io::Result<Self>> + Send;
    fn accept(&self) -> impl Future<Output = io::Result<(BoxConn, SocketAddr)>> + Send;
}

impl Listener for PeerTcpListener {
    const KIND: TransportKind = TransportKind::Tcp;

    async fn bind(addr: SocketAddr, device: Option<&BindDevice>) -> io::Result<Self> {
        PeerTcpListener::bind(addr, device)
    }

    async fn accept(&self) -> io::Result<(BoxConn, SocketAddr)> {
        let (io, addr) = self.accept().await?;
        Ok((Box::new(io), addr))
    }
}

impl Listener for UtpTransport {
    const KIND: TransportKind = TransportKind::Utp;

    async fn bind(addr: SocketAddr, device: Option<&BindDevice>) -> io::Result<Self> {
        UtpTransport::bind_on(addr, device).await
    }

    async fn accept(&self) -> io::Result<(BoxConn, SocketAddr)> {
        self.accept().await
    }
}

async fn supervise<T: Listener>(
    addr: SocketAddr,
    device: Option<BindDevice>,
    mut active: Arc<T>,
    output: mpsc::Sender<InboundConnection>,
    current: Option<watch::Sender<Option<Weak<T>>>>,
) {
    let mut delay = RETRY_MIN;
    loop {
        match active.accept().await {
            Ok((io, remote)) => {
                delay = RETRY_MIN;
                if output
                    .send(InboundConnection {
                        io,
                        remote,
                        kind: T::KIND,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Err(error) if exhausted(&error) => {
                // Out of descriptors or memory: the listener is fine, so keep it and wait
                // for resources instead of tearing it down or spinning.
                tracing::warn!(kind = ?T::KIND, %addr, %error, "accept failed for lack of resources");
                sleep(EXHAUSTED_BACKOFF).await;
            }
            Err(error) if transient(&error) => {
                tracing::debug!(kind = ?T::KIND, %addr, %error, "transient listener error");
                sleep(Duration::from_millis(10)).await;
            }
            Err(error) => {
                tracing::warn!(kind = ?T::KIND, %addr, %error, "listener stopped");
                if let Some(current) = &current {
                    current.send_replace(None);
                }
                drop(active);
                loop {
                    sleep(delay).await;
                    delay = (delay * 2).min(RETRY_MAX);
                    match T::bind(addr, device.as_ref()).await {
                        Ok(listener) => {
                            active = Arc::new(listener);
                            if let Some(current) = &current {
                                current.send_replace(Some(Arc::downgrade(&active)));
                            }
                            break;
                        }
                        Err(error) => {
                            tracing::warn!(kind = ?T::KIND, %addr, %error, "listener rebind failed")
                        }
                    }
                }
            }
        }
    }
}

fn exhausted(error: &io::Error) -> bool {
    #[cfg(unix)]
    if matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM | libc::ENOBUFS)
    ) {
        return true;
    }
    #[cfg(windows)]
    if matches!(error.raw_os_error(), Some(10024 | 10055)) {
        return true;
    }
    error.kind() == io::ErrorKind::OutOfMemory
}

pub(crate) fn transient(error: &io::Error) -> bool {
    use io::ErrorKind::*;
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ENOBUFS) {
        return true;
    }
    #[cfg(windows)]
    if matches!(error.raw_os_error(), Some(10040 | 10052 | 10054 | 10055)) {
        return true;
    }
    matches!(
        error.kind(),
        Interrupted
            | WouldBlock
            | ConnectionRefused
            | ConnectionAborted
            | ConnectionReset
            | HostUnreachable
            | NetworkUnreachable
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// Windows may hand out TCP ports inside a range it reserves for UDP, one
    /// after another: the port UDP can have is used instead.
    #[tokio::test]
    async fn an_automatic_port_avoids_a_reserved_udp_range() {
        let next = AtomicUsize::new(50_000);
        let tcp = |mut addr: SocketAddr| {
            if addr.port() == 0 {
                addr.set_port(next.fetch_add(1, Ordering::Relaxed) as u16);
            }
            Ok(((), addr))
        };
        let utp = |addr: SocketAddr| async move {
            match addr.port() {
                50_000..50_100 => Err(io::ErrorKind::PermissionDenied.into()),
                _ => Ok(()),
            }
        };
        let any = ([0, 0, 0, 0], 0).into();
        let (_, bound, _) = bind_pair(any, tcp, utp, || Ok(60_000)).await.unwrap();
        assert_eq!(bound.port(), 60_000);
        assert_eq!(next.load(Ordering::Relaxed), 50_001, "one refused port");
    }

    /// A fixed port is tried once, and a system that refuses every port is not
    /// asked for ever.
    #[tokio::test]
    async fn refused_ports_end_in_the_error() {
        for (port, attempts) in [(6881, 1), (0, EPHEMERAL_BIND_ATTEMPTS)] {
            let tried = AtomicUsize::new(0);
            let tcp = |addr| {
                tried.fetch_add(1, Ordering::Relaxed);
                Ok(((), addr))
            };
            let utp = |_| async { Err::<(), _>(io::ErrorKind::PermissionDenied.into()) };
            let addr = ([0, 0, 0, 0], port).into();
            let error = bind_pair(addr, tcp, utp, || Ok(60_000)).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(tried.load(Ordering::Relaxed), attempts);
        }
    }

    struct FailingListener(AtomicUsize);

    impl Listener for FailingListener {
        const KIND: TransportKind = TransportKind::Tcp;

        async fn bind(_: SocketAddr, _: Option<&BindDevice>) -> io::Result<Self> {
            Ok(Self(AtomicUsize::new(2)))
        }

        async fn accept(&self) -> io::Result<(BoxConn, SocketAddr)> {
            match self.0.fetch_add(1, Ordering::Relaxed) {
                0 => Err(io::ErrorKind::Interrupted.into()),
                1 => Err(io::ErrorKind::NotConnected.into()),
                2 => Ok((
                    Box::new(tokio::io::duplex(1).0),
                    ([127, 0, 0, 1], 1234).into(),
                )),
                _ => std::future::pending().await,
            }
        }
    }

    #[cfg(unix)]
    struct ExhaustedListener(AtomicUsize);

    #[cfg(unix)]
    impl Listener for ExhaustedListener {
        const KIND: TransportKind = TransportKind::Tcp;

        async fn bind(_: SocketAddr, _: Option<&BindDevice>) -> io::Result<Self> {
            panic!("an exhausted listener must not be rebound")
        }

        async fn accept(&self) -> io::Result<(BoxConn, SocketAddr)> {
            match self.0.fetch_add(1, Ordering::Relaxed) {
                0 => Err(io::Error::from_raw_os_error(libc::EMFILE)),
                1 => Ok((
                    Box::new(tokio::io::duplex(1).0),
                    ([127, 0, 0, 1], 1234).into(),
                )),
                _ => std::future::pending().await,
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn keeps_the_listener_when_descriptors_run_out() {
        let addr = ([127, 0, 0, 1], 6881).into();
        let initial = Arc::new(ExhaustedListener(AtomicUsize::new(0)));
        let (updated, current) = watch::channel(Some(Arc::downgrade(&initial)));
        let (output, mut inbound) = mpsc::channel(1);
        let start = tokio::time::Instant::now();
        let task = tokio::spawn(supervise(
            addr,
            None,
            initial.clone(),
            output,
            Some(updated),
        ));
        assert!(inbound.recv().await.is_some());
        assert_eq!(start.elapsed(), EXHAUSTED_BACKOFF);
        assert_eq!(current.has_changed().ok(), Some(false));
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn continues_after_transient_failure_and_rebinds_after_fatal_failure() {
        let addr = ([127, 0, 0, 1], 6881).into();
        let initial = Arc::new(FailingListener(AtomicUsize::new(0)));
        let (updated, mut current) = watch::channel(Some(Arc::downgrade(&initial)));
        let (output, mut inbound) = mpsc::channel(1);
        let start = tokio::time::Instant::now();
        let task = tokio::spawn(supervise(addr, None, initial, output, Some(updated)));
        assert!(current.changed().await.is_ok());
        assert!(current.borrow().is_none());
        assert!(inbound.recv().await.is_some());
        assert!(current.borrow().as_ref().and_then(Weak::upgrade).is_some());
        assert_eq!(start.elapsed(), Duration::from_millis(110));
        task.abort();
    }
}
