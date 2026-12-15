//! Binding the peer listener: the configured port, a free one when that fails,
//! and the automatic port kept across restarts.

use std::{net::SocketAddr, sync::Arc};

use seedpipe_wire::{BindDevice, SocketSupervisor};

use crate::MetaStore;

/// Store key of the port an automatic (port 0) listener bound last, as decimal
/// text. Absent in stores written before it existed: the first start picks one.
pub(crate) const AUTO_PORT_KEY: &str = "bt_port_auto_v1";

/// Bind the peer listener on `addr`.
///
/// - Port 0 (automatic): the port saved from an earlier start when it is still
///   free, else a new one, which is saved. Not an error either way.
/// - A fixed port that cannot be bound: a free port on the same address, and
///   the error says why the configured one failed.
/// - Nothing binds (the address is not on this host): outbound only, with the
///   error.
///
/// `device`: accept only through this interface.
pub(crate) async fn bind(
    addr: SocketAddr,
    device: Option<BindDevice>,
    store: &Arc<dyn MetaStore>,
    persistent: bool,
) -> (Option<SocketSupervisor>, Option<String>) {
    let saved = if persistent && addr.port() == 0 {
        load_port(store.clone()).await
    } else {
        None
    };
    if let Some(port) = saved {
        match SocketSupervisor::bind_on(SocketAddr::new(addr.ip(), port), device.clone()).await {
            Ok(listener) => return (Some(listener), None),
            Err(error) => {
                tracing::debug!(port, %error, "saved peer port is taken; picking another")
            }
        }
    }
    let (listener, error) = match SocketSupervisor::bind_on(addr, device.clone()).await {
        Ok(listener) => (Some(listener), None),
        Err(error) if addr.port() == 0 => {
            tracing::warn!(%addr, %error, "cannot listen for peers; outbound only");
            (None, Some(error.to_string()))
        }
        Err(error) => {
            let free = SocketAddr::new(addr.ip(), 0);
            match SocketSupervisor::bind_on(free, device).await {
                Ok(listener) => {
                    tracing::warn!(%addr, %error, port = listener.local_addr().port(), "cannot listen on the peer port; using a free one");
                    (Some(listener), Some(error.to_string()))
                }
                Err(fallback) => {
                    tracing::warn!(%addr, %error, %fallback, "cannot listen for peers; outbound only");
                    (None, Some(error.to_string()))
                }
            }
        }
    };
    if persistent
        && addr.port() == 0
        && let Some(port) = listener.as_ref().map(|l| l.local_addr().port())
        && saved != Some(port)
    {
        save_port(store.clone(), port).await;
    }
    (listener, error)
}

async fn load_port(store: Arc<dyn MetaStore>) -> Option<u16> {
    let read = tokio::task::spawn_blocking(move || store.get_value(AUTO_PORT_KEY)).await;
    match read {
        Ok(Ok(Some(bytes))) => std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .filter(|&port| port != 0),
        Ok(Ok(None)) => None,
        Ok(Err(error)) => {
            tracing::debug!(%error, "cannot read the saved peer port");
            None
        }
        Err(_) => None,
    }
}

async fn save_port(store: Arc<dyn MetaStore>, port: u16) {
    let text = port.to_string();
    let write =
        tokio::task::spawn_blocking(move || store.put_value(AUTO_PORT_KEY, text.as_bytes())).await;
    if let Ok(Err(error)) = write {
        tracing::debug!(%error, "cannot save the peer port");
    }
}
