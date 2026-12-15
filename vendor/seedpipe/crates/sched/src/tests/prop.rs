//! `prop_sched_store_model` (§13.2): random peers, blocks, hash results, readers,
//! clock, cap changes and store evictions against a simple store model and a
//! counting budget. After every step: `check_invariants` (I1–I8 and the internal
//! counters) plus the model's own checks of the commands.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use proptest::prelude::*;
use seedpipe_types::{
    BitSet, BlockKey, FileIdx, Gen, Geometry, PeerSlot, PieceIdx, ReaderId, SLAB_LEN, ticks,
};

use super::{Budget, KIB};
use crate::{Command, Event, MediaHints, SchedConfig, Scheduler};

#[derive(Clone, Debug)]
enum Op {
    Join {
        slot: u8,
        all: bool,
        mask: u64,
        fast: bool,
    },
    Leave(u8),
    Choke(u8),
    Unchoke(u8),
    Have {
        slot: u8,
        piece: u16,
    },
    Deliver {
        pick: u16,
        stale: bool,
    },
    Reject(u16),
    Sent(u16),
    Hash {
        pick: u16,
        ok: bool,
    },
    Open {
        id: u8,
        file: u8,
        frac: u16,
    },
    Move {
        id: u8,
        frac: u16,
    },
    Waiting(u8),
    Pause(u8),
    Close(u8),
    Evicted(u16),
    Cap(u8),
    Advance(u16),
    /// Give a peer a steady rate history (index into `RATES`) and latency.
    Rate {
        slot: u8,
        rate: u8,
        lat_ms: u16,
    },
    /// Mark a reader download-bound (the next replan may clear it).
    Bulk(u8),
}

/// Peer rates for `Op::Rate`, bytes/s: a trickle to a fast seeder.
const RATES: [f64; 7] = [8e3, 1e5, 2.5e5, 1e6, 2e6, 5e6, 25e6];

/// `op` plus random rate mixes and download-bound readers: the bandwidth-
/// relative slow rule and the head rescue get to act.
fn op_rates() -> impl Strategy<Value = Op> {
    prop_oneof![
        12 => op(),
        4 => (0u8..6, 0u8..RATES.len() as u8, 5u16..600).prop_map(|(slot, rate, lat_ms)| Op::Rate { slot, rate, lat_ms }),
        1 => (0u8..3).prop_map(Op::Bulk),
        2 => (0u8..3).prop_map(Op::Waiting),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0u8..6, any::<bool>(), any::<u64>(), any::<bool>()).prop_map(|(slot, all, mask, fast)| Op::Join { slot, all, mask, fast }),
        1 => (0u8..6).prop_map(Op::Leave),
        1 => (0u8..6).prop_map(Op::Choke),
        3 => (0u8..6).prop_map(Op::Unchoke),
        1 => (0u8..6, any::<u16>()).prop_map(|(slot, piece)| Op::Have { slot, piece }),
        14 => (any::<u16>(), prop::bool::weighted(0.05)).prop_map(|(pick, stale)| Op::Deliver { pick, stale }),
        1 => any::<u16>().prop_map(Op::Reject),
        2 => any::<u16>().prop_map(Op::Sent),
        5 => (any::<u16>(), prop::bool::weighted(0.85)).prop_map(|(pick, ok)| Op::Hash { pick, ok }),
        2 => (0u8..3, 0u8..2, any::<u16>()).prop_map(|(id, file, frac)| Op::Open { id, file, frac }),
        2 => (0u8..3, any::<u16>()).prop_map(|(id, frac)| Op::Move { id, frac }),
        1 => (0u8..3).prop_map(Op::Waiting),
        1 => (0u8..3).prop_map(Op::Pause),
        1 => (0u8..3).prop_map(Op::Close),
        1 => any::<u16>().prop_map(Op::Evicted),
        1 => (4u8..24).prop_map(Op::Cap),
        4 => (0u16..4000).prop_map(Op::Advance),
    ]
}

/// What the engine and store would know: requests outstanding per peer, hash jobs,
/// generations, filled blocks, evictable pieces.
#[derive(Default)]
struct Model {
    /// (slot, key, gen) -> cancelled
    reqs: BTreeMap<(u32, BlockKey, Gen), bool>,
    jobs: Vec<(PieceIdx, Gen, u32)>,
    generation: BTreeMap<u32, Gen>,
    filled: BTreeSet<(BlockKey, Gen)>,
    ok_verdict: BTreeSet<(u32, Gen)>,
    final_hash: BTreeSet<(u32, Gen)>,
    published: BTreeSet<u32>,
    evictable: BTreeSet<u32>,
    peers: BTreeMap<u32, (BitSet, bool)>,
    readers: BTreeMap<u8, (u32, bool)>,
}

impl Model {
    fn generation(&self, p: u32) -> Gen {
        self.generation.get(&p).copied().unwrap_or(Gen(0))
    }

    fn bump(&mut self, p: u32, to: Gen) -> Result<(), String> {
        let old = self.generation(p);
        if to <= old {
            return Err(format!("I6: piece {p} generation {old:?} -> {to:?}"));
        }
        self.generation.insert(p, to);
        self.published.remove(&p);
        self.evictable.remove(&p);
        Ok(())
    }

    fn drop_peer(&mut self, s: u32) {
        self.reqs.retain(|k, _| k.0 != s);
        self.peers.remove(&s);
    }

    /// Check the commands of one step and update the model.
    fn apply(
        &mut self,
        g: &Geometry,
        cmds: &[Command],
        failed: Option<(u32, Gen)>,
    ) -> Result<(), String> {
        for c in cmds {
            match c {
                Command::Request {
                    peer,
                    key,
                    generation,
                    ..
                } => {
                    let p = key.piece.0;
                    if *generation != self.generation(p) {
                        return Err(format!(
                            "request {key} with {generation:?}, piece is at {:?}",
                            self.generation(p)
                        ));
                    }
                    let Some((has, _)) = self.peers.get(&peer.0) else {
                        return Err(format!("request to unknown peer {}", peer.0));
                    };
                    if !has.get(p as usize) {
                        return Err(format!(
                            "I7: request {key} to peer {} that lacks it",
                            peer.0
                        ));
                    }
                    // A retry may replace an expired, cancelled request.
                    if self.reqs.insert((peer.0, *key, *generation), false) == Some(false) {
                        return Err(format!("I7: {key} requested twice from peer {}", peer.0));
                    }
                }
                Command::Retract { peer, key } => {
                    self.reqs
                        .retain(|k, cancelled| !(k.0 == peer.0 && k.1 == *key && !*cancelled));
                }
                Command::Cancel { peer, key } => {
                    for (k, cancelled) in self.reqs.iter_mut() {
                        if k.0 == peer.0 && k.1 == *key {
                            *cancelled = true;
                        }
                    }
                }
                Command::Hash {
                    piece,
                    generation,
                    to,
                    ..
                } => {
                    if *generation != self.generation(piece.0) {
                        return Err(format!("hash job for {piece} with stale {generation:?}"));
                    }
                    if self
                        .jobs
                        .iter()
                        .any(|j| j.0 == *piece && j.1 == *generation)
                    {
                        return Err(format!("two hash jobs in flight for {piece}"));
                    }
                    if *to == g.piece_size(*piece) {
                        self.final_hash.insert((piece.0, *generation));
                    }
                    self.jobs.push((*piece, *generation, *to));
                }
                Command::Publish { piece, generation } => {
                    if !self.ok_verdict.contains(&(piece.0, *generation))
                        || *generation != self.generation(piece.0)
                    {
                        return Err(format!(
                            "I2: publish {piece} {generation:?} without a good verdict"
                        ));
                    }
                    self.published.insert(piece.0);
                }
                Command::Reset {
                    piece,
                    new_generation,
                    ..
                } => {
                    let p = piece.0;
                    let cur = self.generation(p);
                    if self.final_hash.contains(&(p, cur)) && failed != Some((p, cur)) {
                        return Err(format!("I3: reset of hashing piece {p}"));
                    }
                    if self.published.contains(&p) {
                        return Err(format!("reset of published piece {p}"));
                    }
                    self.bump(p, *new_generation)?;
                }
                Command::Evict(piece) => {
                    let p = piece.0;
                    let cur = self.generation(p);
                    if self.final_hash.contains(&(p, cur)) && !self.published.contains(&p) {
                        return Err(format!("I3: evict of hashing piece {p}"));
                    }
                    if !self.published.contains(&p) {
                        return Err(format!("evict of unpublished piece {p}"));
                    }
                    self.bump(p, cur.next())?;
                }
                Command::MarkEvictable { piece, on } => {
                    if *on {
                        if !self.published.contains(&piece.0) {
                            return Err(format!("MarkEvictable on unpublished {piece}"));
                        }
                        self.evictable.insert(piece.0);
                    } else {
                        self.evictable.remove(&piece.0);
                    }
                }
                Command::Disconnect { peer, .. } => self.drop_peer(peer.0),
                Command::Fail { reader, .. } => {
                    self.readers.retain(|&k, _| k as u64 != reader.0);
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn pick<T: Clone>(v: &[T], i: u16) -> Option<T> {
    if v.is_empty() {
        None
    } else {
        v.get(i as usize % v.len()).cloned()
    }
}

/// `defaults`: the real critical span, keep-behind, window and pins, which dwarf
/// these caps (one reader's protection must still leave room to make progress);
/// otherwise all of them scaled down to the small pieces.
fn run(
    piece_len: u32,
    files: Vec<u64>,
    cap_pieces: u8,
    ops: Vec<Op>,
    defaults: bool,
) -> Result<(), TestCaseError> {
    let g = Arc::new(
        Geometry::new(piece_len, &files).map_err(|e| TestCaseError::reject(e.to_string()))?,
    );
    let base = if defaults {
        SchedConfig::default()
    } else {
        SchedConfig {
            critical_bytes: 64 * KIB,
            min_window: 128 * KIB,
            keep_behind: 64 * KIB,
            head_pin_bytes: 64 * KIB,
            tail_pin_bytes: 32 * KIB,
            dup_burst_bytes: 128 * KIB,
            ..SchedConfig::default()
        }
    };
    let cfg = SchedConfig {
        cap_bytes: cap_pieces as u64 * piece_len as u64,
        stall_ladder: [
            ticks::secs(1),
            ticks::secs(3),
            ticks::secs(10),
            ticks::secs(30),
        ],
        ..base
    };
    let mut s = Scheduler::new(g.clone(), cfg);
    let mut b = Budget::new(s.cap_bytes(), piece_len as u64);
    let mut m = Model::default();
    let mut now = ticks::secs(1000);
    let n = g.num_pieces() as usize;
    // Slabs over a lowered cap that were reserved before it was lowered.
    let mut grace = 0u32;
    for (step, op) in ops.into_iter().enumerate() {
        let mut failed = None;
        let ev = match op {
            Op::Join {
                slot,
                all,
                mask,
                fast,
            } => {
                let has = if all {
                    BitSet::full(n)
                } else {
                    let mut h = BitSet::new(n);
                    for i in 0..n {
                        h.set(
                            i,
                            (mask >> (i % 64)) & 1 == 1 || (mask >> ((i * 7) % 64)) & 1 == 1,
                        );
                    }
                    h
                };
                m.drop_peer(slot as u32);
                m.peers.insert(slot as u32, (has.clone(), fast));
                Event::PeerJoined {
                    peer: PeerSlot(slot as u32),
                    has,
                    fast,
                    reqq: 64,
                    origin: std::net::SocketAddr::from(([10, 0, 0, slot], 6881)),
                }
            }
            Op::Leave(slot) => {
                m.drop_peer(slot as u32);
                Event::PeerLeft(PeerSlot(slot as u32))
            }
            Op::Choke(slot) => {
                if m.peers.get(&(slot as u32)).is_some_and(|p| !p.1) {
                    m.reqs.retain(|k, _| k.0 != slot as u32);
                }
                Event::Choked(PeerSlot(slot as u32))
            }
            Op::Unchoke(slot) => Event::Unchoked(PeerSlot(slot as u32)),
            Op::Have { slot, piece } => {
                let p = piece as usize % n;
                if let Some(e) = m.peers.get_mut(&(slot as u32)) {
                    e.0.set(p, true);
                }
                Event::Have {
                    peer: PeerSlot(slot as u32),
                    piece: PieceIdx(p as u32),
                }
            }
            Op::Deliver { pick: i, stale } => {
                let keys: Vec<(u32, BlockKey, Gen)> = m.reqs.keys().copied().collect();
                let Some((slot, key, generation)) = pick(&keys, i) else {
                    continue;
                };
                m.reqs.remove(&(slot, key, generation));
                // The store's claim: a block already filled in this generation, or of
                // an old generation, is a duplicate.
                let current = generation == m.generation(key.piece.0);
                let dup = !current || !m.filled.insert((key, generation));
                let generation = if stale {
                    Gen(generation.0.wrapping_sub(1))
                } else {
                    generation
                };
                Event::BlockDone {
                    peer: PeerSlot(slot),
                    key,
                    generation,
                    dup: dup || stale,
                }
            }
            Op::Reject(i) => {
                let keys: Vec<(u32, BlockKey, Gen)> = m.reqs.keys().copied().collect();
                let Some((slot, key, _)) = pick(&keys, i) else {
                    continue;
                };
                if !m.peers.get(&slot).is_some_and(|p| p.1) {
                    continue;
                }
                // A reject names only the block; peers answer in order, so it is
                // for the oldest request of that block (the lowest generation).
                let Some(&oldest) = m.reqs.keys().find(|k| k.0 == slot && k.1 == key) else {
                    continue;
                };
                m.reqs.remove(&oldest);
                Event::Rejected {
                    peer: PeerSlot(slot),
                    key,
                    refused: true,
                }
            }
            Op::Sent(i) => {
                let keys: Vec<(u32, BlockKey, Gen)> = m.reqs.keys().copied().collect();
                let Some((slot, key, _)) = pick(&keys, i) else {
                    continue;
                };
                Event::Sent {
                    peer: PeerSlot(slot),
                    key,
                }
            }
            Op::Hash { pick: i, ok } => {
                if m.jobs.is_empty() {
                    continue;
                }
                let (piece, generation, to) = m.jobs.remove(i as usize % m.jobs.len());
                let final_job = to == g.piece_size(piece);
                let verdict = final_job.then_some(ok);
                if verdict == Some(true) {
                    m.ok_verdict.insert((piece.0, generation));
                }
                if verdict == Some(false) {
                    failed = Some((piece.0, generation));
                }
                Event::HashProgress {
                    piece,
                    generation,
                    upto: to,
                    verdict,
                }
            }
            Op::Open { id, file, frac } => {
                let f = file as usize % files.len();
                let span = g.file_span(FileIdx(f as u32)).unwrap_or_default();
                let pos = span.start + span.len() * frac as u64 / u16::MAX as u64;
                m.readers.insert(id, (f as u32, true));
                Event::ReaderOpen {
                    id: ReaderId(id as u64),
                    file: FileIdx(f as u32),
                    pos,
                    // A third of the opens are closed ranges (`range_end`).
                    end: (frac % 3 == 0).then(|| {
                        (pos + 1 + frac as u64 * 7919 % (span.len() / 8 + 1)).min(span.end)
                    }),
                    hints: MediaHints::default(),
                }
            }
            Op::Move { id, frac } => {
                let Some(&(f, _)) = m.readers.get(&id) else {
                    continue;
                };
                let span = g.file_span(FileIdx(f)).unwrap_or_default();
                let pos = span.start + span.len() * frac as u64 / u16::MAX as u64;
                Event::ReaderMoved {
                    id: ReaderId(id as u64),
                    pos,
                }
            }
            Op::Waiting(id) => {
                let Some(&(f, _)) = m.readers.get(&id) else {
                    continue;
                };
                let span = g.file_span(FileIdx(f)).unwrap_or_default();
                let Some(piece) = g.piece_at(span.start) else {
                    continue;
                };
                Event::ReaderWaiting {
                    id: ReaderId(id as u64),
                    piece,
                }
            }
            Op::Pause(id) => Event::ReaderPaused(ReaderId(id as u64)),
            Op::Close(id) => {
                m.readers.remove(&id);
                Event::ReaderClosed(ReaderId(id as u64))
            }
            Op::Evicted(i) => {
                let ev: Vec<u32> = m.evictable.iter().copied().collect();
                let Some(p) = pick(&ev, i) else { continue };
                let cur = m.generation(p);
                m.bump(p, cur.next()).map_err(TestCaseError::fail)?;
                Event::Evicted(PieceIdx(p))
            }
            Op::Cap(pieces) => {
                let bytes = pieces as u64 * piece_len as u64;
                b.cap = (bytes.max(4 * piece_len as u64) / SLAB_LEN as u64) as u32;
                grace = grace.max(b.used.saturating_sub(b.cap));
                Event::CapChanged { bytes }
            }
            Op::Advance(ms) => {
                now += ticks::ms(ms as u64);
                Event::Tick
            }
            Op::Rate { slot, rate, lat_ms } => {
                let Some(Some(p)) = s.peers.get_mut(slot as usize) else {
                    continue;
                };
                p.force_rate(RATES[rate as usize], now);
                p.base_lat = Some(ticks::ms(lat_ms as u64));
                p.rtt = p.base_lat;
                p.blocks_recv = p.blocks_recv.max(1000);
                p.slow_start = false;
                // Snapshots (and the slow rule with them) change only here.
                s.eta_refresh_at = 0;
                Event::Tick
            }
            Op::Bulk(id) => {
                let Some(r) = s.readers.iter_mut().find(|r| r.id == ReaderId(id as u64)) else {
                    continue;
                };
                r.bulk = true;
                s.eta_refresh_at = 0;
                Event::Tick
            }
        };
        let label = format!("{ev:?}");
        let mut out = Vec::new();
        s.on(ev, now, &mut b, &mut out);
        if let Err(e) = m.apply(&g, &out, failed) {
            return Err(TestCaseError::fail(format!("step {step} {label}: {e}")));
        }
        if let Err(v) = s.check_invariants(&b) {
            return Err(TestCaseError::fail(format!("step {step} {label}: {v}")));
        }
        prop_assert_eq!(
            s.reserved_slabs(),
            b.used as u64,
            "step {} {}: scheduler and budget disagree",
            step,
            label
        );
        grace = grace.min(b.used);
        prop_assert!(
            b.used <= b.cap + b.extra + grace,
            "I1 at step {}: {} slabs, cap {}",
            step,
            b.used,
            b.cap
        );
        // Due timers were handled: the next one is in the future (no busy loop).
        if let Some(w) = s.next_wakeup() {
            prop_assert!(
                w > now,
                "step {} {}: wakeup {} not after now {}",
                step,
                label,
                w,
                now
            );
        }
    }
    Ok(())
}

proptest! {
    // A run of many cases (PROPTEST_CASES) must not stop at the default 1024
    // rejects of the all-empty-files filter below.
    #![proptest_config(ProptestConfig { cases: 64, max_shrink_iters: 0, max_global_rejects: 1 << 20, ..ProptestConfig::default() })]

    #[test]
    fn prop_sched_store_model(
        piece_len in prop_oneof![Just(16 * 1024u32), Just(32 * 1024), Just(64 * 1024), Just(20_000), Just(48 * 1024)],
        files in prop::collection::vec(prop_oneof![Just(0u64), 1u64..3_000_000], 1..3),
        cap_pieces in 4u8..20,
        ops in prop::collection::vec(op(), 20..250),
    ) {
        prop_assume!(files.iter().sum::<u64>() > 0);
        run(piece_len, files, cap_pieces, ops, false)?;
    }

    #[test]
    fn prop_sched_store_model_default_config(
        piece_len in prop_oneof![Just(16 * 1024u32), Just(64 * 1024), Just(48 * 1024)],
        files in prop::collection::vec(prop_oneof![Just(0u64), 1u64..3_000_000], 1..3),
        cap_pieces in 4u8..20,
        ops in prop::collection::vec(op(), 20..250),
    ) {
        prop_assume!(files.iter().sum::<u64>() > 0);
        run(piece_len, files, cap_pieces, ops, true)?;
    }

    /// Random rate mixes: I4 holds with the relative slow rule (rel-slow peers
    /// turn up in about a quarter of the cases), and the head rescue never gives
    /// a peer a second request for a block (I7; random runs rarely reach it, the
    /// unit tests in `fast.rs` drive it).
    #[test]
    fn prop_sched_store_model_rate_mix(
        piece_len in prop_oneof![Just(16 * 1024u32), Just(64 * 1024), Just(48 * 1024)],
        files in prop::collection::vec(prop_oneof![Just(0u64), 1u64..3_000_000], 1..3),
        cap_pieces in 4u8..20,
        defaults in any::<bool>(),
        ops in prop::collection::vec(op_rates(), 20..250),
    ) {
        prop_assume!(files.iter().sum::<u64>() > 0);
        run(piece_len, files, cap_pieces, ops, defaults)?;
    }
}
