//! Connection limits (DESIGN §11): a cap on all connections and one per client
//! address. A connection over either is answered `503` with `Retry-After` at
//! once rather than left waiting in the accept queue, and `/metrics` counts both.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, Semaphore},
};

/// Open HTTP connections in this process (every listener).
pub(crate) static OPEN: AtomicUsize = AtomicUsize::new(0);
/// Connections refused because every slot was taken.
pub(crate) static REFUSED_FULL: AtomicU64 = AtomicU64::new(0);
/// Connections refused because their client already had its share.
pub(crate) static REFUSED_CLIENT: AtomicU64 = AtomicU64::new(0);
/// Connections over a limit closed without an answer, because as many as may
/// be were already being answered `503`.
pub(crate) static DROPPED: AtomicU64 = AtomicU64::new(0);

/// A listener's connection slots.
pub(crate) struct Limits {
    total: Arc<Semaphore>,
    per_client: usize,
    clients: Mutex<HashMap<IpAddr, usize>>,
    /// The serving loop's task count after each connection, for tests.
    #[cfg(test)]
    pub(crate) tasks: AtomicUsize,
}

/// Why a connection was refused.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    Full,
    Client,
}

/// A connection's slot, given back when it drops.
pub(crate) struct Slot {
    _permit: OwnedSemaphorePermit,
    client: Option<(Arc<Limits>, IpAddr)>,
}

impl Limits {
    pub(crate) fn new(total: usize, per_client: usize) -> Arc<Self> {
        Arc::new(Self {
            total: Arc::new(Semaphore::new(total)),
            per_client,
            clients: Mutex::default(),
            #[cfg(test)]
            tasks: AtomicUsize::new(0),
        })
    }

    /// A slot for a connection from `peer`, or why there is none. Loopback
    /// peers (local players, the CLI, the TV app) count only toward the total.
    /// A refusal is counted once it is answered ([`Refusal::answered`]).
    pub(crate) fn admit(self: &Arc<Self>, peer: IpAddr) -> Result<Slot, Refusal> {
        let client = client_key(peer);
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(client) = client
            && clients.get(&client).is_some_and(|&n| n >= self.per_client)
        {
            return Err(Refusal::Client);
        }
        let Ok(permit) = self.total.clone().try_acquire_owned() else {
            return Err(Refusal::Full);
        };
        if let Some(client) = client {
            *clients.entry(client).or_default() += 1;
        }
        OPEN.fetch_add(1, Ordering::Relaxed);
        Ok(Slot {
            _permit: permit,
            client: client.map(|client| (self.clone(), client)),
        })
    }
}

impl Refusal {
    /// Count a refused connection that is being answered `503`.
    pub(crate) fn answered(&self) {
        match self {
            Self::Full => &REFUSED_FULL,
            Self::Client => &REFUSED_CLIENT,
        }
        .fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        OPEN.fetch_sub(1, Ordering::Relaxed);
        let Some((limits, client)) = &self.client else {
            return;
        };
        let mut clients = limits
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = clients.get_mut(client) {
            *n -= 1;
            if *n == 0 {
                clients.remove(client);
            }
        }
    }
}

/// The key a peer's connections are counted under: `None` for loopback, an
/// IPv6 address by its /64 (one host can use any address in it).
fn client_key(peer: IpAddr) -> Option<IpAddr> {
    match peer.to_canonical() {
        ip if ip.is_loopback() => None,
        IpAddr::V6(v6) => {
            let mut octets = v6.octets();
            octets[8..].fill(0);
            Some(IpAddr::V6(Ipv6Addr::from(octets)))
        }
        v4 => Some(v4),
    }
}

const BUSY: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 1\r\nContent-Type: text/plain\r\nContent-Length: 12\r\nConnection: close\r\n\r\nbusy, retry\n";

/// Answer a refused connection `503` and close it. What the client sent is
/// read first (briefly), so the close does not reset the connection before the
/// client reads the answer.
pub(crate) async fn refuse(mut io: impl AsyncRead + AsyncWrite + Unpin) {
    let mut buf = [0u8; 2048];
    let _ = tokio::time::timeout(Duration::from_millis(200), io.read(&mut buf)).await;
    if io.write_all(BUSY).await.is_err() || io.shutdown().await.is_err() {
        return;
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while matches!(io.read(&mut buf).await, Ok(n) if n > 0) {}
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn exchange(addr: std::net::SocketAddr, keep: bool) -> (tokio::net::TcpStream, String) {
        let mut socket = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let close = if keep { "" } else { "Connection: close\r\n" };
        let request = format!("GET / HTTP/1.1\r\nHost: {addr}\r\n{close}\r\n");
        socket.write_all(request.as_bytes()).await.expect("write");
        let mut buf = vec![0u8; 1024];
        let n = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut buf))
            .await
            .expect("an answer at once")
            .unwrap_or(0);
        (socket, String::from_utf8_lossy(&buf[..n]).into_owned())
    }

    /// Over the limit, a connection is answered 503 at once instead of waiting
    /// in the accept queue, and the slot returns when a connection closes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_full_listener_answers_busy_at_once() {
        let app = axum::Router::new().route("/", axum::routing::get(|| async { "ok" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("address");
        let refused = REFUSED_FULL.load(Ordering::Relaxed);
        tokio::spawn(crate::serve_limited(
            app,
            listener,
            Box::pin(std::future::pending()),
            None,
            Limits::new(1, 1),
        ));
        let (held, first) = exchange(addr, true).await;
        assert!(first.starts_with("HTTP/1.1 200"), "{first}");
        let (_, second) = exchange(addr, false).await;
        assert!(second.starts_with("HTTP/1.1 503"), "{second}");
        assert!(second.contains("Retry-After: 1"), "{second}");
        assert!(REFUSED_FULL.load(Ordering::Relaxed) > refused);
        drop(held);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let (_, again) = exchange(addr, false).await;
            if again.starts_with("HTTP/1.1 200") {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the slot never came back: {again}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Refused connections that were answered do not pile up as finished
    /// tasks while nothing is admitted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refusals_are_reaped_while_full() {
        let app = axum::Router::new().route("/", axum::routing::get(|| async { "ok" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("address");
        let limits = Limits::new(1, 1);
        tokio::spawn(crate::serve_limited(
            app,
            listener,
            Box::pin(std::future::pending()),
            None,
            limits.clone(),
        ));
        let (_held, first) = exchange(addr, true).await;
        assert!(first.starts_with("HTTP/1.1 200"), "{first}");
        let mut most = 0;
        for _ in 0..120 {
            let (socket, answer) = exchange(addr, false).await;
            drop(socket);
            assert!(
                answer.is_empty() || answer.starts_with("HTTP/1.1 503"),
                "{answer}"
            );
            most = most.max(limits.tasks.load(Ordering::Relaxed));
        }
        assert!(
            most <= crate::MAX_REFUSING + 1,
            "{most} tasks kept for one held connection"
        );
    }

    /// A connection accepted right before the stop still gets its first
    /// request answered; one that stays silent does not hold the stop up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connection_accepted_before_the_stop_is_answered() {
        let app = axum::Router::new().route("/", axum::routing::get(|| async { "ok" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("address");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let limits = Limits::new(4, 4);
        let server = tokio::spawn(crate::serve_limited(
            app,
            listener,
            Box::pin(async move {
                let _ = stopped.await;
            }),
            None,
            limits.clone(),
        ));
        let mut late = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let _silent = tokio::net::TcpStream::connect(addr).await.expect("connect");
        tokio::time::timeout(Duration::from_secs(5), async {
            while limits.total.available_permits() > 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("both accepted");
        stop.send(()).expect("the server runs");
        tokio::time::sleep(Duration::from_millis(50)).await;
        late.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("write");
        let mut answer = String::new();
        tokio::time::timeout(Duration::from_secs(2), late.read_to_string(&mut answer))
            .await
            .expect("closed after the answer")
            .expect("read");
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer:?}");
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("a silent connection is closed after the grace")
            .expect("join")
            .expect("serve");
    }

    #[test]
    fn a_client_gets_its_share_and_loopback_only_the_total() {
        let limits = Limits::new(4, 2);
        let lan: IpAddr = "192.168.1.7".parse().unwrap_or(IpAddr::V4([0; 4].into()));
        let a = limits.admit(lan);
        let b = limits.admit(lan);
        assert!(a.is_ok() && b.is_ok());
        assert_eq!(limits.admit(lan).err(), Some(Refusal::Client));
        // Another address in the same IPv6 /64 is the same client.
        let v6 = |s: &str| {
            s.parse::<IpAddr>()
                .unwrap_or(IpAddr::V6(Ipv6Addr::UNSPECIFIED))
        };
        let c = limits.admit(v6("fd00::1"));
        let d = limits.admit(v6("fd00::2"));
        assert!(c.is_ok() && d.is_ok());
        // Every slot is taken now, loopback included.
        assert_eq!(
            limits.admit(IpAddr::V4([127, 0, 0, 1].into())).err(),
            Some(Refusal::Full)
        );
        drop(a);
        assert!(
            limits.admit(lan).is_ok(),
            "a closed connection gives its slot back"
        );
        drop((b, c, d));
        let local: Vec<_> = (0..4).map(|_| limits.admit(v6("::1"))).collect();
        assert!(
            local.iter().all(Result::is_ok),
            "loopback has no per-client share"
        );
    }
}
