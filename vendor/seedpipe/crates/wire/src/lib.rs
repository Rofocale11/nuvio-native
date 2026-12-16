//! BitTorrent peer wire primitives.

#[cfg(feature = "proxy")]
mod egress;
mod encryption;
mod extension;
mod frame;
mod handshake;
mod metadata;
#[cfg(feature = "mse")]
pub mod mse;
mod net;
mod peer;
mod supervisor;
mod transport;

#[cfg(feature = "proxy")]
pub use egress::{Egress, EgressTransport, Socks5Proxy};
pub use encryption::{DialError, DialStep, Encryption, Route, accept_encrypted};
pub use extension::ExtendedHello;
pub use frame::{
    Control, FastFrame, FastMessage, Frame, FrameHeader, FrameReader, PieceHeader, decode_control,
    inspect_frame,
};
pub use handshake::{Capabilities, Handshake, Role, handshake};
pub use librqbit_core::Id20;
pub use librqbit_dualstack_sockets::BindDevice;
pub use librqbit_peer_protocol::{Message, Request, extended};
pub use metadata::{
    MAX_METADATA_BYTES, MetadataAssembler, MetadataError, MetadataRequests, fetch_metadata,
    fetch_metadata_from, fetch_metadata_with_pex,
};
pub use peer::{PeerConnection, PeerReader, PeerWriter};
pub use supervisor::{InboundConnection, SocketSupervisor, TransportKind};
pub use transport::{
    BoxConn, ConnectFuture, Dialer, Patience, TcpTransport, Transport, UtpTransport,
};

#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Decode(#[from] librqbit_peer_protocol::MessageDeserializeError),
    #[error(transparent)]
    Encode(#[from] librqbit_peer_protocol::SerializeError),
    #[error("handshake timed out")]
    HandshakeTimeout,
    #[error("peer handshake returned a different info hash")]
    InfoHashMismatch,
    #[error("peer handshake returned our own peer ID")]
    SelfConnection,
    #[error("frame body too large: {0} bytes")]
    FrameTooLarge(u32),
    #[error("invalid frame length")]
    InvalidFrame,
    #[error("invalid piece payload length: {0}")]
    InvalidPiece(u32),
    #[error("finish reading the pending piece first")]
    PendingPiece,
    #[error("no piece payload is pending")]
    NoPendingPiece,
    #[error("piece buffer has length {actual}, expected {expected}")]
    BufferLength { expected: usize, actual: usize },
    #[error("message timed out")]
    MessageTimeout,
    #[error("peer used an extension that was not negotiated")]
    ExtensionNotNegotiated,
    #[error("peer exceeded the unsolicited piece limit")]
    UnsolicitedPieces,
    #[error("a prior wire operation failed or was cancelled")]
    Poisoned,
}
