use std::time::Duration;

use librqbit_core::Id20;
use librqbit_peer_protocol::Handshake as CodecHandshake;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

use crate::WireError;

const HANDSHAKE_LEN: usize = 68;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const EXTENDED: u64 = 1 << 20;
const FAST: u64 = 1 << 2;
const DHT: u64 = 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub extended: bool,
    pub fast: bool,
    pub dht: bool,
}

impl Capabilities {
    pub fn negotiate(self, remote: Self) -> Self {
        Self {
            extended: self.extended && remote.extended,
            fast: self.fast && remote.fast,
            dht: self.dht && remote.dht,
        }
    }

    fn reserved(self) -> u64 {
        (u64::from(self.extended) * EXTENDED)
            | (u64::from(self.fast) * FAST)
            | (u64::from(self.dht) * DHT)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handshake {
    pub info_hash: Id20,
    pub peer_id: Id20,
    pub capabilities: Capabilities,
}

impl Handshake {
    pub fn new(info_hash: Id20, peer_id: Id20, capabilities: Capabilities) -> Self {
        Self {
            info_hash,
            peer_id,
            capabilities,
        }
    }

    pub fn encode(self) -> [u8; HANDSHAKE_LEN] {
        let message = CodecHandshake {
            info_hash: self.info_hash,
            peer_id: self.peer_id,
            reserved: self.capabilities.reserved(),
        };
        let mut bytes = [0; HANDSHAKE_LEN];
        let _ = message.serialize_unchecked_len(&mut bytes);
        bytes
    }

    pub fn decode(bytes: &[u8; HANDSHAKE_LEN]) -> Result<Self, WireError> {
        let (peer, _) = CodecHandshake::deserialize(bytes)?;
        Ok(Self {
            info_hash: peer.info_hash,
            peer_id: peer.peer_id,
            capabilities: Capabilities {
                extended: peer.supports_extended(),
                fast: peer.reserved & FAST != 0,
                dht: peer.reserved & DHT != 0,
            },
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Inbound,
    Outbound,
}

/// The entire exchange has one deadline. Owning `io` makes a failed exchange terminal.
pub async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
    io: S,
    local: &Handshake,
    role: Role,
) -> Result<(S, Handshake), WireError> {
    exchange(io, local, Some(role)).await
}

/// The outbound [`handshake`] when ours went out already, as the initial payload
/// of an MSE exchange.
#[cfg(feature = "mse")]
pub(crate) async fn handshake_sent<S: AsyncRead + AsyncWrite + Unpin>(
    io: S,
    local: &Handshake,
) -> Result<(S, Handshake), WireError> {
    exchange(io, local, None).await
}

/// `send` says when ours goes out: first (outbound), last (inbound) or not at all.
async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    mut io: S,
    local: &Handshake,
    send: Option<Role>,
) -> Result<(S, Handshake), WireError> {
    let remote = timeout(HANDSHAKE_TIMEOUT, async {
        if send == Some(Role::Outbound) {
            io.write_all(&local.encode()).await?;
            io.flush().await?;
        }
        let mut input = [0; HANDSHAKE_LEN];
        io.read_exact(&mut input).await?;
        let remote = Handshake::decode(&input)?;
        if remote.info_hash != local.info_hash {
            return Err(WireError::InfoHashMismatch);
        }
        if remote.peer_id == local.peer_id {
            return Err(WireError::SelfConnection);
        }
        if send == Some(Role::Inbound) {
            io.write_all(&local.encode()).await?;
            io.flush().await?;
        }
        Ok(remote)
    })
    .await
    .map_err(|_| WireError::HandshakeTimeout)??;
    Ok((io, remote))
}

/// Inbound handshake for a listener serving several torrents: read the remote's
/// handshake, ask `lookup` for our handshake for its info hash, then answer. The
/// whole exchange has one deadline.
pub async fn handshake_inbound<S: AsyncRead + AsyncWrite + Unpin>(
    mut io: S,
    lookup: impl FnOnce(Id20) -> Option<Handshake>,
) -> Result<(S, Handshake, Handshake), WireError> {
    let (remote, local) = timeout(HANDSHAKE_TIMEOUT, async {
        let mut input = [0; HANDSHAKE_LEN];
        io.read_exact(&mut input).await?;
        let remote = Handshake::decode(&input)?;
        let local = lookup(remote.info_hash).ok_or(WireError::InfoHashMismatch)?;
        if remote.peer_id == local.peer_id {
            return Err(WireError::SelfConnection);
        }
        io.write_all(&local.encode()).await?;
        io.flush().await?;
        Ok((remote, local))
    })
    .await
    .map_err(|_| WireError::HandshakeTimeout)??;
    Ok((io, remote, local))
}
