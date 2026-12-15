//! Fill micro-benchmark (§13.8 `fill_128p_4r`): 128 peers, 4 readers, steady
//! streaming with eviction. Run with
//! `cargo test --release -p seedpipe-sched bench_fill -- --ignored --nocapture`.
//!
//! It times every `on(BlockDone)` turn: the arrival bookkeeping plus the refill of
//! that peer (the hot path), and separately `fill_peer` called on a peer with room.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use seedpipe_types::{BitSet, BlockKey, FileIdx, Gen, Geometry, PeerSlot, ReaderId, Tick, ticks};

use super::{Budget, MIB};
use crate::{Command, Event, MediaHints, SchedConfig, Scheduler};

struct Peer {
    lat: Tick,
    rate: f64,
    busy: Tick,
}

fn pct(v: &mut [u64], p: f64) -> u64 {
    v.sort_unstable();
    v[((v.len() as f64 - 1.0) * p) as usize]
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
fn bench_fill_128p_4r() {
    const PEERS: usize = 128;
    const READERS: usize = 4;
    let file = 2048 * MIB;
    let g = Arc::new(Geometry::new(2 * MIB as u32, &[file; READERS]).unwrap());
    let cfg = SchedConfig {
        cap_bytes: 64 * MIB,
        ..SchedConfig::default()
    };
    let mut s = Scheduler::new(g.clone(), cfg);
    let mut b = Budget::new(s.cap_bytes(), g.piece_len() as u64);
    let mut now: Tick = ticks::secs(1000);
    let mut out = Vec::with_capacity(4096);
    let mut q: BinaryHeap<Reverse<(Tick, u32, BlockKey, Gen)>> = BinaryHeap::new();
    let mut hashes: VecDeque<Event> = VecDeque::new();
    let mut peers = Vec::new();
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut rnd = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let n = g.num_pieces() as usize;
    for i in 0..PEERS {
        let lat = ticks::ms(20 + rnd() % 180);
        let rate = 200_000.0 + (rnd() % 1_800_000) as f64;
        peers.push(Peer { lat, rate, busy: 0 });
        s.on(
            Event::PeerJoined {
                peer: PeerSlot(i as u32),
                has: BitSet::full(n),
                fast: true,
                reqq: 250,
                origin: std::net::SocketAddr::from(([10, 0, 0, i as u8], 6881)),
            },
            now,
            &mut b,
            &mut out,
        );
        s.on(Event::Unchoked(PeerSlot(i as u32)), now, &mut b, &mut out);
    }
    let mut empty_fills: Vec<u64> = Vec::new();
    let mut per_request: Vec<u64> = Vec::new();
    let mut pos = [0u64; READERS];
    for (r, p) in pos.iter_mut().enumerate() {
        *p = r as u64 * file + (rnd() % (file / 2));
        let hints = MediaHints {
            bytes_per_sec: Some(1_000_000),
            index: Default::default(),
        };
        s.on(
            Event::ReaderOpen {
                id: ReaderId(r as u64),
                file: FileIdx(r as u32),
                pos: *p,
                end: None,
                hints,
            },
            now,
            &mut b,
            &mut out,
        );
    }
    let absorb = |out: &mut Vec<Command>,
                  now: Tick,
                  peers: &mut Vec<Peer>,
                  q: &mut BinaryHeap<_>,
                  hashes: &mut VecDeque<Event>| {
        for c in out.drain(..) {
            match c {
                Command::Request {
                    peer,
                    key,
                    generation,
                    ..
                } => {
                    let p = &mut peers[peer.0 as usize];
                    let start = p.busy.max(now + p.lat);
                    p.busy = start + ticks::from_secs_f64(16384.0 / p.rate);
                    q.push(Reverse((p.busy, peer.0, key, generation)));
                }
                Command::Hash {
                    piece,
                    generation,
                    to,
                    ..
                } => {
                    let verdict = (to == 2 * MIB as u32).then_some(true);
                    hashes.push_back(Event::HashProgress {
                        piece,
                        generation,
                        upto: to,
                        verdict,
                    });
                }
                _ => {}
            }
        }
    };
    absorb(&mut out, now, &mut peers, &mut q, &mut hashes);
    let mut turns: Vec<u64> = Vec::with_capacity(400_000);
    let mut fills: Vec<u64> = Vec::with_capacity(400_000);
    let warmup = 20_000;
    let total = 300_000;
    let mut events = 0;
    while events < total {
        if let Some(e) = hashes.pop_front() {
            s.on(e, now, &mut b, &mut out);
            let published = out.iter().any(|c| matches!(c, Command::Publish { .. }));
            absorb(&mut out, now, &mut peers, &mut q, &mut hashes);
            if published {
                for (r, rp) in pos.iter_mut().enumerate() {
                    let start = *rp;
                    let file_start = r as u64 * file;
                    let file_end = file_start + file;
                    // A later piece may already have verified before this one.
                    while let Some(piece) = g.piece_at(*rp).filter(|p| s.is_verified(*p)) {
                        let end = g.piece_range(piece).end;
                        *rp = if end == file_end { file_start } else { end };
                    }
                    if *rp != start {
                        s.on(
                            Event::ReaderMoved {
                                id: ReaderId(r as u64),
                                pos: *rp,
                            },
                            now,
                            &mut b,
                            &mut out,
                        );
                        absorb(&mut out, now, &mut peers, &mut q, &mut hashes);
                    }
                }
            }
            continue;
        }
        let wake = s.next_wakeup().unwrap_or(Tick::MAX);
        let Some(&Reverse((t, slot, key, generation))) = q.peek() else {
            assert!(
                wake > now && wake != Tick::MAX,
                "benchmark stalled after {events} arrivals"
            );
            now = wake;
            s.on(Event::Tick, now, &mut b, &mut out);
            absorb(&mut out, now, &mut peers, &mut q, &mut hashes);
            continue;
        };
        if wake < t {
            assert!(
                wake > now,
                "benchmark wakeup did not advance after {events} arrivals"
            );
            now = wake;
            s.on(Event::Tick, now, &mut b, &mut out);
            absorb(&mut out, now, &mut peers, &mut q, &mut hashes);
            continue;
        }
        q.pop();
        now = now.max(t);
        let t0 = Instant::now();
        s.on(
            Event::BlockDone {
                peer: PeerSlot(slot),
                key,
                generation,
                dup: false,
            },
            now,
            &mut b,
            &mut out,
        );
        let dt = t0.elapsed().as_nanos() as u64;
        events += 1;
        if events > warmup {
            turns.push(dt);
        }
        absorb(&mut out, now, &mut peers, &mut q, &mut hashes);
        // Direct fill of a random peer (mostly a peer with room just after its own
        // arrival, else a no-op exit).
        if events > warmup && events % 4 == 0 {
            let p = (rnd() % PEERS as u64) as usize;
            let before = out.len();
            let t0 = Instant::now();
            s.fill_peer(p, now, &mut b, &mut out);
            let dt = t0.elapsed().as_nanos() as u64;
            fills.push(dt);
            let emitted = out[before..]
                .iter()
                .filter(|c| matches!(c, Command::Request { .. }))
                .count() as u64;
            match dt.checked_div(emitted) {
                Some(per) => per_request.push(per),
                None => empty_fills.push(dt),
            }
            absorb(&mut out, now, &mut peers, &mut q, &mut hashes);
        }
    }
    let st = s.stats().clone();
    let pct_us = |v: &mut Vec<u64>, q: f64| {
        v.sort_unstable();
        v.get(((v.len() as f64 * q) as usize).min(v.len().saturating_sub(1)))
            .copied()
            .unwrap_or(0) as f64
            / 1e3
    };
    println!(
        "fill_peer: {} calls emitted nothing (p50 {:.2} us, p99 {:.2} us); {} emitted, per request p50 {:.2} us p99 {:.2} us",
        empty_fills.len(),
        pct_us(&mut empty_fills, 0.5),
        pct_us(&mut empty_fills, 0.99),
        per_request.len(),
        pct_us(&mut per_request, 0.5),
        pct_us(&mut per_request, 0.99)
    );
    let (p50, p99, max) = (
        pct(&mut turns, 0.5),
        pct(&mut turns, 0.99),
        pct(&mut turns, 1.0),
    );
    let (f50, f99) = (pct(&mut fills, 0.5), pct(&mut fills, 0.99));
    println!(
        "fill_128p_4r: BlockDone turn p50 {:.2} us, p99 {:.2} us, max {:.1} us over {} turns; \
         fill_peer p50 {:.2} us p99 {:.2} us; requests {} verified {} evictions {} dup {}",
        p50 as f64 / 1e3,
        p99 as f64 / 1e3,
        max as f64 / 1e3,
        turns.len(),
        f50 as f64 / 1e3,
        f99 as f64 / 1e3,
        st.requests,
        st.pieces_verified,
        st.evictions,
        st.duplicates
    );
    assert!(st.pieces_verified > 50, "the benchmark must stream");
    // For the nightly perf gate (.github/scripts/perf-gate.py): one
    // `metric<TAB>nanoseconds` line each, appended.
    if let Some(path) = std::env::var_os("SEEDPIPE_BENCH_OUT") {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for (metric, ns) in [
            ("fill_128p_4r.turn_p50_ns", p50),
            ("fill_128p_4r.turn_p99_ns", p99),
            ("fill_128p_4r.fill_peer_p50_ns", f50),
            ("fill_128p_4r.fill_peer_p99_ns", f99),
        ] {
            writeln!(file, "{metric}\t{ns}").unwrap();
        }
    }
}
