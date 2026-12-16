use std::time::Duration;

use librqbit_peer_protocol::Message;
use seedpipe_types::BLOCK_LEN;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::time::{Instant, timeout_at};

use crate::WireError;

pub(crate) const BUFFER_LEN: usize = 64 * 1024;
const PREFIX_LEN: usize = 4;
const OPCODE_END: usize = PREFIX_LEN + 1;
const PIECE_HEADER_LEN: usize = OPCODE_END + 8;
const PIECE_OPCODE: u8 = 7;
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PieceHeader {
    pub index: u32,
    pub begin: u32,
    pub len: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameHeader {
    KeepAlive,
    Control { opcode: u8, body_len: u32 },
    Piece(PieceHeader),
}

fn body_len(prefix: [u8; PREFIX_LEN]) -> Result<u32, WireError> {
    let len = u32::from_be_bytes(prefix);
    if len > (BUFFER_LEN - PREFIX_LEN) as u32 {
        return Err(WireError::FrameTooLarge(len));
    }
    Ok(len)
}

fn piece_len(body: u32) -> Result<u32, WireError> {
    let len = body.saturating_sub(9);
    if len == 0 || len > BLOCK_LEN {
        return Err(WireError::InvalidPiece(len));
    }
    Ok(len)
}

/// Parse the prefix and, for a piece, its two fields. Payload bytes can arrive later.
pub fn inspect_frame(input: &[u8]) -> Result<Option<FrameHeader>, WireError> {
    let [a, b, c, d, rest @ ..] = input else {
        return Ok(None);
    };
    let len = body_len([*a, *b, *c, *d])?;
    if len == 0 {
        return Ok(Some(FrameHeader::KeepAlive));
    }
    let Some((&opcode, body)) = rest.split_first() else {
        return Ok(None);
    };
    if opcode != PIECE_OPCODE {
        return Ok(Some(FrameHeader::Control {
            opcode,
            body_len: len,
        }));
    }
    let len = piece_len(len)?;
    let [a, b, c, d, e, f, g, h, ..] = body else {
        return Ok(None);
    };
    let index = u32::from_be_bytes([*a, *b, *c, *d]);
    let begin = u32::from_be_bytes([*e, *f, *g, *h]);
    if begin.checked_add(len).is_none() {
        return Err(WireError::InvalidFrame);
    }
    Ok(Some(FrameHeader::Piece(PieceHeader { index, begin, len })))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FastMessage {
    Suggest(u32),
    HaveAll,
    HaveNone,
    Reject { index: u32, begin: u32, length: u32 },
    AllowedFast(u32),
}

pub struct FastFrame {
    bytes: [u8; 17],
    len: usize,
}

impl AsRef<[u8]> for FastFrame {
    fn as_ref(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl FastMessage {
    pub fn encode(self) -> FastFrame {
        let mut bytes = [0; 17];
        let (opcode, len) = match self {
            Self::HaveAll => (14, 1),
            Self::HaveNone => (15, 1),
            Self::Suggest(index) | Self::AllowedFast(index) => {
                bytes[5..9].copy_from_slice(&index.to_be_bytes());
                (
                    if matches!(self, Self::Suggest(_)) {
                        13
                    } else {
                        17
                    },
                    5,
                )
            }
            Self::Reject {
                index,
                begin,
                length,
            } => {
                bytes[5..9].copy_from_slice(&index.to_be_bytes());
                bytes[9..13].copy_from_slice(&begin.to_be_bytes());
                bytes[13..17].copy_from_slice(&length.to_be_bytes());
                (16, 13)
            }
        };
        bytes[..4].copy_from_slice(&(len as u32).to_be_bytes());
        bytes[4] = opcode;
        FastFrame {
            bytes,
            len: PREFIX_LEN + len,
        }
    }
}

#[derive(Debug)]
pub enum Control<'a> {
    Base(Message<'a>),
    Fast(FastMessage),
    Port(u16),
    Unknown(u8),
}

/// Decode exactly one complete control frame. The leaf codec owns BEP 3 and BEP 10.
pub fn decode_control(input: &[u8]) -> Result<Control<'_>, WireError> {
    let (opcode, len) = match inspect_frame(input)? {
        Some(FrameHeader::KeepAlive) if input.len() == PREFIX_LEN => {
            return Ok(Control::Base(Message::KeepAlive));
        }
        Some(FrameHeader::Control { opcode, body_len }) => (opcode, body_len as usize),
        _ => return Err(WireError::InvalidFrame),
    };
    if input.len() != PREFIX_LEN + len {
        return Err(WireError::InvalidFrame);
    }
    let data = &input[OPCODE_END..];
    let fast = match (opcode, data) {
        (9, [a, b]) => return Ok(Control::Port(u16::from_be_bytes([*a, *b]))),
        (13 | 17, [a, b, c, d]) => {
            let piece = u32::from_be_bytes([*a, *b, *c, *d]);
            if opcode == 13 {
                FastMessage::Suggest(piece)
            } else {
                FastMessage::AllowedFast(piece)
            }
        }
        (14, []) => FastMessage::HaveAll,
        (15, []) => FastMessage::HaveNone,
        (16, [a, b, c, d, e, f, g, h, i, j, k, l]) => FastMessage::Reject {
            index: u32::from_be_bytes([*a, *b, *c, *d]),
            begin: u32::from_be_bytes([*e, *f, *g, *h]),
            length: u32::from_be_bytes([*i, *j, *k, *l]),
        },
        (9 | 13..=17, _) => return Err(WireError::InvalidFrame),
        (0..=6 | 8 | 20, _) => return Ok(Control::Base(Message::deserialize(input, &[])?.0)),
        _ => return Ok(Control::Unknown(opcode)),
    };
    Ok(Control::Fast(fast))
}

#[derive(Debug)]
pub enum Frame<'a> {
    Control(Control<'a>),
    Piece(PieceHeader),
}

enum State {
    Ready,
    Piece(PieceHeader, Instant),
    Poisoned,
}

pub struct FrameReader<R> {
    io: R,
    buffer: Box<[u8]>,
    start: usize,
    end: usize,
    state: State,
    frame_deadline: Option<Instant>,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(io: R) -> Self {
        Self {
            io,
            buffer: vec![0; BUFFER_LEN].into_boxed_slice(),
            start: 0,
            end: 0,
            state: State::Ready,
            frame_deadline: None,
        }
    }

    pub(crate) fn io_mut(&mut self) -> &mut R {
        &mut self.io
    }

    /// Put whole frames back in front of the buffered input, to be read again.
    /// False when they do not fit, or a piece payload is pending.
    pub(crate) fn unread(&mut self, frames: &[u8]) -> bool {
        let buffered = self.end - self.start;
        if !matches!(self.state, State::Ready) || frames.len() + buffered > self.buffer.len() {
            return false;
        }
        self.buffer.copy_within(self.start..self.end, frames.len());
        self.buffer[..frames.len()].copy_from_slice(frames);
        self.start = 0;
        self.end = frames.len() + buffered;
        self.frame_deadline = None;
        true
    }

    /// Swap the transport (e.g. for its read half) while keeping buffered bytes and
    /// any frame in progress.
    pub(crate) fn map_io<T>(self, f: impl FnOnce(R) -> T) -> FrameReader<T> {
        FrameReader {
            io: f(self.io),
            buffer: self.buffer,
            start: self.start,
            end: self.end,
            state: self.state,
            frame_deadline: self.frame_deadline,
        }
    }

    /// Read the next frame.
    ///
    /// Waiting for the first byte of a frame has no deadline, so a quiet peer is not an
    /// error here; callers apply their own idle and keep-alive policy. Once a frame has
    /// started, the rest of it (including a piece payload) must arrive within
    /// `MESSAGE_TIMEOUT`. Dropping this future is safe: buffered bytes are kept and a
    /// retried call resumes the same frame under the same deadline.
    pub async fn next(&mut self) -> Result<Frame<'_>, WireError> {
        match self.state {
            State::Ready => {}
            State::Piece(..) => return Err(WireError::PendingPiece),
            State::Poisoned => return Err(WireError::Poisoned),
        }
        let header = match self.read_frame().await {
            Ok(header) => header,
            Err(error) => {
                self.state = State::Poisoned;
                return Err(error);
            }
        };
        let len = match header {
            FrameHeader::Piece(header) => {
                self.start += PIECE_HEADER_LEN;
                self.state = State::Piece(
                    header,
                    self.frame_deadline.take().unwrap_or_else(Instant::now),
                );
                return Ok(Frame::Piece(header));
            }
            FrameHeader::KeepAlive => PREFIX_LEN,
            FrameHeader::Control { body_len, .. } => PREFIX_LEN + body_len as usize,
        };
        self.frame_deadline = None;
        let begin = self.start;
        self.start += len;
        match decode_control(&self.buffer[begin..begin + len]) {
            Ok(control) => Ok(Frame::Control(control)),
            Err(error) => {
                self.state = State::Poisoned;
                Err(error)
            }
        }
    }

    /// Buffer one complete header, plus the whole body for a control frame.
    async fn read_frame(&mut self) -> Result<FrameHeader, WireError> {
        if self.start == self.end {
            self.fill(1).await?;
        }
        let deadline = *self
            .frame_deadline
            .get_or_insert_with(|| Instant::now() + MESSAGE_TIMEOUT);
        let header = timeout_at(deadline, self.read_header())
            .await
            .map_err(|_| WireError::MessageTimeout)??;
        let len = match header {
            FrameHeader::Piece(_) => return Ok(header),
            FrameHeader::KeepAlive => PREFIX_LEN,
            FrameHeader::Control { body_len, .. } => PREFIX_LEN + body_len as usize,
        };
        timeout_at(deadline, self.fill(len))
            .await
            .map_err(|_| WireError::MessageTimeout)??;
        Ok(header)
    }

    /// Move the pending piece payload's deadline `by` later: time the caller spent
    /// waiting for its own reasons (a rate limit) before reading the payload is not
    /// the peer's delay. Does nothing when no piece is pending.
    pub fn defer_piece_deadline(&mut self, by: Duration) {
        if let State::Piece(_, deadline) = &mut self.state {
            *deadline += by;
        }
    }

    /// Drain buffered payload once, then read the remainder directly into the claim.
    pub async fn read_piece_into(&mut self, output: &mut [u8]) -> Result<(), WireError> {
        let (header, deadline) = match self.state {
            State::Ready => return Err(WireError::NoPendingPiece),
            State::Poisoned => return Err(WireError::Poisoned),
            State::Piece(header, deadline) => (header, deadline),
        };
        let expected = header.len as usize;
        if output.len() != expected {
            return Err(WireError::BufferLength {
                expected,
                actual: output.len(),
            });
        }
        // A cancelled payload read leaves a partial claim and an unknown stream position.
        self.state = State::Poisoned;
        if Instant::now() >= deadline {
            return Err(WireError::MessageTimeout);
        }
        let n = expected.min(self.end - self.start);
        output[..n].copy_from_slice(&self.buffer[self.start..self.start + n]);
        self.start += n;
        timeout_at(deadline, self.io.read_exact(&mut output[n..]))
            .await
            .map_err(|_| WireError::MessageTimeout)??;
        self.state = State::Ready;
        Ok(())
    }

    async fn read_header(&mut self) -> Result<FrameHeader, WireError> {
        self.fill(PREFIX_LEN).await?;
        let prefix = self.buffer[self.start..self.start + PREFIX_LEN]
            .try_into()
            .map_err(|_| WireError::InvalidFrame)?;
        let len = body_len(prefix)?;
        if len > 0 {
            self.fill(OPCODE_END).await?;
            if self.buffer[self.start + PREFIX_LEN] == PIECE_OPCODE {
                piece_len(len)?;
                self.fill(PIECE_HEADER_LEN).await?;
            }
        }
        inspect_frame(&self.buffer[self.start..self.end])?.ok_or(WireError::InvalidFrame)
    }

    async fn fill(&mut self, needed: usize) -> Result<(), WireError> {
        if self.end - self.start >= needed {
            return Ok(());
        }
        if self.buffer.len() - self.start < needed || self.start == self.end {
            self.buffer.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
        }
        while self.end - self.start < needed {
            let n = self.io.read(&mut self.buffer[self.end..]).await?;
            if n == 0 {
                return Err(WireError::Io(std::io::ErrorKind::UnexpectedEof.into()));
            }
            self.end += n;
        }
        Ok(())
    }
}
