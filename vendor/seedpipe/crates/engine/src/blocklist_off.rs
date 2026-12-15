//! Without the `blocklist` feature: [`crate::EngineConfig::blocklist`] is
//! ignored (with a warning) and nothing is blocked.

use std::{net::IpAddr, path::PathBuf, sync::Arc};

use seedpipe_wire::Transport;

use crate::metrics::EngineMetrics;

/// Never built in this configuration.
pub(crate) enum PeerBlocklist {}

impl PeerBlocklist {
    pub fn open(path: PathBuf, _: Arc<EngineMetrics>) -> Option<Self> {
        tracing::warn!(path = %path.display(), "this build has no IP blocklist (the blocklist feature); ignoring it");
        None
    }

    pub async fn load(&self) {
        match *self {}
    }

    pub fn blocks(&self, _: IpAddr, _: usize) -> bool {
        match *self {}
    }

    pub fn ranges(&self) -> Option<usize> {
        match *self {}
    }

    pub fn vet(self: &Arc<Self>, _: Arc<dyn Transport>, _: bool) -> Arc<dyn Transport> {
        match **self {}
    }
}
