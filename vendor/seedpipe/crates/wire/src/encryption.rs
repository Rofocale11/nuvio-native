//! Protocol encryption (MSE/PE) between the transport and the BitTorrent
//! handshake. It runs here rather than inside a [`crate::Transport`] because
//! both directions need the torrent: an outbound exchange is keyed with its
//! info hash, and an inbound one names one of ours. Transports still see every
//! connection first: outbound through [`crate::Transport::connect`], inbound
//! through [`crate::Transport::wrap_inbound`].
//!
//! Without the `mse` feature [`Encryption::Prefer`] behaves as
//! [`Encryption::Off`], and [`Encryption::Require`] refuses every connection
//! rather than fall back to plaintext.

use std::{io, net::SocketAddr};

use librqbit_core::Id20;

use crate::{BoxConn, Dialer, Handshake, Patience, PeerConnection, Role, WireError};

/// How peer connections use MSE/PE.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Encryption {
    /// Plaintext only; inbound MSE is not recognised.
    #[default]
    Off,
    /// Outbound: MSE first, then a plaintext redial if the peer does not
    /// answer it. Inbound: MSE or plaintext.
    Prefer,
    /// MSE only, both ways.
    Require,
}

impl Encryption {
    /// Whether this build can encrypt (the `mse` feature).
    pub const SUPPORTED: bool = cfg!(feature = "mse");
}

/// How long an outbound MSE exchange may take, on top of the transport's
/// connect. It is two round trips; a plaintext-only peer mostly hangs up at
/// once, and one that stays silent holds its dial slot only this long before
/// the plaintext redial.
#[cfg(feature = "mse")]
const INITIATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);
/// How long an inbound one may take.
#[cfg(feature = "mse")]
const RESPOND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Why [`Dialer::open_peer`] failed.
#[derive(Debug, thiserror::Error)]
pub enum DialError {
    /// No usable connection: nothing answered, or encryption was refused.
    #[error(transparent)]
    Connect(io::Error),
    /// The peer connected, but not the BitTorrent handshake.
    #[error(transparent)]
    Handshake(WireError),
}

/// How far a dial got, as [`Dialer::open_peer`] reports it. A dial that redials
/// reports a step again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialStep {
    /// The address accepted a connection.
    Connected,
    /// The MSE exchange is done.
    Encrypted,
}

impl Dialer {
    /// Connect to `addr` and handshake as `local`, encrypted as
    /// [`Dialer::with_encryption`] says, waiting for the first connection as
    /// `patience` says. `step` hears how far the dial got.
    ///
    /// Our handshake travels inside the MSE exchange (see [`crate::mse`]). A
    /// plaintext redial after a refused exchange waits in full: the address has
    /// just answered.
    pub async fn open_peer(
        &self,
        addr: SocketAddr,
        local: &Handshake,
        patience: Patience,
        step: &(dyn Fn(DialStep) + Sync),
    ) -> Result<PeerConnection<BoxConn>, DialError> {
        #[cfg(feature = "mse")]
        if self.encryption != Encryption::Off {
            let io = self.connect_with(addr, patience).await;
            let io = io.map_err(DialError::Connect)?;
            step(DialStep::Connected);
            let payload = local.encode();
            let exchange = crate::mse::initiate(io, &local.info_hash, &payload);
            let error = match tokio::time::timeout(INITIATE_TIMEOUT, exchange).await {
                Ok(Ok(stream)) => {
                    step(DialStep::Encrypted);
                    return PeerConnection::open_sent(Box::new(stream) as BoxConn, local)
                        .await
                        .map_err(DialError::Handshake);
                }
                Ok(Err(error)) => error,
                Err(_) => io::Error::new(io::ErrorKind::TimedOut, "MSE exchange timed out"),
            };
            if self.encryption == Encryption::Require {
                return Err(DialError::Connect(error));
            }
            tracing::trace!(%addr, %error, "MSE refused; redialling in plaintext");
        }
        if self.encryption == Encryption::Require && !Encryption::SUPPORTED {
            return Err(DialError::Connect(unsupported()));
        }
        #[cfg(feature = "mse")]
        let patience = if self.encryption == Encryption::Off {
            patience
        } else {
            Patience::Full
        };
        let io = self.connect_with(addr, patience).await;
        let io = io.map_err(DialError::Connect)?;
        step(DialStep::Connected);
        PeerConnection::open(io, local, Role::Outbound)
            .await
            .map_err(DialError::Handshake)
    }
}

/// The plaintext handshake's first bytes: its length, then the protocol name.
#[cfg(feature = "mse")]
const PLAIN_HEADER: &[u8; 20] = b"\x13BitTorrent protocol";

/// Take an inbound connection as `policy` allows: recognise MSE by its first
/// bytes and run the responder's side for whichever of the torrents `served`
/// lists the exchange names. Returns the connection to handshake on and, when
/// it was encrypted, the info hash its exchange named.
pub async fn accept_encrypted(
    io: BoxConn,
    policy: Encryption,
    served: impl FnOnce() -> Vec<Id20>,
) -> io::Result<(BoxConn, Option<Id20>)> {
    #[cfg(feature = "mse")]
    if policy != Encryption::Off {
        use tokio::io::AsyncReadExt;
        let exchange = async move {
            let mut io = io;
            let mut first = vec![0; PLAIN_HEADER.len()];
            io.read_exact(&mut first).await?;
            if first == PLAIN_HEADER {
                if policy == Encryption::Require {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "plaintext peer refused: encryption is required",
                    ));
                }
                return Ok((
                    Box::new(crate::mse::MseStream::replay(io, first)) as BoxConn,
                    None,
                ));
            }
            let allow_plaintext = policy == Encryption::Prefer;
            let skey = |named: &[u8; 20]| {
                served()
                    .into_iter()
                    .find(|info_hash| crate::mse::req2(info_hash) == *named)
            };
            let (stream, named) = crate::mse::respond(io, first, skey, allow_plaintext).await?;
            Ok((Box::new(stream) as BoxConn, Some(named)))
        };
        return tokio::time::timeout(RESPOND_TIMEOUT, exchange)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "MSE exchange timed out"))?;
    }
    let _ = served;
    if policy == Encryption::Require && !Encryption::SUPPORTED {
        return Err(unsupported());
    }
    Ok((io, None))
}

/// Encryption is required but this build cannot encrypt.
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "encryption is required but this build has no MSE (the mse feature)",
    )
}
