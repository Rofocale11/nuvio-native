use std::{
    collections::VecDeque,
    future::Future,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use futures::{FutureExt, Stream, StreamExt, stream};
use librqbit_peer_protocol::{
    Message,
    extended::{
        ExtendedMessage, PeerExtendedMessageIds, handshake::ExtendedHandshake,
        ut_metadata::UtMetadata,
    },
};
use librqbit_sha1_wrapper::{ISha1, Sha1};
use seedpipe_types::BLOCK_LEN;
use tokio::{
    sync::mpsc,
    task::JoinSet,
    time::{interval, timeout},
};

use crate::{
    BoxConn, Capabilities, Control, Frame, Handshake, Id20, PeerConnection, Role, WireError,
    frame::BUFFER_LEN, peer::encode,
};

pub const MAX_METADATA_BYTES: u32 = 8 * 1024 * 1024;
const MAX_METADATA_PEERS: usize = 4;
/// Peers taken from the source ahead of a free session. The source's dials only
/// run while it is polled, so a lookup whose sessions are all busy keeps taking
/// peers: a dial left alone outlives its own timeouts.
const MAX_WAITING_PEERS: usize = 16;
/// Requests kept in flight to a peer that has already delivered a valid piece.
const PIPELINE_DEPTH: usize = 4;
const HEDGE_AFTER: Duration = Duration::from_millis(800);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(4);

/// How long the sessions may take to hand their connections back once the
/// metadata is complete. They only have to notice.
const HAND_BACK: Duration = Duration::from_millis(200);

/// The info bytes, and the peers still connected when they were complete.
pub type Fetched<G> = (Vec<u8>, Vec<(PeerConnection<BoxConn>, G)>);

#[derive(Debug, thiserror::Error)]
pub enum MetadataError {
    #[error("metadata size is outside the supported range: {0} bytes")]
    Size(u32),
    #[error("metadata piece {0} is out of range")]
    OutOfRange(u32),
    #[error("metadata piece {piece} has {actual} bytes, expected {expected}")]
    Length {
        piece: u32,
        actual: usize,
        expected: usize,
    },
    #[error("metadata download is incomplete")]
    Incomplete,
    #[error("metadata SHA-1 does not match the magnet info hash")]
    HashMismatch,
    #[error("no connected peer can provide metadata")]
    NoPeers,
    #[error("metadata fetch timed out")]
    Timeout,
}

pub struct MetadataAssembler {
    expected: Id20,
    bytes: Vec<u8>,
    received: Vec<bool>,
    remaining: usize,
}

enum WorkerEvent {
    Ready {
        peer: usize,
        size: u32,
        extension_handshake: Duration,
    },
    Piece(usize, u32, Vec<u8>),
    Closed(usize),
}

/// Retrieve raw BEP 9 info bytes from up to four connected transports.
pub async fn fetch_metadata(
    local: Handshake,
    transports: Vec<BoxConn>,
    limit: Duration,
) -> Result<Vec<u8>, MetadataError> {
    fetch_metadata_from(local, stream::iter(transports), limit).await
}

/// Start using a peer as soon as it connects, so discovery and metadata retrieval overlap.
pub async fn fetch_metadata_from(
    local: Handshake,
    transports: impl Stream<Item = BoxConn>,
    limit: Duration,
) -> Result<Vec<u8>, MetadataError> {
    let peers = transports.map(|io| async move {
        let connection = PeerConnection::open(io, &local, Role::Outbound).await;
        connection.ok().map(|connection| (connection, ()))
    });
    timeout(limit, fetch(local.info_hash, peers, Arc::new(|_| {})))
        .await
        .map_err(|_| MetadataError::Timeout)?
        .map(|(info, _)| info)
}

/// Fetch from peers whose handshake is done, reporting the peers they announce
/// through BEP 11 meanwhile. Each peer's guard is dropped when the fetch is done
/// with that peer, or returned with its connection: the peers still connected at
/// the end are ready to be used for data, what they said about their pieces and
/// choking still to be received.
pub async fn fetch_metadata_with_pex<G: Send + 'static>(
    info_hash: Id20,
    peers: impl Stream<Item = (PeerConnection<BoxConn>, G)>,
    limit: Duration,
    on_peer: impl Fn(SocketAddr) + Send + Sync + 'static,
) -> Result<Fetched<G>, MetadataError> {
    let peers = peers.map(|peer| std::future::ready(Some(peer)));
    timeout(limit, fetch(info_hash, peers, Arc::new(on_peer)))
        .await
        .map_err(|_| MetadataError::Timeout)?
}

/// Each of `peers` resolves to a handshaken connection, or `None` when the
/// handshake failed.
async fn fetch<G: Send + 'static>(
    info_hash: Id20,
    peers: impl Stream<
        Item = impl Future<Output = Option<(PeerConnection<BoxConn>, G)>> + Send + 'static,
    >,
    on_peer: Arc<dyn Fn(SocketAddr) + Send + Sync>,
) -> Result<Fetched<G>, MetadataError> {
    let (events, mut inbox) = mpsc::channel(MAX_METADATA_PEERS * 2);
    let mut workers = JoinSet::new();
    let mut requests = [const { None }; MAX_METADATA_PEERS];
    let mut running = [false; MAX_METADATA_PEERS];
    let mut source_done = false;
    let mut waiting = VecDeque::new();
    tokio::pin!(peers);
    let mut assembler = None::<MetadataAssembler>;
    let mut planner = None::<MetadataRequests>;
    let mut admitted_size = 0;
    let mut sizes = [None; MAX_METADATA_PEERS];
    let mut proven = [false; MAX_METADATA_PEERS];
    // Slots are reused, so a contributor is identified by its slot and the slot's epoch.
    let mut epochs = [0u64; MAX_METADATA_PEERS];
    let mut owners = Vec::<Option<(usize, u64)>>::new();
    let mut hash_failed = false;
    // After a mismatch with several contributors, retry from one suspect at a time so
    // the bad peer can be identified without discarding the honest ones.
    let mut suspects = VecDeque::<(usize, u64)>::new();
    let mut solo = None::<(usize, u64)>;
    let mut first_ready = true;
    let mut first_block = true;
    let mut wake = interval(Duration::from_millis(50));

    while !source_done || !waiting.is_empty() || running.iter().any(|&active| active) {
        while let Some(peer) = running.iter().position(|&active| !active)
            && let Some(opening) = waiting.pop_front()
        {
            tracing::trace!(target: "seedpipe::metadata_timing", stage = "peer_assigned", peer);
            let (sender, receive) = mpsc::channel(PIPELINE_DEPTH);
            requests[peer] = Some(sender);
            running[peer] = true;
            epochs[peer] += 1;
            let epoch = epochs[peer];
            let events = events.clone();
            let on_peer = on_peer.clone();
            workers.spawn(async move {
                let mut opened = opening.await;
                if let Some((connection, _)) = &mut opened {
                    let mut heard = Vec::new();
                    let session = metadata_worker(
                        peer,
                        connection,
                        receive,
                        &events,
                        on_peer.as_ref(),
                        &mut heard,
                    );
                    if session.await.is_err() || !connection.unread(&heard) {
                        opened = None;
                    }
                }
                let _ = events.send(WorkerEvent::Closed(peer)).await;
                (peer, epoch, opened)
            });
        }
        tokio::select! {
            _ = wake.tick() => {},
            result = workers.join_next(), if !workers.is_empty() => {
                if result.is_some_and(|r| r.is_err()) { return Err(MetadataError::NoPeers); }
            }
            next = peers.next(), if !source_done && waiting.len() < MAX_WAITING_PEERS => {
                match next {
                    Some(opening) => waiting.push_back(opening),
                    None => source_done = true,
                }
            }
            event = inbox.recv() => match event {
                Some(WorkerEvent::Ready { peer, size, extension_handshake }) => {
                    if size == 0 || size > MAX_METADATA_BYTES {
                        requests[peer] = None;
                    } else {
                        if std::mem::take(&mut first_ready) {
                            tracing::debug!(
                                target: "seedpipe::metadata_timing",
                                stage = "first_metadata_handshake",
                                peer,
                                extension_ms = extension_handshake.as_secs_f64() * 1_000.0,
                            );
                        }
                        sizes[peer] = Some(size);
                    }
                }
                Some(WorkerEvent::Piece(peer, piece, data)) => {
                    if sizes[peer] == Some(admitted_size)
                        && solo.is_none_or(|current| current == (peer, epochs[peer]))
                        && let (Some(assembler), Some(planner)) = (&mut assembler, &mut planner)
                    {
                        match assembler.insert(piece, &data) {
                            Ok(inserted) => {
                                proven[peer] |= inserted;
                                if inserted && let Some(owner) = owners.get_mut(piece as usize) {
                                    *owner = Some((peer, epochs[peer]));
                                }
                                if inserted && std::mem::take(&mut first_block) {
                                    tracing::debug!(target: "seedpipe::metadata_timing", stage = "first_metadata_block");
                                }
                                planner.complete(peer, piece);
                            }
                            Err(_) => {
                                planner.release(peer);
                                requests[peer] = None;
                                sizes[peer] = None;
                            }
                        }
                    }
                }
                Some(WorkerEvent::Closed(peer)) => {
                    tracing::trace!(target: "seedpipe::metadata_timing", stage = "peer_closed", peer);
                    requests[peer] = None;
                    sizes[peer] = None;
                    running[peer] = false;
                    proven[peer] = false;
                    if let Some(planner) = &mut planner { planner.release(peer); }
                }
                None => break,
            }
        }
        if assembler
            .as_ref()
            .is_some_and(MetadataAssembler::is_complete)
            && let Some(complete) = assembler.take()
        {
            match complete.finish() {
                Err(MetadataError::HashMismatch) => {
                    // Some contributor sent bad bytes or a false size.
                    tracing::debug!(target: "seedpipe::metadata_timing", stage = "hash_mismatch", size = admitted_size);
                    hash_failed = true;
                    let mut contributors = Vec::<((usize, u64), usize)>::new();
                    // A contributor that has since left may have been the bad one.
                    let mut departed = false;
                    for owner in owners.drain(..).flatten() {
                        if epochs[owner.0] != owner.1 {
                            departed = true;
                            continue;
                        }
                        match contributors.iter_mut().find(|(known, _)| *known == owner) {
                            Some((_, count)) => *count += 1,
                            None => contributors.push((owner, 1)),
                        }
                    }
                    let mut drop_peer = |(peer, _): (usize, u64)| {
                        requests[peer] = None;
                        sizes[peer] = None;
                        proven[peer] = false;
                    };
                    if let Some(current) = solo.take() {
                        // Every piece came from this suspect, so it is the bad peer.
                        suspects.retain(|suspect| *suspect != current);
                        drop_peer(current);
                    } else if contributors.len() <= 1 && !departed {
                        contributors
                            .into_iter()
                            .for_each(|(owner, _)| drop_peer(owner));
                    } else {
                        contributors.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
                        suspects = contributors.into_iter().map(|(owner, _)| owner).collect();
                    }
                    planner = None;
                    admitted_size = 0;
                }
                Err(error) => return Err(error),
                Ok(info) => {
                    // Peers dropped for what they sent have no request queue left.
                    let good = requests.each_ref().map(Option::is_some);
                    requests.fill(None);
                    drop(inbox);
                    let mut kept = Vec::new();
                    let _ = timeout(HAND_BACK, async {
                        while let Some(session) = workers.join_next().await {
                            if let Ok((peer, epoch, Some(opened))) = session
                                && good[peer]
                                && epochs[peer] == epoch
                            {
                                kept.push(opened);
                            }
                        }
                    })
                    .await;
                    kept.extend(waiting.into_iter().filter_map(|w| w.now_or_never()?));
                    return Ok((info, kept));
                }
            }
        }
        while let Some(&(peer, epoch)) = suspects.front()
            && (epochs[peer] != epoch || sizes[peer].is_none())
        {
            suspects.pop_front();
        }
        if suspects.front().copied() != solo {
            // The solo suspect changed or left: start a clean attempt.
            solo = suspects.front().copied();
            assembler = None;
            planner = None;
            admitted_size = 0;
        }
        if planner.is_none() || !sizes.contains(&Some(admitted_size)) {
            let size = match solo {
                Some((peer, _)) => sizes[peer],
                None => most_reported(&sizes),
            };
            // With nobody ready, what has arrived waits for a peer with the same size.
            if let Some(size) = size {
                let candidate = MetadataAssembler::new(info_hash, size)?;
                planner = Some(MetadataRequests::new(candidate.piece_count())?);
                owners = vec![None; candidate.piece_count() as usize];
                assembler = Some(candidate);
                admitted_size = size;
            }
        }
        // Peers advertising another size hold slots idle. Release them once the admitted
        // size has delivered data and more peers agree with it than with theirs, so one
        // lying peer that happened to be admitted first cannot evict an honest one.
        if solo.is_none()
            && (0..MAX_METADATA_PEERS)
                .any(|peer| proven[peer] && sizes[peer] == Some(admitted_size))
        {
            let reported = sizes;
            let votes = |size| {
                reported
                    .iter()
                    .filter(|other| **other == Some(size))
                    .count()
            };
            let admitted_votes = votes(admitted_size);
            for peer in 0..MAX_METADATA_PEERS {
                if let Some(size) = reported[peer]
                    && size != admitted_size
                    && votes(size) < admitted_votes
                {
                    requests[peer] = None;
                    sizes[peer] = None;
                }
            }
        }
        if let Some(planner) = &mut planner {
            for (peer, queue) in requests.iter_mut().enumerate() {
                if sizes[peer] == Some(admitted_size)
                    && solo.is_none_or(|(only, _)| only == peer)
                    && let Some(sender) = queue
                {
                    // Probe an unproven peer with one request before trusting it with more.
                    let limit = if proven[peer] { PIPELINE_DEPTH } else { 1 };
                    let now = tokio::time::Instant::now().into_std();
                    // Requests queued before a planner reset still occupy the channel, so
                    // never send more than it can hold; a send can then only fail when the
                    // worker has gone.
                    while planner.outstanding(peer) < limit && sender.capacity() > 0 {
                        let Some(piece) = planner.assign(peer, now) else {
                            break;
                        };
                        if sender.try_send(piece).is_err() {
                            planner.release(peer);
                            *queue = None;
                            break;
                        }
                    }
                }
            }
        }
    }
    Err(if hash_failed {
        MetadataError::HashMismatch
    } else {
        MetadataError::NoPeers
    })
}

/// The size most ready peers agree on; ties go to the earliest slot.
fn most_reported(sizes: &[Option<u32>]) -> Option<u32> {
    let mut best = None::<(usize, u32)>;
    for size in sizes.iter().flatten() {
        let votes = sizes.iter().filter(|other| **other == Some(*size)).count();
        if best.is_none_or(|(most, _)| votes > most) {
            best = Some((votes, *size));
        }
    }
    best.map(|(_, size)| size)
}

/// Note a frame about the peer's pieces, choking or interest, for whoever uses
/// the connection next.
fn note(frame: &Frame<'_>, heard: &mut Vec<u8>) -> Result<(), WireError> {
    if let Frame::Control(Control::Base(
        message @ (Message::Bitfield(_)
        | Message::Have(_)
        | Message::Choke
        | Message::Unchoke
        | Message::Interested
        | Message::NotInterested),
    )) = frame
        && heard.len() < BUFFER_LEN
    {
        encode(
            message,
            Capabilities::default(),
            PeerExtendedMessageIds::default(),
            heard,
        )?;
    }
    Ok(())
}

/// Serve metadata requests until the queue closes. `heard` gets what the peer said
/// meanwhile that matters after the metadata ([`note`]).
async fn metadata_worker(
    peer: usize,
    connection: &mut PeerConnection<BoxConn>,
    mut requests: mpsc::Receiver<u32>,
    events: &mpsc::Sender<WorkerEvent>,
    on_peer: &(dyn Fn(SocketAddr) + Send + Sync),
    heard: &mut Vec<u8>,
) -> Result<(), WireError> {
    let started = Instant::now();
    connection
        .send(&Message::Extended(ExtendedMessage::Handshake(
            ExtendedHandshake::new(),
        )))
        .await?;
    let mut scratch = [0; BLOCK_LEN as usize];
    let deadline = tokio::time::Instant::now() + RESPONSE_TIMEOUT;
    let size = loop {
        let frame = tokio::select! {
            biased;
            // Nothing is requested before the size is known: the fetch is over.
            _ = requests.recv() => return Ok(()),
            frame = tokio::time::timeout_at(deadline, connection.receive()) => frame,
        };
        let frame = frame.map_err(|_| WireError::MessageTimeout)??;
        note(&frame, heard)?;
        match frame {
            Frame::Control(Control::Base(Message::Extended(ExtendedMessage::Handshake(hello)))) => {
                if let Some(size) = hello
                    .metadata_size
                    .filter(|_| hello.m.ut_metadata.is_some_and(|id| id != 0))
                {
                    break size;
                }
            }
            Frame::Control(Control::Base(Message::Extended(ExtendedMessage::UtPex(pex)))) => {
                for peer in pex.added_peers().take(50) {
                    on_peer(peer.addr);
                }
            }
            Frame::Piece(header) => {
                connection
                    .discard_unsolicited_piece(&mut scratch[..header.len as usize])
                    .await?
            }
            _ => {}
        }
    };
    let extension_handshake = started.elapsed();
    if events
        .send(WorkerEvent::Ready {
            peer,
            size,
            extension_handshake,
        })
        .await
        .is_err()
    {
        return Ok(());
    }
    // Keep requests continuously in flight: the coordinator tops up this peer as soon
    // as a response arrives, rather than waiting for a whole batch to finish.
    let mut pending = Vec::<(u32, tokio::time::Instant)>::with_capacity(PIPELINE_DEPTH);
    // With nothing outstanding the peer may stay quiet; the overall fetch limit applies.
    let idle_deadline = tokio::time::Instant::now() + Duration::from_secs(24 * 60 * 60);
    loop {
        let deadline = pending
            .first()
            .map_or(idle_deadline, |&(_, sent)| sent + RESPONSE_TIMEOUT);
        let frame = tokio::select! {
            biased;
            piece = requests.recv() => {
                let Some(piece) = piece else { return Ok(()) };
                tracing::trace!(target: "seedpipe::metadata_timing", stage = "request_started", peer, piece);
                connection
                    .send(&Message::Extended(ExtendedMessage::UtMetadata(
                        UtMetadata::Request(piece),
                    )))
                    .await?;
                pending.push((piece, tokio::time::Instant::now()));
                continue;
            }
            frame = tokio::time::timeout_at(deadline, connection.receive()) => frame,
        };
        let frame = frame.map_err(|_| {
            tracing::trace!(target: "seedpipe::metadata_timing", stage = "request_timeout", peer);
            WireError::MessageTimeout
        })??;
        note(&frame, heard)?;
        match frame {
            Frame::Control(Control::Base(Message::Extended(ExtendedMessage::UtMetadata(
                UtMetadata::Data(data),
            )))) => {
                let piece = data.piece();
                let Some(index) = pending
                    .iter()
                    .position(|&(requested, _)| requested == piece)
                else {
                    continue;
                };
                let (_, sent) = pending.remove(index);
                tracing::trace!(
                    target: "seedpipe::metadata_timing",
                    stage = "response_received",
                    peer,
                    piece,
                    response_ms = sent.elapsed().as_secs_f64() * 1_000.0,
                );
                let mut bytes = vec![0; data.len()];
                data.copy_to_slice(&mut bytes);
                if events
                    .send(WorkerEvent::Piece(peer, piece, bytes))
                    .await
                    .is_err()
                {
                    return Ok(());
                }
            }
            Frame::Control(Control::Base(Message::Extended(ExtendedMessage::UtMetadata(
                UtMetadata::Reject(rejected),
            )))) if pending.iter().any(|&(piece, _)| piece == rejected) => {
                tracing::trace!(target: "seedpipe::metadata_timing", stage = "request_rejected", peer, piece = rejected);
                return Ok(());
            }
            Frame::Control(Control::Base(Message::Extended(ExtendedMessage::UtPex(pex)))) => {
                for peer in pex.added_peers().take(50) {
                    on_peer(peer.addr);
                }
            }
            Frame::Piece(header) => {
                connection
                    .discard_unsolicited_piece(&mut scratch[..header.len as usize])
                    .await?
            }
            _ => {}
        }
    }
}

impl MetadataAssembler {
    pub fn new(expected: Id20, length: u32) -> Result<Self, MetadataError> {
        if length == 0 || length > MAX_METADATA_BYTES {
            return Err(MetadataError::Size(length));
        }
        let pieces = length.div_ceil(BLOCK_LEN) as usize;
        Ok(Self {
            expected,
            bytes: vec![0; length as usize],
            received: vec![false; pieces],
            remaining: pieces,
        })
    }

    pub fn piece_count(&self) -> u32 {
        self.received.len() as u32
    }

    pub fn is_complete(&self) -> bool {
        self.remaining == 0
    }

    pub fn insert(&mut self, piece: u32, data: &[u8]) -> Result<bool, MetadataError> {
        let received = self
            .received
            .get_mut(piece as usize)
            .ok_or(MetadataError::OutOfRange(piece))?;
        let start = piece as usize * BLOCK_LEN as usize;
        let end = (start + BLOCK_LEN as usize).min(self.bytes.len());
        if data.len() != end - start {
            return Err(MetadataError::Length {
                piece,
                actual: data.len(),
                expected: end - start,
            });
        }
        if *received {
            return Ok(false);
        }
        self.bytes[start..end].copy_from_slice(data);
        *received = true;
        self.remaining -= 1;
        Ok(true)
    }

    pub fn finish(self) -> Result<Vec<u8>, MetadataError> {
        if !self.is_complete() {
            return Err(MetadataError::Incomplete);
        }
        let mut hash = Sha1::new();
        hash.update(&self.bytes);
        if hash.finish() != self.expected.0 {
            return Err(MetadataError::HashMismatch);
        }
        Ok(self.bytes)
    }
}

#[derive(Clone, Default)]
struct ChunkRequests {
    complete: bool,
    assignments: [Option<(usize, Instant)>; 2],
}

pub struct MetadataRequests {
    chunks: Vec<ChunkRequests>,
    pending: [[Option<usize>; PIPELINE_DEPTH]; MAX_METADATA_PEERS],
}

impl MetadataRequests {
    pub fn new(piece_count: u32) -> Result<Self, MetadataError> {
        if piece_count == 0 || piece_count > MAX_METADATA_BYTES.div_ceil(BLOCK_LEN) {
            return Err(MetadataError::Size(piece_count.saturating_mul(BLOCK_LEN)));
        }
        Ok(Self {
            chunks: vec![ChunkRequests::default(); piece_count as usize],
            pending: [[None; PIPELINE_DEPTH]; MAX_METADATA_PEERS],
        })
    }

    /// Give an idle peer new work first, then at most one hedge for slow work.
    pub fn next(&mut self, peer: usize, now: Instant) -> Option<u32> {
        if self.pending.get(peer)?.iter().any(Option::is_some) {
            return None;
        }
        self.assign(peer, now)
    }

    fn outstanding(&self, peer: usize) -> usize {
        self.pending[peer].iter().flatten().count()
    }

    fn assign(&mut self, peer: usize, now: Instant) -> Option<u32> {
        // A peer never holds both copies of a hedged piece.
        let active = self.pending[peer].iter_mut().find(|slot| slot.is_none())?;
        let (piece, slot) = self
            .chunks
            .iter()
            .position(|chunk| !chunk.complete && chunk.assignments == [None; 2])
            .map(|p| (p, 0))
            .or_else(|| {
                self.chunks.iter().enumerate().find_map(|(p, chunk)| {
                    if chunk.complete {
                        return None;
                    }
                    match chunk.assignments {
                        [Some((owner, sent)), None]
                            if owner != peer
                                && now.saturating_duration_since(sent) >= HEDGE_AFTER =>
                        {
                            Some((p, 1))
                        }
                        [None, Some((owner, sent))]
                            if owner != peer
                                && now.saturating_duration_since(sent) >= HEDGE_AFTER =>
                        {
                            Some((p, 0))
                        }
                        _ => None,
                    }
                })
            })?;
        self.chunks[piece].assignments[slot] = Some((peer, now));
        *active = Some(piece);
        Some(piece as u32)
    }

    pub fn complete(&mut self, peer: usize, piece: u32) -> bool {
        let piece = piece as usize;
        let Some(active) = self
            .pending
            .get_mut(peer)
            .and_then(|pending| pending.iter_mut().find(|slot| **slot == Some(piece)))
        else {
            return false;
        };
        *active = None;
        let chunk = &mut self.chunks[piece];
        if chunk.complete {
            return false;
        }
        chunk.complete = true;
        chunk.assignments = [None; 2];
        true
    }

    pub fn release(&mut self, peer: usize) {
        let Some(pending) = self.pending.get_mut(peer) else {
            return;
        };
        for piece in pending.iter_mut().filter_map(Option::take) {
            for slot in &mut self.chunks[piece].assignments {
                if slot.is_some_and(|(owner, _)| owner == peer) {
                    *slot = None;
                }
            }
        }
    }
}
