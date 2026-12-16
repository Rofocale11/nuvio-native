use std::time::Duration;

use librqbit_peer_protocol::extended::{ExtendedMessage, PeerExtendedMessageIds};
use seedpipe_types::BLOCK_LEN;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf},
    time::timeout,
};

use crate::{
    Capabilities, Control, FastMessage, Frame, FrameReader, Handshake, Message, Role, WireError,
    frame::BUFFER_LEN, handshake,
};

const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Receive-side state shared by [`PeerConnection`] and [`PeerReader`].
struct Inbound {
    negotiated: Capabilities,
    extensions: PeerExtendedMessageIds,
    metadata_size: Option<u32>,
    /// The request queue the remote's extended handshake announced.
    reqq: Option<u32>,
    /// The listen port the remote's extended handshake announced (BEP 10 `p`).
    port: Option<u16>,
    unsolicited_pieces: u8,
}

impl Inbound {
    /// Check a received frame against what was negotiated and record what the remote's
    /// extended handshake announced. A later handshake changes only the keys it
    /// carries, and an id of 0 turns that extension off (BEP 10). An error poisons
    /// the connection.
    fn check(&mut self, frame: &Frame<'_>) -> Result<(), WireError> {
        match frame {
            Frame::Control(Control::Fast(_)) if !self.negotiated.fast => {
                Err(WireError::ExtensionNotNegotiated)
            }
            Frame::Control(Control::Base(Message::Extended(_))) if !self.negotiated.extended => {
                Err(WireError::ExtensionNotNegotiated)
            }
            Frame::Control(Control::Base(Message::Extended(ExtendedMessage::Handshake(hello)))) => {
                if let Some(id) = hello.m.ut_metadata {
                    self.extensions.ut_metadata = (id != 0).then_some(id);
                }
                if let Some(id) = hello.m.ut_pex {
                    self.extensions.ut_pex = (id != 0).then_some(id);
                }
                if let Some(size) = hello.metadata_size {
                    self.metadata_size = Some(size);
                }
                if let Some(reqq) = hello.reqq {
                    self.reqq = Some(reqq);
                }
                if let Some(port) = hello.port().filter(|&p| p != 0) {
                    self.port = Some(port);
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// Append the wire encoding of `message` to `out`.
pub(crate) fn encode(
    message: &Message<'_>,
    negotiated: Capabilities,
    extensions: PeerExtendedMessageIds,
    out: &mut Vec<u8>,
) -> Result<(), WireError> {
    if matches!(message, Message::Extended(_)) && !negotiated.extended {
        return Err(WireError::ExtensionNotNegotiated);
    }
    if matches!(message, Message::Piece(_)) {
        return Err(WireError::InvalidFrame);
    }
    let mut small = [0; 256];
    match message.serialize(&mut small, &|| extensions) {
        Ok(len) => out.extend_from_slice(&small[..len]),
        // Extended messages may report buffer exhaustion through their bencode writer.
        Err(_) if matches!(message, Message::Bitfield(_) | Message::Extended(_)) => {
            let mut large = vec![0; BUFFER_LEN];
            let len = message.serialize(&mut large, &|| extensions)?;
            out.extend_from_slice(&large[..len]);
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn piece_header(index: u32, begin: u32, len: usize) -> Result<[u8; 13], WireError> {
    let len = u32::try_from(len).unwrap_or(u32::MAX);
    if len == 0 || len > BLOCK_LEN || begin.checked_add(len).is_none() {
        return Err(WireError::InvalidPiece(len));
    }
    let mut header = [0u8; 13];
    header[..4].copy_from_slice(&(len + 9).to_be_bytes());
    header[4] = 7;
    header[5..9].copy_from_slice(&index.to_be_bytes());
    header[9..].copy_from_slice(&begin.to_be_bytes());
    Ok(header)
}

pub struct PeerConnection<S> {
    input: FrameReader<S>,
    remote: Handshake,
    inbound: Inbound,
    write_failed: bool,
    spoke: bool,
    encrypted: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin> PeerConnection<S> {
    pub async fn open(io: S, local: &Handshake, role: Role) -> Result<Self, WireError> {
        let (io, remote) = handshake(io, local, role).await?;
        Ok(Self::new(io, local, remote))
    }

    /// [`PeerConnection::open`] on an outbound connection that has carried our
    /// handshake already.
    #[cfg(feature = "mse")]
    pub(crate) async fn open_sent(io: S, local: &Handshake) -> Result<Self, WireError> {
        let (io, remote) = crate::handshake::handshake_sent(io, local).await?;
        Ok(Self {
            encrypted: true,
            ..Self::new(io, local, remote)
        })
    }

    /// Accept an inbound connection for whichever torrent `lookup` knows (by the
    /// info hash in the remote's handshake).
    pub async fn accept(
        io: S,
        lookup: impl FnOnce(crate::Id20) -> Option<Handshake>,
    ) -> Result<Self, WireError> {
        let (io, remote, local) = crate::handshake::handshake_inbound(io, lookup).await?;
        Ok(Self::new(io, &local, remote))
    }

    fn new(io: S, local: &Handshake, remote: Handshake) -> Self {
        Self {
            input: FrameReader::new(io),
            remote,
            inbound: Inbound {
                negotiated: local.capabilities.negotiate(remote.capabilities),
                extensions: PeerExtendedMessageIds::default(),
                metadata_size: None,
                reqq: None,
                port: None,
                unsolicited_pieces: 0,
            },
            write_failed: false,
            spoke: false,
            encrypted: false,
        }
    }

    pub fn remote(&self) -> Handshake {
        self.remote
    }
    pub fn capabilities(&self) -> Capabilities {
        self.inbound.negotiated
    }
    pub fn metadata_size(&self) -> Option<u32> {
        self.inbound.metadata_size
    }
    /// Whether [`PeerConnection::send`] was used: a bitfield may only be a
    /// connection's first message (BEP 3).
    pub fn spoke(&self) -> bool {
        self.spoke
    }

    /// Whether we dialled it and it completed an MSE exchange.
    pub fn dialled_encrypted(&self) -> bool {
        self.encrypted
    }

    /// Have [`PeerConnection::receive`] return `frames` again, ahead of
    /// everything not received yet. False when that is not possible.
    pub(crate) fn unread(&mut self, frames: &[u8]) -> bool {
        !self.write_failed && self.input.unread(frames)
    }

    pub fn supports_metadata(&self) -> bool {
        self.inbound.extensions.ut_metadata.is_some()
    }

    pub async fn receive(&mut self) -> Result<Frame<'_>, WireError> {
        if self.write_failed {
            return Err(WireError::Poisoned);
        }
        let frame = self.input.next().await?;
        if let Err(error) = self.inbound.check(&frame) {
            self.write_failed = true;
            return Err(error);
        }
        Ok(frame)
    }

    pub async fn read_piece_into(&mut self, output: &mut [u8]) -> Result<(), WireError> {
        if self.write_failed {
            return Err(WireError::Poisoned);
        }
        self.input.read_piece_into(output).await
    }

    /// Use when the peer's piece is outside the caller's outstanding block requests.
    pub async fn discard_unsolicited_piece(&mut self, scratch: &mut [u8]) -> Result<(), WireError> {
        if self.inbound.unsolicited_pieces >= 64 {
            self.write_failed = true;
            return Err(WireError::UnsolicitedPieces);
        }
        self.read_piece_into(scratch).await?;
        self.inbound.unsolicited_pieces += 1;
        Ok(())
    }

    pub async fn send(&mut self, message: &Message<'_>) -> Result<(), WireError> {
        if self.write_failed {
            return Err(WireError::Poisoned);
        }
        self.spoke = true;
        let mut out = Vec::with_capacity(64);
        encode(
            message,
            self.inbound.negotiated,
            self.inbound.extensions,
            &mut out,
        )?;
        write(&mut self.write_failed, self.input.io_mut(), &out, &[]).await
    }

    pub async fn send_fast(&mut self, message: FastMessage) -> Result<(), WireError> {
        if !self.inbound.negotiated.fast {
            return Err(WireError::ExtensionNotNegotiated);
        }
        write(
            &mut self.write_failed,
            self.input.io_mut(),
            message.encode().as_ref(),
            &[],
        )
        .await
    }

    pub async fn send_port(&mut self, port: u16) -> Result<(), WireError> {
        if !self.inbound.negotiated.dht {
            return Err(WireError::ExtensionNotNegotiated);
        }
        if port == 0 {
            return Err(WireError::InvalidFrame);
        }
        let [high, low] = port.to_be_bytes();
        let frame = [0, 0, 0, 3, 9, high, low];
        write(&mut self.write_failed, self.input.io_mut(), &frame, &[]).await
    }

    pub async fn send_piece(
        &mut self,
        index: u32,
        begin: u32,
        payload: &[u8],
    ) -> Result<(), WireError> {
        let header = piece_header(index, begin, payload.len())?;
        write(
            &mut self.write_failed,
            self.input.io_mut(),
            &header,
            payload,
        )
        .await
    }

    /// Split into independently usable read and write halves, keeping buffered input
    /// and what the remote's extended handshake announced so far. The writer keeps a
    /// snapshot of the remote's extension ids as of the split.
    pub fn into_split(self) -> (PeerReader<ReadHalf<S>>, PeerWriter<WriteHalf<S>>) {
        let negotiated = self.inbound.negotiated;
        let extensions = self.inbound.extensions;
        let mut write_half = None;
        let input = self.input.map_io(|io| {
            let (r, w) = tokio::io::split(io);
            write_half = Some(w);
            r
        });
        let poisoned = self.write_failed;
        (
            PeerReader {
                input,
                remote: self.remote,
                inbound: self.inbound,
                poisoned,
            },
            PeerWriter {
                io: write_half,
                negotiated,
                extensions,
                failed: poisoned,
            },
        )
    }
}

/// The receive half of a split [`PeerConnection`].
pub struct PeerReader<R> {
    input: FrameReader<R>,
    remote: Handshake,
    inbound: Inbound,
    poisoned: bool,
}

impl<R: AsyncRead + Unpin> PeerReader<R> {
    pub fn remote(&self) -> Handshake {
        self.remote
    }
    pub fn capabilities(&self) -> Capabilities {
        self.inbound.negotiated
    }

    /// The remote's extension ids as its extended handshakes so far left them
    /// (merged per key, 0 meaning off): what [`PeerWriter::set_extensions`] wants.
    pub fn extensions(&self) -> PeerExtendedMessageIds {
        self.inbound.extensions
    }

    /// The request queue size the remote announced, if it did.
    pub fn reqq(&self) -> Option<u32> {
        self.inbound.reqq
    }

    /// The listen port the remote announced (BEP 10 `p`, not 0), if it did.
    pub fn listen_port(&self) -> Option<u16> {
        self.inbound.port
    }

    /// Next frame. Cancel-safe while waiting; see [`FrameReader::next`].
    pub async fn receive(&mut self) -> Result<Frame<'_>, WireError> {
        if self.poisoned {
            return Err(WireError::Poisoned);
        }
        let frame = self.input.next().await?;
        if let Err(error) = self.inbound.check(&frame) {
            self.poisoned = true;
            return Err(error);
        }
        Ok(frame)
    }

    /// See [`FrameReader::defer_piece_deadline`].
    pub fn defer_piece_deadline(&mut self, by: Duration) {
        self.input.defer_piece_deadline(by);
    }

    /// Read the pending piece payload. Not cancel-safe: dropping it poisons the reader.
    pub async fn read_piece_into(&mut self, output: &mut [u8]) -> Result<(), WireError> {
        if self.poisoned {
            return Err(WireError::Poisoned);
        }
        self.input.read_piece_into(output).await
    }

    /// Discard a piece outside our outstanding requests (at most 64 per connection).
    pub async fn discard_unsolicited_piece(&mut self, scratch: &mut [u8]) -> Result<(), WireError> {
        if self.inbound.unsolicited_pieces >= 64 {
            self.poisoned = true;
            return Err(WireError::UnsolicitedPieces);
        }
        self.read_piece_into(scratch).await?;
        self.inbound.unsolicited_pieces += 1;
        Ok(())
    }

    /// Discard a piece we asked for but no longer want (a late duplicate or a stale
    /// generation). Does not count against the unsolicited limit.
    pub async fn discard_piece(&mut self, scratch: &mut [u8]) -> Result<(), WireError> {
        self.read_piece_into(scratch).await
    }
}

/// The send half of a split [`PeerConnection`]. Messages are encoded into a caller
/// buffer so a batch goes out in one write.
pub struct PeerWriter<W> {
    io: Option<W>,
    negotiated: Capabilities,
    extensions: PeerExtendedMessageIds,
    failed: bool,
}

impl<W: AsyncWrite + Unpin> PeerWriter<W> {
    pub fn capabilities(&self) -> Capabilities {
        self.negotiated
    }

    /// The remote's extension ids, from an extended handshake that arrived after
    /// the split ([`PeerReader::extensions`], not the raw `m` of one handshake):
    /// extension messages are encoded with them from now on.
    pub fn set_extensions(&mut self, extensions: PeerExtendedMessageIds) {
        self.extensions = extensions;
    }

    /// Append `message` (not Piece) to `out`.
    pub fn encode(&self, message: &Message<'_>, out: &mut Vec<u8>) -> Result<(), WireError> {
        encode(message, self.negotiated, self.extensions, out)
    }

    /// Append a BEP 6 message to `out`.
    pub fn encode_fast(&self, message: FastMessage, out: &mut Vec<u8>) -> Result<(), WireError> {
        if !self.negotiated.fast {
            return Err(WireError::ExtensionNotNegotiated);
        }
        out.extend_from_slice(message.encode().as_ref());
        Ok(())
    }

    /// Append a Piece header for a payload of `len` bytes; the payload goes in
    /// [`Self::write`]'s `payloads`, right after.
    pub fn encode_piece_header(
        &self,
        index: u32,
        begin: u32,
        len: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), WireError> {
        out.extend_from_slice(&piece_header(index, begin, len)?);
        Ok(())
    }

    /// Write `head`, then each payload, then flush, within 30 s. A failure or a
    /// cancelled write poisons the writer.
    pub async fn write(&mut self, head: &[u8], payloads: &[&[u8]]) -> Result<(), WireError> {
        if self.failed {
            return Err(WireError::Poisoned);
        }
        let Some(io) = self.io.as_mut() else {
            return Err(WireError::Poisoned);
        };
        self.failed = true;
        timeout(WRITE_TIMEOUT, async {
            io.write_all(head).await?;
            for p in payloads {
                io.write_all(p).await?;
            }
            io.flush().await
        })
        .await
        .map_err(|_| WireError::MessageTimeout)??;
        self.failed = false;
        Ok(())
    }

    /// Shut the write side down (best effort).
    pub async fn shutdown(&mut self) {
        if let Some(io) = self.io.as_mut() {
            let _ = timeout(Duration::from_secs(1), io.shutdown()).await;
        }
    }
}

async fn write<W: AsyncWrite + Unpin>(
    failed: &mut bool,
    io: &mut W,
    header: &[u8],
    payload: &[u8],
) -> Result<(), WireError> {
    if *failed {
        return Err(WireError::Poisoned);
    }
    *failed = true;
    timeout(WRITE_TIMEOUT, async {
        io.write_all(header).await?;
        io.write_all(payload).await?;
        io.flush().await
    })
    .await
    .map_err(|_| WireError::MessageTimeout)??;
    *failed = false;
    Ok(())
}
