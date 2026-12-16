//! One connection, two loops (DESIGN §5, §7): a reader that moves piece payloads
//! straight from the socket into claimed slab memory, and a writer that drains the
//! outbox. Writing uploads never blocks reading. Everything the scheduler needs goes
//! to the actor as events.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::Duration,
};

use librqbit_bencode::ByteBuf;
use seedpipe_store::{ClaimError, PartialPiece, TorrentShared};
use seedpipe_types::{BLOCK_LEN, BitSet, BlockKey, Gen, Geometry, PeerSlot, PieceIdx};
use seedpipe_wire::{
    BoxConn, Control, FastMessage, Frame, Message, PeerConnection, PeerReader, PeerWriter, Request,
    WireError,
    extended::{ExtendedMessage, PeerExtendedMessageIds, ut_metadata::UtMetadata, ut_pex::UtPex},
};
use tokio::{
    io::{ReadHalf, WriteHalf},
    sync::mpsc,
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;

use crate::{
    actor::ActorMsg,
    ext::{self, Swarm},
    outbox::{Batch, Ctl, Outbox, Refused, UploadBudget},
};

/// How long to wait for the peer's bitfield before joining with an empty one.
const JOIN_WAIT: Duration = Duration::from_secs(3);
/// How long a bitfield waits for the peer's extended handshake, whose `reqq` the
/// scheduler takes at the join.
const HELLO_WAIT: Duration = Duration::from_millis(500);
const KEEPALIVE: Duration = Duration::from_secs(60);

/// What a peer task reports to its actor.
#[derive(Debug)]
pub(crate) enum PeerEv {
    Joined {
        has: BitSet,
        fast: bool,
        /// The request queue its extended handshake announced (0: unknown).
        reqq: u16,
        /// The listen port its extended handshake announced before the join
        /// (BEP 10 `p`; 0: none). One announced later is not used.
        listen: u16,
    },
    /// The peer advertised its request queue size after it joined.
    Reqq(u16),
    Have(u32),
    HaveAll,
    Choked,
    Unchoked,
    /// A request ended unanswered; `true` when the peer refused it (BEP 6
    /// Reject), `false` when it was dropped here.
    Rejected(BlockKey, bool),
    Block {
        key: BlockKey,
        generation: Gen,
        dup: bool,
    },
    /// Every Request up to and including this one is written.
    Sent(BlockKey),
    Interested(bool),
}

pub(crate) struct PeerCtx {
    pub slot: PeerSlot,
    pub epoch: u64,
    pub outbox: Arc<Outbox>,
    pub shared: Arc<TorrentShared>,
    pub geom: Arc<Geometry>,
    pub tx: mpsc::Sender<ActorMsg>,
    /// We unchoked this peer: serve its requests.
    pub unchoked: Arc<AtomicBool>,
    pub cancel: CancellationToken,
    pub counters: Arc<crate::actor::TorrentCounters>,
    /// The engine's cap on queued upload payload.
    pub uploads: Arc<UploadBudget>,
    /// Where the peer is: the address we dialed, or its inbound source address.
    pub addr: SocketAddr,
    pub outbound: bool,
    /// The torrent's swarm, for PEX and metadata (BEP 10).
    pub swarm: Arc<Swarm>,
    /// The engine's transfer rate limits.
    pub limits: Arc<crate::rate::RateLimits>,
}

/// Takes the session's address off the swarm's PEX list when the session ends,
/// however it ends.
struct Unlist<'a>(&'a PeerCtx);

impl Drop for Unlist<'_> {
    fn drop(&mut self) {
        self.0.swarm.unlist(self.0.epoch);
    }
}

/// Write `head` then `payloads`, giving up if `stop` fires (the writer is being torn
/// down; a cancelled write poisons it, which is fine then).
async fn write_or_stop(
    wr: &mut Writer,
    head: &[u8],
    payloads: &[&[u8]],
    stop: &CancellationToken,
) -> Result<bool, SessionError> {
    tokio::select! {
        biased;
        () = stop.cancelled() => Ok(false),
        r = wr.write(head, payloads) => r.map(|()| true).map_err(SessionError::from),
    }
}

type Reader = PeerReader<ReadHalf<BoxConn>>;
type Writer = PeerWriter<WriteHalf<BoxConn>>;

/// One written request: its generation, whether we cancelled it since, and
/// whether it is for a reader's critical range.
#[derive(Clone, Copy, Debug)]
struct Sent {
    generation: Gen,
    cancelled: bool,
    critical: bool,
}

/// Requests written to the peer and not answered yet. A key may have several
/// (a cancelled one, then a new one); the peer answers them in order.
#[derive(Default)]
struct Inflight {
    by_key: HashMap<BlockKey, VecDeque<Sent>>,
}

impl Inflight {
    fn push(&mut self, key: BlockKey, generation: Gen, critical: bool) {
        self.by_key.entry(key).or_default().push_back(Sent {
            generation,
            cancelled: false,
            critical,
        });
    }

    /// A Cancel for `key` was written: it applies to the oldest live request.
    fn cancel(&mut self, key: BlockKey) {
        if let Some(q) = self.by_key.get_mut(&key)
            && let Some(s) = q.iter_mut().find(|s| !s.cancelled)
        {
            s.cancelled = true;
        }
    }

    /// A piece for `key` arrived. It answers the oldest live request if there is one:
    /// a block's bytes are the same in every generation, so this is always correct,
    /// and a peer that honoured our Cancel never answers the cancelled one. Cancelled
    /// requests older than that one are dropped too, unless the peer will reject them
    /// (`fast`). With no live request, it is a cancelled one arriving late.
    fn take_for_piece(&mut self, key: BlockKey, fast: bool) -> Option<Sent> {
        let q = self.by_key.get_mut(&key)?;
        let s = match q.iter().position(|s| !s.cancelled) {
            Some(i) => {
                let s = q.remove(i);
                if !fast {
                    q.drain(..i);
                }
                s
            }
            None => q.pop_front(),
        };
        if q.is_empty() {
            self.by_key.remove(&key);
        }
        s
    }

    /// The peer rejected (BEP 6) the oldest request for `key`.
    fn pop(&mut self, key: BlockKey) -> Option<Sent> {
        let q = self.by_key.get_mut(&key)?;
        let s = q.pop_front();
        if q.is_empty() {
            self.by_key.remove(&key);
        }
        s
    }

    fn clear(&mut self) {
        self.by_key.clear();
    }
}

type SharedInflight = Arc<Mutex<Inflight>>;

fn lock(m: &Mutex<Inflight>) -> std::sync::MutexGuard<'_, Inflight> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug, thiserror::Error)]
enum SessionError {
    #[error(transparent)]
    Wire(#[from] WireError),
    #[error("the actor is gone")]
    ActorGone,
    #[error("protocol violation: {0}")]
    Protocol(&'static str),
}

async fn emit(ctx: &PeerCtx, ev: PeerEv) -> Result<(), SessionError> {
    ctx.tx
        .send(ActorMsg::Peer {
            slot: ctx.slot,
            epoch: ctx.epoch,
            ev,
        })
        .await
        .map_err(|_| SessionError::ActorGone)
}

pub(crate) async fn run(conn: PeerConnection<BoxConn>, ctx: PeerCtx) {
    let fast = conn.capabilities().fast;
    let spoke = conn.spoke();
    let (rd, mut wr) = conn.into_split();
    let inflight: SharedInflight = Arc::default();
    let peer_choking = AtomicBool::new(true);
    // Metadata requests read and not yet answered (bounded by `ext::METADATA_QUEUE`).
    let metadata_queued = AtomicU8::new(0);
    let _unlist = Unlist(&ctx);
    if ctx.outbound {
        ctx.swarm.list(ctx.epoch, ctx.addr);
    }
    // Either loop ending (error or cancel) stops the other at its next safe point.
    let stop = ctx.cancel.child_token();
    if let Err(e) = announce(&ctx, fast, spoke, &mut wr).await {
        tracing::debug!(slot = ctx.slot.0, error = %e, "peer announce failed");
        stop.cancel();
    }
    // Extensions the peer offered before this session (to a metadata lookup).
    if rd.extensions() != PeerExtendedMessageIds::default() {
        ctx.outbox.control(Ctl::Extensions(rd.extensions()));
    }
    let mut reader = ReadLoop {
        ctx: &ctx,
        fast,
        joined: false,
        join_by: Instant::now() + JOIN_WAIT,
        hello: !rd.capabilities().extended
            || rd.reqq().is_some()
            || rd.extensions() != PeerExtendedMessageIds::default(),
        reqq: reqq_of(rd.reqq()),
        listen: rd.listen_port().unwrap_or(0),
        pending: None,
        held_unchoke: false,
        held_interest: None,
        inflight: inflight.clone(),
        scratch: vec![0; BLOCK_LEN as usize].into_boxed_slice(),
        stop: &stop,
        peer_choking: &peer_choking,
        metadata_queued: &metadata_queued,
        last_pex: None,
    };
    let reading = async {
        let r = reader.run(rd).await;
        stop.cancel();
        r
    };
    let writing = async {
        let r = write_loop(
            &ctx,
            fast,
            &mut wr,
            &inflight,
            &stop,
            &peer_choking,
            &metadata_queued,
        )
        .await;
        stop.cancel();
        r
    };
    let (r, w) = tokio::join!(reading, writing);
    for e in [r.err(), w.err()].into_iter().flatten() {
        tracing::debug!(slot = ctx.slot.0, error = %e, "peer session ended");
    }
    wr.shutdown().await;
    let _ = ctx
        .tx
        .send(ActorMsg::PeerGone {
            slot: ctx.slot,
            epoch: ctx.epoch,
        })
        .await;
}

/// Our have state, before anything else: HaveAll / HaveNone for fast peers, else a
/// bitfield if we have any piece. On a connection that `spoke` already (a metadata
/// lookup's) it is too late for those: a Have per piece. Then our extended
/// handshake (BEP 10).
async fn announce(
    ctx: &PeerCtx,
    fast: bool,
    spoke: bool,
    wr: &mut Writer,
) -> Result<(), SessionError> {
    let n = ctx.geom.num_pieces();
    let have: Vec<bool> = (0..n).map(|p| ctx.shared.has(PieceIdx(p))).collect();
    let count = have.iter().filter(|&&h| h).count();
    let mut out = Vec::new();
    if spoke {
        for (i, _) in have.iter().enumerate().filter(|(_, h)| **h) {
            wr.encode(&Message::Have(i as u32), &mut out)?;
        }
    } else if fast && count == n as usize {
        wr.encode_fast(FastMessage::HaveAll, &mut out)?;
    } else if fast && count == 0 {
        wr.encode_fast(FastMessage::HaveNone, &mut out)?;
    } else if count > 0 {
        let mut bytes = vec![0u8; (n as usize).div_ceil(8)];
        for (i, h) in have.iter().enumerate() {
            if *h {
                bytes[i / 8] |= 0x80 >> (i % 8);
            }
        }
        wr.encode(&Message::Bitfield(ByteBuf(&bytes)), &mut out)?;
    }
    if wr.capabilities().extended {
        ctx.swarm.hello(&mut out);
    }
    if !out.is_empty() {
        wr.write(&out, &[]).await?;
    }
    Ok(())
}

/// Drain the outbox into the socket: control, cancels, requests, then uploads.
/// PEX goes out on its own timer once the peer's extended handshake offered it.
async fn write_loop(
    ctx: &PeerCtx,
    fast: bool,
    wr: &mut Writer,
    inflight: &SharedInflight,
    stop: &CancellationToken,
    peer_choking: &AtomicBool,
    metadata_queued: &AtomicU8,
) -> Result<(), SessionError> {
    let mut keepalive = Instant::now() + KEEPALIVE;
    let mut pex_at: Option<Instant> = None;
    // The peers this peer was told about over PEX.
    let mut told: HashSet<SocketAddr> = HashSet::new();
    let link = Link {
        ctx,
        fast,
        inflight,
        stop,
        peer_choking,
        metadata_queued,
    };
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => return Ok(()),
            () = ctx.outbox.ready() => {}
            () = sleep_until(keepalive) => {
                keepalive = Instant::now() + KEEPALIVE;
                ctx.outbox.control(Ctl::KeepAlive);
                continue;
            }
            () = async {
                match pex_at {
                    Some(at) => sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                pex_at = Some(Instant::now() + ext::PEX_EVERY);
                if let Some(pex) = ctx.swarm.pex(ctx.epoch, ctx.addr, &mut told) {
                    let message = Message::Extended(ExtendedMessage::UtPex(pex.as_borrowed()));
                    let mut out = Vec::new();
                    if wr.encode(&message, &mut out).is_ok()
                        && !write_or_stop(wr, &out, &[], stop).await?
                    {
                        return Ok(());
                    }
                }
                continue;
            }
        }
        let batch = ctx.outbox.drain();
        if batch.is_empty() {
            continue;
        }
        if !link.send_messages(wr, &batch, &mut pex_at).await? {
            return Ok(());
        }
        let mut drained = false;
        for up in &batch.uploads {
            let len: usize = up.data.iter().map(|b| b.len()).sum();
            // While the upload limit holds this block, the peer's other messages
            // (our requests, cancels, choke and have) still go out.
            let take = ctx.limits.upload.take(len, false);
            tokio::pin!(take);
            loop {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => return Ok(()),
                    () = &mut take => break,
                    () = ctx.outbox.ready() => {
                        drained = true;
                        let more = ctx.outbox.drain_messages();
                        if !link.send_messages(wr, &more, &mut pex_at).await? {
                            return Ok(());
                        }
                    }
                }
            }
            let mut head = Vec::with_capacity(13);
            wr.encode_piece_header(up.key.piece.get(), up.begin, len, &mut head)?;
            let parts: Vec<&[u8]> = up.data.iter().map(|b| &b[..]).collect();
            if !write_or_stop(wr, &head, &parts, stop).await? {
                return Ok(());
            }
            ctx.counters
                .bytes_sent
                .fetch_add(len as u64, Ordering::Relaxed);
            ctx.counters
                .engine
                .uploaded_bytes
                .fetch_add(len as u64, Ordering::Relaxed);
        }
        if drained {
            // A wakeup taken above may have been for uploads still queued.
            ctx.outbox.wake();
        }
    }
}

/// What the write loop needs to send a batch's messages.
struct Link<'a> {
    ctx: &'a PeerCtx,
    fast: bool,
    inflight: &'a SharedInflight,
    stop: &'a CancellationToken,
    peer_choking: &'a AtomicBool,
    metadata_queued: &'a AtomicU8,
}

impl Link<'_> {
    /// Write `batch`'s control, cancels and requests (not its uploads) in one
    /// write, and (re)arm or stop `pex_at` when the peer's extensions change.
    /// False if the loop was stopped.
    async fn send_messages(
        &self,
        wr: &mut Writer,
        batch: &Batch,
        pex_at: &mut Option<Instant>,
    ) -> Result<bool, SessionError> {
        let ctx = self.ctx;
        let mut out = Vec::with_capacity(64 * 17);
        for c in &batch.control {
            match *c {
                Ctl::Interested(true) => wr.encode(&Message::Interested, &mut out)?,
                Ctl::Interested(false) => wr.encode(&Message::NotInterested, &mut out)?,
                Ctl::Choke(true) => wr.encode(&Message::Choke, &mut out)?,
                Ctl::Choke(false) => wr.encode(&Message::Unchoke, &mut out)?,
                Ctl::Have(i) => wr.encode(&Message::Have(i), &mut out)?,
                Ctl::KeepAlive => wr.encode(&Message::KeepAlive, &mut out)?,
                Ctl::Extensions(ids) => {
                    wr.set_extensions(ids);
                    if ids.ut_pex.is_none() || ctx.swarm.private() {
                        *pex_at = None;
                    } else if pex_at.is_none() {
                        *pex_at = Some(Instant::now() + ext::PEX_FIRST);
                    }
                }
                Ctl::Metadata(piece) => {
                    self.metadata_queued.fetch_sub(1, Ordering::AcqRel);
                    // A peer that asks without offering ut_metadata cannot be answered.
                    let _ = wr.encode(&ctx.swarm.metadata(piece), &mut out);
                }
                Ctl::Reject { index, begin, len } => {
                    if self.fast {
                        wr.encode_fast(
                            FastMessage::Reject {
                                index,
                                begin,
                                length: len,
                            },
                            &mut out,
                        )?;
                    }
                }
            }
        }
        // A non-fast peer that chokes us drops requests silently: report the ones
        // drained after its Choke as rejected instead of writing them.
        let drop_requests = !self.fast && self.peer_choking.load(Ordering::Acquire);
        {
            let mut inf = lock(self.inflight);
            for c in &batch.cancels {
                wr.encode(&Message::Cancel(request_of(c.key, c.len)), &mut out)?;
                inf.cancel(c.key);
            }
            // Recorded before the write, so a fast answer always finds its entry.
            if !drop_requests {
                for q in &batch.requests {
                    wr.encode(&Message::Request(request_of(q.key, q.len)), &mut out)?;
                    inf.push(q.key, q.generation, q.critical);
                }
            }
        }
        if drop_requests {
            for q in &batch.requests {
                emit(ctx, PeerEv::Rejected(q.key, false)).await?;
            }
        }
        if !out.is_empty() && !write_or_stop(wr, &out, &[], self.stop).await? {
            return Ok(false);
        }
        if !drop_requests && let Some(last) = batch.requests.last() {
            emit(ctx, PeerEv::Sent(last.key)).await?;
        }
        Ok(true)
    }
}

struct ReadLoop<'a> {
    ctx: &'a PeerCtx,
    fast: bool,
    joined: bool,
    /// When to join with what we have, if nothing joined us before.
    join_by: Instant,
    /// The peer's extended handshake arrived, or none is coming (no BEP 10).
    hello: bool,
    /// The request queue it announced (0: unknown).
    reqq: u16,
    /// The listen port it announced before the join (0: none).
    listen: u16,
    /// Its bitfield (or HaveAll), held back until its extended handshake says
    /// how many requests it queues, at most [`HELLO_WAIT`].
    pending: Option<BitSet>,
    /// An unchoke held with `pending`, told after the join.
    held_unchoke: bool,
    /// Its interest held with `pending`, told after the join.
    held_interest: Option<bool>,
    inflight: SharedInflight,
    scratch: Box<[u8]>,
    stop: &'a CancellationToken,
    /// The peer chokes us (BEP 3 starts choked).
    peer_choking: &'a AtomicBool,
    metadata_queued: &'a AtomicU8,
    /// When the peer's last PEX message was taken.
    last_pex: Option<Instant>,
}

impl ReadLoop<'_> {
    /// Join the scheduler with `has`, or with the bitfield held back for the
    /// extended handshake.
    async fn join(&mut self, has: BitSet) -> Result<(), SessionError> {
        if !self.joined {
            self.joined = true;
            let has = self.pending.take().unwrap_or(has);
            emit(
                self.ctx,
                PeerEv::Joined {
                    has,
                    fast: self.fast,
                    reqq: self.reqq,
                    listen: self.listen,
                },
            )
            .await?;
            if std::mem::take(&mut self.held_unchoke) {
                emit(self.ctx, PeerEv::Unchoked).await?;
            }
            if let Some(on) = self.held_interest.take() {
                emit(self.ctx, PeerEv::Interested(on)).await?;
            }
        }
        Ok(())
    }

    /// The peer's have state arrived before it joined: join now, or hold it a
    /// moment for the extended handshake that should follow.
    async fn have_state(&mut self, has: BitSet) -> Result<(), SessionError> {
        if self.hello {
            return self.join(has).await;
        }
        let mut has = has;
        if let Some(before) = self.pending.take() {
            for i in before.iter_ones() {
                has.set(i, true);
            }
        }
        self.pending = Some(has);
        self.join_by = self.join_by.min(Instant::now() + HELLO_WAIT);
        Ok(())
    }

    /// Whether the join still waits for the extended handshake.
    fn awaiting_hello(&self) -> bool {
        !self.joined && !self.hello
    }

    /// Hold a state change that came before the join and the extended handshake,
    /// so the join can still wait for the `reqq` the handshake carries.
    fn hold(&mut self, ev: PeerEv) {
        let n = self.ctx.geom.num_pieces() as usize;
        match ev {
            PeerEv::Have(i) => {
                let has = self.pending.get_or_insert_with(|| BitSet::new(n));
                has.set(i as usize, true);
            }
            PeerEv::Unchoked => self.held_unchoke = true,
            PeerEv::Interested(on) => self.held_interest = Some(on),
            _ => return,
        }
        self.join_by = self.join_by.min(Instant::now() + HELLO_WAIT);
    }

    async fn run(&mut self, mut rd: Reader) -> Result<(), SessionError> {
        let n = self.ctx.geom.num_pieces() as usize;
        loop {
            // Cancellation is only taken here, between frames, so a block that was
            // committed is always reported.
            let frame = tokio::select! {
                biased;
                () = self.stop.cancelled() => return Ok(()),
                () = sleep_until(self.join_by), if !self.joined => {
                    self.join(BitSet::new(n)).await?;
                    continue;
                }
                frame = rd.receive() => frame?,
            };
            match frame {
                Frame::Piece(h) => {
                    let (index, begin, len) = (h.index, h.begin, h.len);
                    if !self.piece(&mut rd, index, begin, len).await? {
                        return Ok(());
                    }
                }
                Frame::Control(c) => {
                    let incoming = self.control(c)?;
                    let said = (rd.extensions(), rd.reqq());
                    for inc in incoming {
                        self.dispatch(inc, said).await?;
                    }
                }
            }
        }
    }

    /// Events from a control frame, owned so the frame's borrow ends here.
    fn control(&mut self, c: Control<'_>) -> Result<Vec<Incoming>, SessionError> {
        let n = self.ctx.geom.num_pieces();
        Ok(match c {
            Control::Base(m) => match m {
                Message::Choke => vec![Incoming::Choke],
                Message::Unchoke => {
                    self.peer_choking.store(false, Ordering::Release);
                    vec![Incoming::Ev(PeerEv::Unchoked)]
                }
                Message::Interested => vec![Incoming::Ev(PeerEv::Interested(true))],
                Message::NotInterested => vec![Incoming::Ev(PeerEv::Interested(false))],
                Message::Have(i) if i < n => vec![Incoming::Ev(PeerEv::Have(i))],
                Message::Have(_) => return Err(SessionError::Protocol("have out of range")),
                Message::Bitfield(b) => {
                    let bits = b.0;
                    if bits.len() != (n as usize).div_ceil(8) {
                        return Err(SessionError::Protocol("bitfield length"));
                    }
                    let mut has = BitSet::new(n as usize);
                    for i in 0..n as usize {
                        if bits[i / 8] & (0x80 >> (i % 8)) != 0 {
                            has.set(i, true);
                        }
                    }
                    vec![Incoming::Bitfield(has)]
                }
                Message::Request(r) => vec![Incoming::Request(r)],
                Message::Cancel(r) => vec![Incoming::Cancel(r)],
                Message::Extended(ExtendedMessage::Handshake(hello)) => vec![Incoming::Hello {
                    port: hello.port().filter(|&p| p != 0),
                }],
                Message::Extended(ExtendedMessage::UtPex(pex)) => {
                    let now = Instant::now();
                    let due = self
                        .last_pex
                        .is_none_or(|at| now.duration_since(at) >= ext::PEX_MIN_GAP);
                    if !due || self.ctx.swarm.private() {
                        return Ok(vec![]);
                    }
                    self.last_pex = Some(now);
                    vec![Incoming::Pex(pex_added(&pex))]
                }
                Message::Extended(ExtendedMessage::UtMetadata(UtMetadata::Request(piece))) => {
                    vec![Incoming::Metadata(piece)]
                }
                Message::KeepAlive | Message::Extended(_) | Message::Piece(_) => vec![],
            },
            Control::Fast(f) => match f {
                FastMessage::HaveAll => vec![Incoming::HaveAll],
                FastMessage::HaveNone => vec![Incoming::Bitfield(BitSet::new(n as usize))],
                FastMessage::Reject {
                    index,
                    begin,
                    length: _,
                } => {
                    let key = BlockKey::new(index, (begin / BLOCK_LEN) as u16);
                    // The answer to the oldest request for this key. A reject of one
                    // we cancelled only closes that request.
                    match lock(&self.inflight).pop(key) {
                        Some(s) if !s.cancelled => vec![Incoming::Ev(PeerEv::Rejected(key, true))],
                        _ => vec![],
                    }
                }
                FastMessage::Suggest(_) | FastMessage::AllowedFast(_) => vec![],
            },
            Control::Port(_) | Control::Unknown(_) => vec![],
        })
    }

    /// Act on one decoded frame. `said` is the peer's extension ids and `reqq` as
    /// the reader merged them, any extended handshake in this frame included.
    async fn dispatch(
        &mut self,
        inc: Incoming,
        said: (PeerExtendedMessageIds, Option<u32>),
    ) -> Result<(), SessionError> {
        let n = self.ctx.geom.num_pieces() as usize;
        match inc {
            Incoming::Bitfield(has) if !self.joined => self.have_state(has).await?,
            Incoming::Bitfield(has) => {
                for i in has.iter_ones() {
                    emit(self.ctx, PeerEv::Have(i as u32)).await?;
                }
            }
            Incoming::HaveAll if !self.joined => self.have_state(BitSet::full(n)).await?,
            Incoming::HaveAll => emit(self.ctx, PeerEv::HaveAll).await?,
            Incoming::Request(r) => self.serve(r),
            Incoming::Cancel(r) => {
                let key = BlockKey::new(r.index, (r.begin / BLOCK_LEN) as u16);
                // BEP 6: every request ends in a piece or a reject.
                if self.ctx.outbox.cancel_upload(key) && self.fast {
                    self.ctx.outbox.control(Ctl::Reject {
                        index: r.index,
                        begin: r.begin,
                        len: r.length,
                    });
                }
            }
            Incoming::Choke if self.awaiting_hello() => {
                // Nothing was asked of it yet; it starts choked anyway.
                self.peer_choking.store(true, Ordering::Release);
                self.held_unchoke = false;
            }
            Incoming::Choke => {
                self.peer_choking.store(true, Ordering::Release);
                self.join(BitSet::new(n)).await?;
                // Requests not written yet must not go out to a peer that chokes us.
                for q in self.ctx.outbox.take_requests() {
                    emit(self.ctx, PeerEv::Rejected(q.key, false)).await?;
                }
                if !self.fast {
                    // A non-fast peer drops every pending request on choke.
                    lock(&self.inflight).clear();
                }
                emit(self.ctx, PeerEv::Choked).await?;
            }
            Incoming::Ev(ev @ (PeerEv::Have(_) | PeerEv::Unchoked | PeerEv::Interested(_)))
                if self.awaiting_hello() =>
            {
                self.hold(ev)
            }
            Incoming::Ev(ev) => {
                self.join(BitSet::new(n)).await?;
                emit(self.ctx, ev).await?;
            }
            Incoming::Hello { port } => {
                // The ids as every handshake so far left them (BEP 10: a later one
                // changes only what it names, and 0 turns an extension off).
                self.ctx.outbox.control(Ctl::Extensions(said.0));
                self.hello = true;
                let reqq = reqq_of(said.1);
                if !self.joined {
                    self.reqq = reqq;
                    if let Some(port) = port {
                        self.listen = port;
                    }
                    if let Some(has) = self.pending.take() {
                        self.join(has).await?;
                    }
                } else if reqq != 0 && reqq != self.reqq {
                    // A handshake after the join (BEP 10 allows several).
                    self.reqq = reqq;
                    emit(self.ctx, PeerEv::Reqq(reqq)).await?;
                }
                if let Some(port) = port.filter(|_| !self.ctx.outbound) {
                    let at = SocketAddr::new(self.ctx.addr.ip(), port);
                    self.ctx.swarm.list(self.ctx.epoch, at);
                }
            }
            Incoming::Pex(peers) => self.ctx.swarm.learn(&peers),
            Incoming::Metadata(piece) => {
                let queued =
                    self.metadata_queued
                        .try_update(Ordering::AcqRel, Ordering::Acquire, |q| {
                            (q < ext::METADATA_QUEUE).then_some(q + 1)
                        });
                if queued.is_ok() {
                    self.ctx.outbox.control(Ctl::Metadata(piece));
                }
            }
        }
        Ok(())
    }

    /// Answer an upload request from verified memory, or reject it (fast peers).
    fn serve(&self, r: Request) {
        let p = PieceIdx(r.index);
        let ok_len = r.length > 0
            && r.length <= BLOCK_LEN
            && r.index < self.ctx.geom.num_pieces()
            && r.begin
                .checked_add(r.length)
                .is_some_and(|e| e <= self.ctx.geom.piece_size(p));
        let piece = if ok_len && self.ctx.unchoked.load(Ordering::Acquire) {
            self.ctx.shared.get(p)
        } else {
            None
        };
        let queued = piece.map(|v| {
            let mut data = Vec::new();
            let (mut off, end) = (r.begin, r.begin + r.length);
            while off < end {
                let chunk = v.slice(off, end - off);
                if chunk.is_empty() {
                    break;
                }
                off += chunk.len() as u32;
                data.push(chunk);
            }
            let key = BlockKey::new(r.index, (r.begin / BLOCK_LEN) as u16);
            self.ctx
                .outbox
                .upload(key, r.begin, data, &self.ctx.uploads)
        });
        match queued {
            // A repeated request: the queued copy answers it.
            Some(Ok(()) | Err(Refused::Duplicate)) => {}
            // Not served: not unchoked, no such piece, or too much queued.
            None | Some(Err(Refused::Full)) if self.fast => {
                self.ctx.outbox.control(Ctl::Reject {
                    index: r.index,
                    begin: r.begin,
                    len: r.length,
                });
            }
            None | Some(Err(Refused::Full)) => {}
        }
    }

    /// Wait for the download limit to let `len` payload bytes in. False if the
    /// loop was stopped meanwhile. The wait is ours, not the peer's, so it moves
    /// the payload's message deadline later by as much.
    async fn throttle(&self, rd: &mut Reader, len: u32, critical: bool) -> bool {
        let start = Instant::now();
        let passed = tokio::select! {
            biased;
            () = self.stop.cancelled() => false,
            () = self.ctx.limits.download.take(len as usize, critical) => true,
        };
        rd.defer_piece_deadline(start.elapsed());
        passed
    }

    /// A piece frame: read the payload into scratch, then claim the block and copy
    /// it in (the first copy to complete wins).
    /// Returns false if the loop was stopped mid-payload.
    async fn piece(
        &mut self,
        rd: &mut Reader,
        index: u32,
        begin: u32,
        len: u32,
    ) -> Result<bool, SessionError> {
        let n = self.ctx.geom.num_pieces();
        let aligned = begin.is_multiple_of(BLOCK_LEN) && index < n;
        let key = BlockKey::new(index, (begin / BLOCK_LEN) as u16);
        let expected = aligned.then(|| self.ctx.geom.block_size(key));
        let sent = if expected == Some(len) {
            lock(&self.inflight).take_for_piece(key, self.fast)
        } else {
            None
        };
        let Some(sent) = sent else {
            if !self.throttle(rd, len, false).await {
                return Ok(false);
            }
            rd.discard_unsolicited_piece(&mut self.scratch[..len as usize])
                .await?;
            return Ok(true);
        };
        let generation = sent.generation;
        self.join(BitSet::new(n as usize)).await?;
        // Read the payload first, claim the block only once it is all here. A claim
        // taken at the frame header would hold the block in Writing for as long as a
        // slow peer trickles the payload in (up to the 30 s message timeout), and
        // every faster copy meanwhile lands as a duplicate: one slow frame could hold
        // a critical block hostage. Now the first copy to complete wins.
        if !self.throttle(rd, len, sent.critical).await {
            return Ok(false);
        }
        let buf = &mut self.scratch[..len as usize];
        tokio::select! {
            biased;
            () = self.stop.cancelled() => return Ok(false),
            r = rd.read_piece_into(buf) => r?,
        }
        let partial = self
            .ctx
            .shared
            .partial(PieceIdx(index))
            .filter(|p| p.generation() == generation);
        let claim = match &partial {
            Some(p) => PartialPiece::claim(p, key.block, generation),
            None => Err(ClaimError::Stale),
        };
        let ev = match claim {
            Ok(mut claim) => {
                claim.buf().copy_from_slice(buf);
                claim.commit(self.ctx.slot);
                PeerEv::Block {
                    key,
                    generation,
                    dup: false,
                }
            }
            Err(ClaimError::NoMemory) => PeerEv::Rejected(key, false),
            Err(_) => PeerEv::Block {
                key,
                generation,
                dup: true,
            },
        };
        emit(self.ctx, ev).await?;
        Ok(true)
    }
}

/// A decoded control frame, owned.
enum Incoming {
    Ev(PeerEv),
    Choke,
    Bitfield(BitSet),
    HaveAll,
    Request(Request),
    Cancel(Request),
    /// The peer's extended handshake, with the port it listens on if it said.
    /// Its ids and `reqq` are read merged from the reader.
    Hello {
        port: Option<u16>,
    },
    /// Peers it named over PEX.
    /// Each with its BEP 11 flags.
    Pex(Vec<(SocketAddr, u8)>),
    /// A ut_metadata request for this piece.
    Metadata(u32),
}

/// A peer's announced request queue as the scheduler takes it (0: unknown).
fn reqq_of(reqq: Option<u32>) -> u16 {
    reqq.map_or(0, |r| u16::try_from(r).unwrap_or(u16::MAX))
}

fn request_of(key: BlockKey, len: u32) -> Request {
    Request {
        index: key.piece.get(),
        begin: key.block as u32 * BLOCK_LEN,
        length: len,
    }
}

/// BEP 11 `added.f`: the peer is a seed (or upload only).
pub(crate) const PEX_SEED: u8 = 0x02;
/// BEP 11 `added.f`: the sender connected to the peer (it is reachable).
pub(crate) const PEX_REACHABLE: u8 = 0x10;

/// The first 50 peers a PEX message adds, each with its BEP 11 flags.
fn pex_added(pex: &UtPex<ByteBuf<'_>>) -> Vec<(SocketAddr, u8)> {
    pex.added_peers()
        .take(50)
        .map(|p| (p.addr, p.flags))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pex_keeps_each_peers_flags() {
        // added: 10.0.0.1:6881 (flags 0x12: a seed, reachable) and
        // 10.0.0.2:6881 (0x01: prefers encryption).
        let mut msg = b"d5:added12:".to_vec();
        msg.extend_from_slice(&[10, 0, 0, 1, 0x1a, 0xe1, 10, 0, 0, 2, 0x1a, 0xe1]);
        msg.extend_from_slice(b"7:added.f2:\x12\x01e");
        let pex: UtPex<ByteBuf<'_>> = librqbit_bencode::from_bytes(&msg)
            .unwrap_or_else(|e| panic!("a valid PEX message: {e}"));
        let a = |last: u8| SocketAddr::from(([10, 0, 0, last], 6881));
        assert_eq!(pex_added(&pex), [(a(1), 0x12), (a(2), 0x01)]);
        assert_eq!(0x12 & PEX_SEED, PEX_SEED);
        assert_eq!(0x12 & PEX_REACHABLE, PEX_REACHABLE);
    }

    #[test]
    fn reject_of_cancelled_request_does_not_hit_the_live_one() {
        let k = BlockKey::new(3, 1);
        let mut inf = Inflight::default();
        inf.push(k, Gen(0), false);
        inf.cancel(k);
        inf.push(k, Gen(1), false);
        let first = inf.pop(k).unwrap_or_else(|| panic!("first request"));
        assert!(first.cancelled, "the reject closes the cancelled request");
        let second = inf.pop(k).unwrap_or_else(|| panic!("second request"));
        assert_eq!((second.generation, second.cancelled), (Gen(1), false));
        assert!(inf.pop(k).is_none());
    }
}
