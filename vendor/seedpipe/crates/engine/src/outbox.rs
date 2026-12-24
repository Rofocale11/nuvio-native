//! Per-peer outbox: priority lanes control > cancel > request > upload, drained by
//! the peer task in batches. The actor can retract requests that have not been
//! written yet, which costs nothing on the wire.

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use bytes::Bytes;
use seedpipe_types::{BlockKey, Gen};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Control messages (highest priority).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ctl {
    Interested(bool),
    Choke(bool),
    Have(u32),
    /// BEP 6 reject of a request we will not serve (echoes the request exactly).
    Reject {
        index: u32,
        begin: u32,
        len: u32,
    },
    KeepAlive,
    /// The peer's extension ids from its extended handshake (BEP 10): later
    /// extension messages use them. Not a message of its own.
    Extensions(seedpipe_wire::extended::PeerExtendedMessageIds),
    /// Answer a ut_metadata request for this piece (BEP 9).
    Metadata(u32),
}

/// A queued request: block, its piece generation, and its byte length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Req {
    pub key: BlockKey,
    pub generation: Gen,
    pub len: u32,
    /// For a reader's critical range: its payload skips the download limit's
    /// queue (`rate`).
    pub critical: bool,
}

/// A block we upload: the payload as zero-copy slices of a verified piece.
pub(crate) struct Upload {
    pub key: BlockKey,
    pub begin: u32,
    pub data: Vec<Bytes>,
    /// Payload bytes (the sum of `data`).
    pub len: u32,
    /// Its share of the engine's [`UploadBudget`], returned when it is dropped
    /// (written, cancelled, or the peer is gone).
    _pinned: Pinned,
}

/// Upload requests one peer may have queued, and their payload: a peer that asks
/// faster than it reads is refused beyond this rather than queued without bound.
pub(crate) const UPLOAD_QUEUE_MAX: usize = 32;
pub(crate) const UPLOAD_QUEUE_BYTES: u64 = 512 << 10;

/// Answers one peer may have waiting (every control message but a Have), and
/// cancels. It causes them (a reject per request, whatever we serve; cancels by
/// announcing a shorter queue), so one that asks without end and hardly reads
/// would queue them without bound. Far more than a client asks for at once
/// (libtorrent: 500). Haves do not count: they are ours, no more than the pieces
/// we get, and a slow reader is not to blame for them.
pub(crate) const ANSWER_QUEUE_MAX: usize = 2048;
const _: () = assert!(size_of::<Ctl>() <= 16);

/// Upload payload queued in every outbox of the engine. A queued block pins the
/// verified slabs it slices (as orphans once the piece is evicted), so the total
/// is capped: a quarter of the payload cap, at least one peer's queue.
pub(crate) struct UploadBudget {
    pinned: AtomicU64,
    cap: u64,
}

impl UploadBudget {
    pub fn new(cache_bytes: u64) -> Arc<Self> {
        Arc::new(Self {
            pinned: AtomicU64::new(0),
            cap: (cache_bytes / 4).max(UPLOAD_QUEUE_BYTES),
        })
    }

    /// Bytes queued for upload now.
    pub fn pinned(&self) -> u64 {
        self.pinned.load(Ordering::Relaxed)
    }

    fn reserve(self: &Arc<Self>, len: u32) -> Option<Pinned> {
        let len = u64::from(len);
        self.pinned
            .try_update(Ordering::AcqRel, Ordering::Acquire, |p| {
                (p + len <= self.cap).then_some(p + len)
            })
            .ok()?;
        Some(Pinned {
            budget: self.clone(),
            len,
        })
    }
}

struct Pinned {
    budget: Arc<UploadBudget>,
    len: u64,
}

impl Drop for Pinned {
    fn drop(&mut self) {
        self.budget.pinned.fetch_sub(self.len, Ordering::AcqRel);
    }
}

/// Why an upload was not queued.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// The same block is queued already: that copy answers the request.
    Duplicate,
    /// The peer's queue, or the engine's budget, is full.
    Full,
}

#[derive(Default)]
struct Lanes {
    control: VecDeque<Ctl>,
    /// Messages in `control` that [`is_answer`].
    answers: usize,
    cancels: VecDeque<Req>,
    requests: VecDeque<Req>,
    uploads: VecDeque<Upload>,
}

fn is_answer(msg: &Ctl) -> bool {
    !matches!(msg, Ctl::Have(_))
}

/// What one drain returns, in send order.
#[derive(Default)]
pub(crate) struct Batch {
    pub control: Vec<Ctl>,
    pub cancels: Vec<Req>,
    pub requests: Vec<Req>,
    pub uploads: Vec<Upload>,
}

impl Batch {
    pub fn is_empty(&self) -> bool {
        self.control.is_empty()
            && self.cancels.is_empty()
            && self.requests.is_empty()
            && self.uploads.is_empty()
    }
}

/// Messages coalesced into one write.
pub(crate) const BATCH_MAX: usize = 64;
/// Upload blocks per batch (each is up to 16 KiB of payload).
const UPLOADS_MAX: usize = 4;

#[derive(Default)]
pub(crate) struct Outbox {
    lanes: std::sync::Mutex<Lanes>,
    notify: Notify,
    /// Ends the peer's session.
    close: CancellationToken,
}

/// How a cancel was handled.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Dropped {
    /// The request was still queued: removed, nothing goes on the wire.
    Unsent,
    /// The request was written already: a Cancel is queued.
    OnWire,
}

impl Outbox {
    /// The outbox of the session that `close` ends.
    pub fn new(close: CancellationToken) -> Self {
        Self {
            close,
            ..Self::default()
        }
    }

    fn lanes(&self) -> std::sync::MutexGuard<'_, Lanes> {
        self.lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Queue a control message. A peer that let [`ANSWER_QUEUE_MAX`] answers pile
    /// up is closed instead: none may be left out (BEP 6 wants every request
    /// answered, a lost choke misleads it), nor may they grow further.
    pub fn control(&self, msg: Ctl) {
        let mut lanes = self.lanes();
        if is_answer(&msg) {
            if lanes.answers >= ANSWER_QUEUE_MAX {
                drop(lanes);
                return self.overrun();
            }
            lanes.answers += 1;
        }
        lanes.control.push_back(msg);
        drop(lanes);
        self.notify.notify_one();
    }

    /// End the session of a peer that hardly reads what it makes us send.
    fn overrun(&self) {
        if !self.close.is_cancelled() {
            tracing::debug!("peer dropped: too many answers or cancels wait for it");
            self.close.cancel();
        }
    }

    pub fn request(&self, req: Req) {
        self.lanes().requests.push_back(req);
        self.notify.notify_one();
    }

    /// Queue the block at `begin` of `key`'s piece, unless it is queued already
    /// or the peer's queue or the engine's `budget` is full.
    pub fn upload(
        &self,
        key: BlockKey,
        begin: u32,
        data: Vec<Bytes>,
        budget: &Arc<UploadBudget>,
    ) -> Result<(), Refused> {
        let len = data.iter().map(Bytes::len).sum::<usize>() as u32;
        let mut lanes = self.lanes();
        let same = |u: &Upload| u.key.piece == key.piece && u.begin == begin && u.len == len;
        if lanes.uploads.iter().any(same) {
            return Err(Refused::Duplicate);
        }
        let queued: u64 = lanes.uploads.iter().map(|u| u64::from(u.len)).sum();
        if lanes.uploads.len() >= UPLOAD_QUEUE_MAX || queued + u64::from(len) > UPLOAD_QUEUE_BYTES {
            return Err(Refused::Full);
        }
        let pinned = budget.reserve(len).ok_or(Refused::Full)?;
        lanes.uploads.push_back(Upload {
            key,
            begin,
            data,
            len,
            _pinned: pinned,
        });
        drop(lanes);
        self.notify.notify_one();
        Ok(())
    }

    /// Drop a request: free if unsent, otherwise send a Cancel. A peer that let
    /// [`ANSWER_QUEUE_MAX`] cancels pile up is closed instead.
    pub fn cancel(&self, key: BlockKey, len: u32, generation: Gen) -> Dropped {
        let mut lanes = self.lanes();
        if let Some(i) = lanes.requests.iter().position(|r| r.key == key) {
            lanes.requests.remove(i);
            return Dropped::Unsent;
        }
        if lanes.cancels.len() >= ANSWER_QUEUE_MAX {
            drop(lanes);
            self.overrun();
            return Dropped::OnWire;
        }
        lanes.cancels.push_back(Req {
            key,
            generation,
            len,
            critical: false,
        });
        drop(lanes);
        self.notify.notify_one();
        Dropped::OnWire
    }

    /// Remove a queued upload the peer cancelled. Returns true if it was queued.
    pub fn cancel_upload(&self, key: BlockKey) -> bool {
        let mut lanes = self.lanes();
        let before = lanes.uploads.len();
        lanes.uploads.retain(|u| u.key != key);
        before != lanes.uploads.len()
    }

    /// Drop every queued upload (we choked the peer).
    /// Returns `(index, begin, len)` of each dropped upload, so a fast peer can be
    /// sent a Reject for it.
    pub fn clear_uploads(&self) -> Vec<(u32, u32, u32)> {
        self.lanes()
            .uploads
            .drain(..)
            .map(|u| (u.key.piece.get(), u.begin, u.len))
            .collect()
    }

    /// Take back every request not written yet (the peer choked us: they must not
    /// go out to it).
    pub fn take_requests(&self) -> Vec<Req> {
        self.lanes().requests.drain(..).collect()
    }

    /// Take up to [`BATCH_MAX`] messages, highest lanes first.
    pub fn drain(&self) -> Batch {
        self.drain_lanes(UPLOADS_MAX)
    }

    /// Like [`Self::drain`], but leave uploads queued: for the writer while the
    /// upload limit holds a block back.
    pub fn drain_messages(&self) -> Batch {
        self.drain_lanes(0)
    }

    fn drain_lanes(&self, uploads_max: usize) -> Batch {
        let mut lanes = self.lanes();
        let mut room = BATCH_MAX;
        let mut take = |n: usize| {
            let k = n.min(room);
            room -= k;
            k
        };
        let c = take(lanes.control.len());
        let control: Vec<Ctl> = lanes.control.drain(..c).collect();
        lanes.answers -= control.iter().filter(|m| is_answer(m)).count();
        let c = take(lanes.cancels.len());
        let cancels = lanes.cancels.drain(..c).collect();
        let c = take(lanes.requests.len());
        let requests = lanes.requests.drain(..c).collect();
        let c = take(lanes.uploads.len().min(uploads_max));
        let uploads = lanes.uploads.drain(..c).collect();
        let more = !(lanes.control.is_empty()
            && lanes.cancels.is_empty()
            && lanes.requests.is_empty()
            && (uploads_max == 0 || lanes.uploads.is_empty()));
        drop(lanes);
        if more {
            self.notify.notify_one();
        }
        Batch {
            control,
            cancels,
            requests,
            uploads,
        }
    }

    /// Wake the writer, which re-checks every lane.
    pub fn wake(&self) {
        self.notify.notify_one();
    }

    pub async fn ready(&self) {
        self.notify.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(b: u16) -> Req {
        Req {
            key: BlockKey::new(0, b),
            generation: Gen(0),
            len: 16384,
            critical: false,
        }
    }

    #[test]
    fn outbox_priority_lanes() {
        let o = Outbox::default();
        o.request(req(1));
        o.control(Ctl::Interested(true));
        assert_eq!(
            o.cancel(BlockKey::new(0, 9), 16384, Gen(0)),
            Dropped::OnWire
        );
        let b = o.drain();
        assert_eq!(b.control, vec![Ctl::Interested(true)]);
        assert_eq!(b.cancels.len(), 1);
        assert_eq!(b.requests, vec![req(1)]);
    }

    #[test]
    fn a_peer_that_lets_answers_pile_up_is_closed() {
        let close = CancellationToken::new();
        let o = Outbox::new(close.clone());
        let reject = Ctl::Reject {
            index: 0,
            begin: 0,
            len: 16384,
        };
        for _ in 0..ANSWER_QUEUE_MAX {
            o.control(reject.clone());
        }
        // What it reads makes room again.
        assert_eq!(o.drain().control.len(), BATCH_MAX);
        for _ in 0..BATCH_MAX {
            o.control(reject.clone());
        }
        assert!(!close.is_cancelled());
        for _ in 0..3 {
            o.control(Ctl::Extensions(Default::default()));
        }
        assert!(close.is_cancelled());
        assert_eq!(o.lanes().control.len(), ANSWER_QUEUE_MAX);
    }

    /// The haves of a fast download pile up for a slow reader through no fault of
    /// its own, and leave it all its room for answers.
    #[test]
    fn haves_do_not_close_a_slow_peer() {
        let close = CancellationToken::new();
        let o = Outbox::new(close.clone());
        for i in 0..3 * ANSWER_QUEUE_MAX as u32 {
            o.control(Ctl::Have(i));
        }
        for _ in 0..ANSWER_QUEUE_MAX {
            o.control(Ctl::KeepAlive);
        }
        assert!(!close.is_cancelled());
        while !o.drain().is_empty() {}
        assert_eq!(o.lanes().answers, 0);
    }

    #[test]
    fn a_peer_that_lets_cancels_pile_up_is_closed() {
        let close = CancellationToken::new();
        let o = Outbox::new(close.clone());
        let cancel = || o.cancel(BlockKey::new(0, 1), 16384, Gen(0));
        for _ in 0..ANSWER_QUEUE_MAX {
            assert_eq!(cancel(), Dropped::OnWire);
        }
        assert!(!close.is_cancelled());
        cancel();
        assert!(close.is_cancelled());
        assert_eq!(o.lanes().cancels.len(), ANSWER_QUEUE_MAX);
    }

    #[test]
    fn unsent_request_is_retracted_for_free() {
        let o = Outbox::default();
        o.request(req(1));
        o.request(req(2));
        assert_eq!(
            o.cancel(BlockKey::new(0, 1), 16384, Gen(0)),
            Dropped::Unsent
        );
        assert_eq!(o.drain().requests, vec![req(2)]);
    }

    fn block(n: usize) -> Vec<Bytes> {
        vec![Bytes::from(vec![0u8; n])]
    }

    #[test]
    fn upload_queue_is_bounded_and_deduplicated() {
        let budget = UploadBudget::new(64 << 20);
        let o = Outbox::default();
        let key = |b: u16| BlockKey::new(1, b);
        let at = |b: u16| u32::from(b) * 16384;
        assert_eq!(o.upload(key(0), 0, block(16384), &budget), Ok(()));
        assert_eq!(
            o.upload(key(0), 0, block(16384), &budget),
            Err(Refused::Duplicate)
        );
        for b in 1..UPLOAD_QUEUE_MAX as u16 {
            assert_eq!(o.upload(key(b), at(b), block(16384), &budget), Ok(()));
        }
        assert_eq!(
            o.upload(key(40), at(40), block(16384), &budget),
            Err(Refused::Full)
        );
        assert_eq!(budget.pinned(), UPLOAD_QUEUE_BYTES);
        // Written (drained and dropped), cancelled or cleared: the budget comes back.
        drop(o.drain());
        assert!(o.cancel_upload(key(10)));
        assert_eq!(budget.pinned(), UPLOAD_QUEUE_BYTES - 5 * 16384);
        assert_eq!(o.clear_uploads().len(), UPLOAD_QUEUE_MAX - 5);
        assert_eq!(budget.pinned(), 0);

        // Bytes count too: 32 KiB blocks fill 512 KiB before 32 slots would.
        let o = Outbox::default();
        let big = |i: u32| o.upload(BlockKey::new(2, 0), i * 32768, block(32768), &budget);
        for i in 0..16 {
            assert_eq!(big(i), Ok(()));
        }
        assert_eq!(big(16), Err(Refused::Full));
    }

    #[test]
    fn the_upload_budget_is_engine_wide() {
        let budget = UploadBudget::new(0);
        let (a, b) = (Outbox::default(), Outbox::default());
        for i in 0..32u16 {
            let at = u32::from(i) * 16384;
            assert_eq!(
                a.upload(BlockKey::new(0, i), at, block(16384), &budget),
                Ok(())
            );
        }
        assert_eq!(
            b.upload(BlockKey::new(0, 0), 0, block(16384), &budget),
            Err(Refused::Full),
            "a second peer must not pin past the engine's cap"
        );
        drop(a);
        assert_eq!(budget.pinned(), 0, "a closed peer returns its share");
        assert_eq!(
            b.upload(BlockKey::new(0, 0), 0, block(16384), &budget),
            Ok(())
        );
    }

    /// While the upload limit holds the writer, it still takes the other lanes.
    #[test]
    fn drain_messages_leaves_uploads_queued() {
        let budget = UploadBudget::new(64 << 20);
        let o = Outbox::default();
        assert_eq!(
            o.upload(BlockKey::new(1, 0), 0, block(16384), &budget),
            Ok(())
        );
        o.request(req(1));
        o.control(Ctl::Have(3));
        let b = o.drain_messages();
        assert_eq!(b.control, vec![Ctl::Have(3)]);
        assert_eq!(b.requests, vec![req(1)]);
        assert!(b.uploads.is_empty());
        assert_eq!(o.drain().uploads.len(), 1);
    }

    #[test]
    fn batches_are_bounded() {
        let o = Outbox::default();
        for b in 0..100 {
            o.request(req(b));
        }
        assert_eq!(o.drain().requests.len(), BATCH_MAX);
        assert_eq!(o.drain().requests.len(), 100 - BATCH_MAX);
        assert!(o.drain().is_empty());
    }
}
