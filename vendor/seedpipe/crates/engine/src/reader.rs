//! A stream over one file's bytes (DESIGN §9). The hit path loads the verified piece
//! lock-free and yields zero-copy slices; a miss registers the task's waker and
//! re-checks before returning Pending, so a publish in between is never missed.

use std::{
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use bytes::Bytes;
use futures::Stream;
use seedpipe_sched::StreamError;
use seedpipe_store::TorrentShared;
use seedpipe_types::{FileIdx, Geometry, PieceIdx, ReaderId, SLAB_LEN, Tick};
use tokio::{sync::mpsc, time::Instant};

use seedpipe_types::Clock;

use crate::{EngineMetrics, StreamHealth, actor::ActorMsg, clock::MonoClock};

/// Position updates are sent on piece boundaries, at most this often.
const MOVED_EVERY: Duration = Duration::from_millis(50);

/// State shared between a reader and its torrent's actor.
pub(crate) struct ReaderState {
    /// The file, its torrent-offset end (exclusive), and when the reader opened.
    pub file: FileIdx,
    pub end: u64,
    pub opened: Tick,
    /// A prebuffer session (DESIGN §9): the engine holds the reader so the scheduler
    /// fetches ahead of a player that has not connected yet. Nothing polls it, so it
    /// never goes idle and is never paused; its lease ends it.
    pub prebuffer: bool,
    failed: Mutex<Option<StreamError>>,
    waker: Mutex<Option<Waker>>,
    /// Set when an event could not be sent (actor inbox full); the actor sweeps.
    pub moved_dirty: AtomicBool,
    /// Piece + 1 whose `ReaderWaiting` could not be sent (0 = none).
    pub waiting_dirty: AtomicU64,
    pub closed: AtomicBool,
    removed: AtomicBool,
    pub pos: AtomicU64,
    /// Clock tick of the last frame handed out while no poll has come since (the
    /// player is not reading); 0 while the reader is being polled or waits for data.
    pub idle_since: AtomicU64,
    /// The actor reported this reader Paused; the next poll resumes it.
    pub paused: AtomicBool,
    /// Clock tick since which the reader has waited for a piece (0 = not waiting).
    pub waiting_since: AtomicU64,
    /// Bytes handed to the player so far.
    pub served: AtomicU64,
    /// Clock tick when the reader last stopped waiting for a piece (0 = never).
    pub wait_ended: AtomicU64,
    /// Playback health verdict ([`StreamHealth`] as u8), its media rate (bytes/s,
    /// 0 = unknown) and the download rate it was judged at. Written by the actor.
    pub health: AtomicU8,
    pub needed_bps: AtomicU64,
    pub download_bps: AtomicU64,
    /// Readahead bytes the scheduler fetches and protects for this reader (0 = not
    /// planned yet). Written by the actor.
    pub window: AtomicU64,
    /// Prebuffer: clock tick the lease runs out (refreshed by status calls), and the
    /// deadline set when a player opened the same file elsewhere (0 = none).
    pub lease_until: AtomicU64,
    pub handoff_by: AtomicU64,
    /// Prebuffer: the seconds of media asked for (`f64` bits; 0 = none, NaN =
    /// Auto: one word, so the actor never reads half of a change), set by the
    /// caller, and the bytes last told to the scheduler
    /// (`Event::PrebufferTarget`), kept by the actor.
    pub prebuffer_secs: AtomicU64,
    pub prebuffer_sent: AtomicU64,
    /// The file's container probe is over, with or without a media rate.
    /// Written by the actor.
    pub media_probed: AtomicBool,
}

impl ReaderState {
    pub fn new(file: FileIdx, end: u64, opened: Tick, prebuffer: bool) -> Self {
        Self {
            file,
            end,
            opened,
            prebuffer,
            failed: Mutex::default(),
            waker: Mutex::default(),
            moved_dirty: AtomicBool::default(),
            waiting_dirty: AtomicU64::default(),
            closed: AtomicBool::default(),
            removed: AtomicBool::default(),
            pos: AtomicU64::default(),
            idle_since: AtomicU64::default(),
            paused: AtomicBool::default(),
            waiting_since: AtomicU64::default(),
            served: AtomicU64::default(),
            wait_ended: AtomicU64::default(),
            health: AtomicU8::default(),
            needed_bps: AtomicU64::default(),
            download_bps: AtomicU64::default(),
            window: AtomicU64::default(),
            lease_until: AtomicU64::default(),
            handoff_by: AtomicU64::default(),
            prebuffer_secs: AtomicU64::default(),
            prebuffer_sent: AtomicU64::default(),
            media_probed: AtomicBool::default(),
        }
    }

    pub fn health(&self) -> StreamHealth {
        StreamHealth::from_u8(self.health.load(Ordering::Relaxed))
    }

    /// The reader is over: closed by its owner or removed with the torrent.
    pub fn is_gone(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.removed.load(Ordering::Acquire)
    }

    fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Actor side: end the stream with `err` and wake the reader.
    pub fn fail(&self, err: StreamError) {
        *Self::lock(&self.failed) = Some(err);
        if let Some(w) = Self::lock(&self.waker).take() {
            w.wake();
        }
    }

    /// Actor side: the torrent is going away; end the stream with an error.
    pub fn remove(&self) {
        self.removed.store(true, Ordering::Release);
        if let Some(w) = Self::lock(&self.waker).take() {
            w.wake();
        }
    }

    fn failure(&self) -> Option<ReadError> {
        if self.removed.load(Ordering::Acquire) {
            return Some(ReadError::Removed);
        }
        Self::lock(&self.failed).map(ReadError::Stalled)
    }
}

/// Error ending a stream after its headers went out. The HTTP layer resets the
/// connection on it rather than ending the body cleanly.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("stream stalled: {0:?}")]
    Stalled(StreamError),
    #[error("the torrent was removed")]
    Removed,
}

/// Bytes `start..end` (torrent offsets) of one file, as a stream of frames of at
/// most 64 KiB.
pub struct FileReader {
    id: ReaderId,
    shared: Arc<TorrentShared>,
    geom: Arc<Geometry>,
    ctl: mpsc::Sender<ActorMsg>,
    state: Arc<ReaderState>,
    clock: Arc<MonoClock>,
    metrics: Arc<EngineMetrics>,
    pos: u64,
    end: u64,
    last_moved: Option<(u32, Instant)>,
    waiting: Option<PieceIdx>,
    registered: Option<(PieceIdx, Waker)>,
}

impl FileReader {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: ReaderId,
        shared: Arc<TorrentShared>,
        geom: Arc<Geometry>,
        ctl: mpsc::Sender<ActorMsg>,
        state: Arc<ReaderState>,
        clock: Arc<MonoClock>,
        metrics: Arc<EngineMetrics>,
        start: u64,
        end: u64,
    ) -> Self {
        state.pos.store(start, Ordering::Release);
        Self {
            id,
            shared,
            geom,
            ctl,
            state,
            clock,
            metrics,
            pos: start,
            end,
            last_moved: None,
            waiting: None,
            registered: None,
        }
    }

    pub fn id(&self) -> ReaderId {
        self.id
    }

    /// Torrent offset of the next byte this reader yields.
    pub fn position(&self) -> u64 {
        self.pos
    }

    pub fn remaining(&self) -> u64 {
        self.end - self.pos
    }

    fn send(&self, msg: ActorMsg) -> bool {
        self.ctl.try_send(msg).is_ok()
    }

    fn moved(&mut self, piece: u32) {
        self.state.pos.store(self.pos, Ordering::Release);
        let now = Instant::now();
        let due = match self.last_moved {
            None => true,
            Some((p, at)) => p != piece && now.duration_since(at) >= MOVED_EVERY,
        };
        if due {
            self.last_moved = Some((piece, now));
            let sent = self.send(ActorMsg::ReaderMoved {
                id: self.id,
                pos: self.pos,
            });
            if !sent {
                self.state.moved_dirty.store(true, Ordering::Release);
            }
        }
    }

    fn unregister(&mut self) {
        if let Some((p, w)) = self.registered.take() {
            self.shared.waiters().unregister(p, &w);
        }
    }

    /// Try to yield the next frame from verified memory.
    fn hit(&mut self, piece: PieceIdx) -> Option<Bytes> {
        let v = self.shared.get(piece)?;
        let start = self.geom.piece_range(piece).start;
        let off = (self.pos - start) as u32;
        let max = (self.end - self.pos).min(SLAB_LEN as u64) as u32;
        let frame = v.slice(off, max);
        if frame.is_empty() {
            return None;
        }
        Some(frame)
    }
}

impl Stream for FileReader {
    type Item = Result<Bytes, ReadError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        // Being polled: not idle. A reader the actor paused resumes with its position.
        this.state.idle_since.store(0, Ordering::Release);
        if this.state.paused.swap(false, Ordering::AcqRel) {
            this.state.pos.store(this.pos, Ordering::Release);
            if !this.send(ActorMsg::ReaderMoved {
                id: this.id,
                pos: this.pos,
            }) {
                this.state.moved_dirty.store(true, Ordering::Release);
            }
        }
        if let Some(err) = this.state.failure() {
            return Poll::Ready(Some(Err(err)));
        }
        if this.pos >= this.end {
            return Poll::Ready(None);
        }
        let Some(piece) = this.geom.piece_at(this.pos) else {
            return Poll::Ready(None);
        };
        for attempt in 0..2 {
            if let Some(frame) = this.hit(piece) {
                this.unregister();
                this.waiting = None;
                this.state.waiting_dirty.store(0, Ordering::Release);
                if this.state.waiting_since.swap(0, Ordering::AcqRel) != 0 {
                    this.state
                        .wait_ended
                        .store(this.clock.now().max(1), Ordering::Release);
                }
                let len = frame.len() as u64;
                if this.state.served.fetch_add(len, Ordering::Relaxed) == 0 {
                    let waited = this.clock.now().saturating_sub(this.state.opened);
                    this.metrics.stream_first_byte.observe_micros(waited);
                }
                this.metrics
                    .stream_served_bytes
                    .fetch_add(len, Ordering::Relaxed);
                this.pos += frame.len() as u64;
                this.moved(piece.get());
                // Until the next poll, the player holds the bytes: idle from now.
                this.state
                    .idle_since
                    .store(this.clock.now().max(1), Ordering::Release);
                return Poll::Ready(Some(Ok(frame)));
            }
            if attempt == 0 {
                // Register, then re-check (the publisher stores, then wakes).
                // Always register: a wake removes the entry, so `registered`
                // only says what to unregister later. If the piece was woken
                // for and then evicted before this poll, the entry is gone and
                // the scheduler forgot the wait: send ReaderWaiting again.
                // (The waker may differ from the last poll's, so ask the map.)
                let mut consumed = false;
                if let Some((p, w)) = this.registered.take() {
                    if p == piece && w.will_wake(cx.waker()) {
                        this.registered = Some((p, w));
                    } else {
                        let removed = this.shared.waiters().unregister(p, &w);
                        consumed = p == piece && !removed;
                    }
                }
                let inserted = this.shared.waiters().register(piece, cx.waker());
                if consumed || (inserted && this.registered.is_some()) {
                    this.waiting = None;
                }
                this.registered = Some((piece, cx.waker().clone()));
                *ReaderState::lock(&this.state.waker) = Some(cx.waker().clone());
                if let Some(err) = this.state.failure() {
                    return Poll::Ready(Some(Err(err)));
                }
            }
        }
        if this.state.waiting_since.load(Ordering::Acquire) == 0 {
            this.state
                .waiting_since
                .store(this.clock.now().max(1), Ordering::Release);
        }
        if this.waiting != Some(piece) {
            this.state.pos.store(this.pos, Ordering::Release);
            if this.send(ActorMsg::ReaderWaiting { id: this.id, piece }) {
                this.state.waiting_dirty.store(0, Ordering::Release);
            } else {
                // Inbox full: the actor sweeps this flag on its next turn.
                this.state
                    .waiting_dirty
                    .store(piece.get() as u64 + 1, Ordering::Release);
            }
            this.waiting = Some(piece);
        }
        Poll::Pending
    }
}

impl Drop for FileReader {
    fn drop(&mut self) {
        self.unregister();
        tracing::info!(
            stream = self.id.0,
            served = self.state.served.load(Ordering::Relaxed),
            "stream closed"
        );
        if !self.send(ActorMsg::ReaderClosed(self.id)) {
            self.state.closed.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use librqbit_sha1_wrapper::{ISha1, Sha1};
    use seedpipe_store::{PoolConfig, SlabPool, TorrentStore};
    use seedpipe_types::{Admit, BLOCK_LEN, Gen, ManualClock, PeerSlot, SlabBudget};

    use super::*;

    struct Flag(AtomicBool);
    impl std::task::Wake for Flag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    const P0: PieceIdx = PieceIdx(0);

    /// Reserve, fill, hash and publish `p`, as the actor would.
    fn download(store: &mut TorrentStore, p: PieceIdx, generation: Gen, data: &[u8]) {
        let piece = store.begin(p, generation).unwrap();
        store
            .budget()
            .try_reserve(piece.num_slabs(), Admit::Normal)
            .unwrap();
        for b in 0..piece.num_blocks() {
            let mut claim = piece.claim(b, piece.generation()).unwrap();
            let start = b as usize * BLOCK_LEN as usize;
            let len = claim.buf().len();
            claim.buf().copy_from_slice(&data[start..start + len]);
            assert!(claim.commit(PeerSlot(1)));
        }
        let mut h = Sha1::new();
        h.update(data);
        assert!(piece.finish_hash(&h.finish()).unwrap());
        store.publish(p, generation).unwrap();
    }

    fn waits(rx: &mut mpsc::Receiver<ActorMsg>) -> Vec<PieceIdx> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|m| match m {
                ActorMsg::ReaderWaiting { piece, .. } => Some(piece),
                _ => None,
            })
            .collect()
    }

    /// A wake consumes the reader's registration. If the piece is evicted
    /// before the reader polls again, that poll must register again and tell
    /// the scheduler again, or the next publish wakes nobody.
    #[test]
    fn a_piece_evicted_between_wake_and_poll_still_wakes_the_reader() {
        evicted_between_wake_and_poll(false);
    }

    /// As above, polled with a new waker after the eviction (another task or
    /// a combinator): the wait must be sent again all the same.
    #[test]
    fn a_new_waker_after_the_eviction_still_resends_the_wait() {
        evicted_between_wake_and_poll(true);
    }

    fn evicted_between_wake_and_poll(new_waker: bool) {
        let cfg = PoolConfig {
            cap_bytes: 8 << 20,
            hot_bytes: 1 << 20,
            ..PoolConfig::default()
        };
        let pool = SlabPool::new(cfg, Arc::new(ManualClock::new(0)));
        let len = SLAB_LEN;
        let geom = Arc::new(Geometry::new(len, &[u64::from(len)]).unwrap());
        let mut store = TorrentStore::new(&pool, &geom, Box::new(|_, _| {}));
        store.begin_turn();
        let (tx, mut rx) = mpsc::channel(16);
        let mut reader = FileReader::new(
            ReaderId(1),
            store.shared().clone(),
            geom,
            tx,
            Arc::new(ReaderState::new(FileIdx(0), u64::from(len), 1, false)),
            Arc::new(MonoClock::new()),
            Arc::new(EngineMetrics::default()),
            0,
            u64::from(len),
        );
        let flag = Arc::new(Flag(AtomicBool::new(false)));
        let waker = Waker::from(flag.clone());
        let mut cx = Context::from_waker(&waker);
        let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();

        assert!(Pin::new(&mut reader).poll_next(&mut cx).is_pending());
        assert_eq!(waits(&mut rx), [P0]);

        download(&mut store, P0, Gen(0), &data);
        assert!(flag.0.swap(false, Ordering::SeqCst), "publish wakes");
        assert!(store.shared().evict(P0));

        let flag2 = Arc::new(Flag(AtomicBool::new(false)));
        let waker2 = Waker::from(flag2.clone());
        let (flag, waker) = if new_waker {
            (flag2, waker2)
        } else {
            (flag, waker)
        };
        let mut cx = Context::from_waker(&waker);
        assert!(Pin::new(&mut reader).poll_next(&mut cx).is_pending());
        assert_eq!(
            waits(&mut rx),
            [P0],
            "the scheduler hears of the wait again"
        );
        assert!(Pin::new(&mut reader).poll_next(&mut cx).is_pending());
        assert!(waits(&mut rx).is_empty(), "a spurious poll sends nothing");

        download(&mut store, P0, Gen(1), &data);
        assert!(
            flag.0.load(Ordering::SeqCst),
            "the second publish wakes too"
        );
        let Poll::Ready(Some(Ok(frame))) = Pin::new(&mut reader).poll_next(&mut cx) else {
            panic!("the piece is readable");
        };
        assert_eq!(frame[..], data[..frame.len()]);
    }
}
