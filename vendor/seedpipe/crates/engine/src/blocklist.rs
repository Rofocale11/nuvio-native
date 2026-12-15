//! The peer IP blocklist ([`crate::EngineConfig::blocklist`], the `blocklist`
//! feature): read from its file on first use, then applied to every candidate
//! peer, every outbound dial and every inbound connection. Without a path, or
//! until a torrent needs peers, it costs nothing.

use std::{
    io,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::Arc,
};

use seedpipe_discovery::Blocklist;
use seedpipe_wire::{BoxConn, ConnectFuture, Transport};
use tokio::sync::OnceCell;

use crate::metrics::{EngineMetrics, OUTBOUND};

pub(crate) struct PeerBlocklist {
    path: PathBuf,
    /// `None` inside: the file could not be read (logged; nothing is blocked).
    list: OnceCell<Option<Blocklist>>,
    metrics: Arc<EngineMetrics>,
}

impl PeerBlocklist {
    pub fn open(path: PathBuf, metrics: Arc<EngineMetrics>) -> Option<Self> {
        Some(Self {
            path,
            list: OnceCell::new(),
            metrics,
        })
    }

    /// Read the list now if it was not yet.
    pub async fn load(&self) {
        self.get().await;
    }

    /// Merged ranges held, once read.
    pub fn ranges(&self) -> Option<usize> {
        Some(self.loaded()?.len())
    }

    /// `inner`, refusing to dial blocked addresses; `count`: count refusals.
    pub fn vet(self: &Arc<Self>, inner: Arc<dyn Transport>, count: bool) -> Arc<dyn Transport> {
        Arc::new(Vetted {
            inner,
            blocklist: self.clone(),
            count,
        })
    }

    /// The list, read on a blocking thread the first time.
    pub async fn get(&self) -> Option<&Blocklist> {
        self.list
            .get_or_init(|| {
                let path = self.path.clone();
                async move {
                    let read = tokio::task::spawn_blocking(move || Blocklist::load(&path));
                    match read.await.map_err(io::Error::other).and_then(|r| r) {
                        Ok((list, report)) => {
                            tracing::info!(
                                path = %self.path.display(),
                                lines = report.ranges,
                                ranges = list.len(),
                                skipped = report.skipped,
                                "IP blocklist loaded"
                            );
                            Some(list)
                        }
                        Err(error) => {
                            tracing::warn!(path = %self.path.display(), %error, "IP blocklist not loaded; nothing is blocked");
                            None
                        }
                    }
                }
            })
            .await
            .as_ref()
    }

    /// The list if it was read already.
    pub fn loaded(&self) -> Option<&Blocklist> {
        self.list.get()?.as_ref()
    }

    /// Whether the loaded list blocks `ip`, counting a block in `direction`
    /// ([`crate::metrics::DIRECTIONS`]).
    pub fn blocks(&self, ip: IpAddr, direction: usize) -> bool {
        let blocked = self.loaded().is_some_and(|list| list.contains(ip));
        if blocked {
            self.metrics.blocked_peers.inc(direction);
        }
        blocked
    }
}

/// A transport that refuses to dial blocked addresses: the last line for dials
/// the connector does not vet itself (magnet metadata, PEX).
struct Vetted {
    inner: Arc<dyn Transport>,
    blocklist: Arc<PeerBlocklist>,
    /// Count refusals: set on one of the transports a dial races, so a dial
    /// counts once.
    count: bool,
}

impl Transport for Vetted {
    fn connect(&self, addr: SocketAddr) -> ConnectFuture<'_> {
        Box::pin(async move {
            let list = self.blocklist.get().await;
            let blocked = if self.count {
                self.blocklist.blocks(addr.ip(), OUTBOUND)
            } else {
                list.is_some_and(|list| list.contains(addr.ip()))
            };
            if blocked {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "address is on the IP blocklist",
                ));
            }
            self.inner.connect(addr).await
        })
    }

    fn wrap_inbound(&self, connection: BoxConn) -> ConnectFuture<'_> {
        self.inner.wrap_inbound(connection)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::INBOUND;

    #[tokio::test]
    async fn reads_once_on_first_use_and_counts_blocks() {
        let dir = std::env::temp_dir().join(format!("seedpipe-blocklist-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("list.p2p");
        std::fs::write(&path, "test:192.0.2.0-192.0.2.255\n").unwrap_or_default();
        let metrics = Arc::<EngineMetrics>::default();
        let list = PeerBlocklist::open(path.clone(), metrics.clone()).unwrap_or_else(|| panic!());
        assert!(list.loaded().is_none(), "not read before first use");
        assert!(
            !list.blocks([192, 0, 2, 1].into(), INBOUND),
            "not loaded yet"
        );
        assert_eq!(list.get().await.map(Blocklist::len), Some(1));
        // Later changes to the file are not read.
        let _ = std::fs::remove_file(&path);
        assert!(list.blocks([192, 0, 2, 1].into(), INBOUND));
        assert!(!list.blocks([192, 0, 3, 1].into(), OUTBOUND));
        let counts: Vec<u64> = metrics.blocked_peers.iter().map(|(_, n)| n).collect();
        assert_eq!(counts, [0, 1]);
        let _ = std::fs::remove_dir(&dir);
    }

    #[tokio::test]
    async fn a_missing_file_blocks_nothing() {
        let list = PeerBlocklist::open(
            PathBuf::from("/nonexistent/seedpipe/blocklist"),
            Arc::default(),
        )
        .unwrap_or_else(|| panic!());
        assert!(list.get().await.is_none());
        assert!(!list.blocks([192, 0, 2, 1].into(), OUTBOUND));
    }
}
