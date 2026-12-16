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

/// How an address answered before, so a redial skips the attempt that lost:
/// one byte, kept per address by the caller ([`Dialer::open_peer_via`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Route(u8);

impl Route {
    const PLAINTEXT: u8 = 1;
    const UTP: u8 = 2;

    /// `plaintext`: the peer took only plaintext (it refused MSE: hung up
    /// on it or replied without it). `utp`: it answered only over uTP (TCP
    /// failed).
    pub const fn new(plaintext: bool, utp: bool) -> Self {
        Self(if plaintext { Self::PLAINTEXT } else { 0 } | if utp { Self::UTP } else { 0 })
    }

    /// The peer took only plaintext: with [`Encryption::Prefer`], dial it
    /// without the MSE attempt.
    pub const fn plaintext(self) -> bool {
        self.0 & Self::PLAINTEXT != 0
    }

    /// The peer answered only over uTP: start uTP first, without TCP's head start.
    pub const fn utp(self) -> bool {
        self.0 & Self::UTP != 0
    }

    /// The byte to store.
    pub const fn to_bits(self) -> u8 {
        self.0
    }

    /// A stored byte; bits this build does not know are dropped.
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & (Self::PLAINTEXT | Self::UTP))
    }
}

impl Dialer {
    /// Connect to `addr` and handshake as `local`, encrypted as
    /// [`Dialer::with_encryption`] says, waiting for the first connection as
    /// `patience` says. `step` hears how far the dial got.
    ///
    /// Our handshake travels inside the MSE exchange (see [`crate::mse`]). A
    /// plaintext redial after a refused exchange waits at least in full: the
    /// address has just answered.
    pub async fn open_peer(
        &self,
        addr: SocketAddr,
        local: &Handshake,
        patience: Patience,
        step: &(dyn Fn(DialStep) + Sync),
    ) -> Result<PeerConnection<BoxConn>, DialError> {
        let opened = self.open_peer_via(addr, local, patience, Route::default(), step);
        Ok(opened.await?.0)
    }

    /// [`Dialer::open_peer`], skipping what `route` says lost last time: the
    /// MSE attempt of a plaintext-only peer (unless encryption is required),
    /// and TCP's head start for a peer that answered over uTP. Returns the
    /// connection and the route it took, to pass to the next dial; after a
    /// failure, dial with [`Route::default`] so a changed peer is relearned.
    pub async fn open_peer_via(
        &self,
        addr: SocketAddr,
        local: &Handshake,
        patience: Patience,
        route: Route,
        step: &(dyn Fn(DialStep) + Sync),
    ) -> Result<(PeerConnection<BoxConn>, Route), DialError> {
        // Off never tries MSE, so it learns nothing about it: keep what was known.
        #[cfg(feature = "mse")]
        let skip_mse = self.encryption == Encryption::Prefer && route.plaintext();
        #[cfg(feature = "mse")]
        let (patience, utp_first, refused, utp_only) = if self.encryption != Encryption::Off
            && !skip_mse
        {
            let raced = self.race(addr, patience, route.utp()).await;
            let (io, kind, other_failed) = raced.map_err(DialError::Connect)?;
            step(DialStep::Connected);
            let utp = kind == crate::TransportKind::Utp;
            let utp_only = utp_only_by(kind, route.utp(), other_failed);
            let payload = local.encode();
            let exchange = crate::mse::initiate(io, &local.info_hash, &payload);
            let (error, refused) = match tokio::time::timeout(INITIATE_TIMEOUT, exchange).await {
                Ok(Ok(stream)) => {
                    step(DialStep::Encrypted);
                    let opened = PeerConnection::open_sent(Box::new(stream) as BoxConn, local);
                    let opened = opened.await.map_err(DialError::Handshake)?;
                    return Ok((opened, Route::new(false, utp_only)));
                }
                // It answered: hung up, or replied without MSE.
                Ok(Err(error)) => (error, true),
                // A slow or lossy link as likely as a peer that ignores MSE:
                // nothing learned, the next dial tries MSE again.
                Err(_) => {
                    let error = io::Error::new(io::ErrorKind::TimedOut, "MSE exchange timed out");
                    (error, false)
                }
            };
            if self.encryption == Encryption::Require {
                return Err(DialError::Connect(error));
            }
            tracing::trace!(%addr, %error, "MSE refused; redialling in plaintext");
            // The address has just answered, over this transport.
            let patience = match patience {
                Patience::Long => Patience::Long,
                _ => Patience::Full,
            };
            (patience, utp, refused, utp_only)
        } else {
            (patience, route.utp(), false, route.utp())
        };
        #[cfg(not(feature = "mse"))]
        let (utp_first, refused, utp_only) = (route.utp(), false, route.utp());
        if self.encryption == Encryption::Require && !Encryption::SUPPORTED {
            return Err(DialError::Connect(unsupported()));
        }
        // Plaintext-only: it refused MSE now, or did before and was not asked.
        let plaintext = refused || route.plaintext();
        let raced = self.race(addr, patience, utp_first).await;
        let (io, kind, other_failed) = raced.map_err(DialError::Connect)?;
        step(DialStep::Connected);
        let opened = PeerConnection::open(io, local, Role::Outbound).await;
        let opened = opened.map_err(DialError::Handshake)?;
        let utp = utp_only_by(kind, utp_only, other_failed);
        Ok((opened, Route::new(plaintext, utp)))
    }
}

/// Whether a dial that `kind` won shows the peer answers only over uTP: TCP
/// failed (refused, timed out), or it was known so and TCP did not win. uTP
/// winning the race alone, as when TCP's SYN was lost, does not count, or
/// the peer would stay on uTP for good.
fn utp_only_by(kind: crate::TransportKind, known: bool, tcp_failed: bool) -> bool {
    kind == crate::TransportKind::Utp && (known || tcp_failed)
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
