//! The sched unit tests of docs/DESIGN.md §13.1.

use std::collections::{BTreeMap, BTreeSet};

use seedpipe_types::{
    Admit, BLOCK_LEN, BitSet, BlockKey, Gen, PeerSlot, PieceIdx, ReaderId, Tick, ticks,
};

use super::{H, KIB, Link, MIB, Sim, T0, requests, requests_to};
use crate::{Command, DropReason, Event, NEVER, Poke, SchedConfig, StallCause, StreamError};

const BLOCK: u64 = 16 * KIB;

fn no_dup() -> SchedConfig {
    SchedConfig {
        dup_max_copies: 0,
        dup_max_copies_after_seek: 0,
        endgame_missing_blocks: 0,
        ..SchedConfig::default()
    }
}

#[test]
fn critical_scan_skips_a_short_final_piece_without_a_holder() {
    let mut h = H::new((2 * BLOCK) as u32, 3 * BLOCK, MIB, no_dup());
    h.join(0, Some(&[0]), true);
    h.unchoke(0);

    assert_eq!(
        requests_to(&h.open(1, 0, None), 0),
        [BlockKey::new(0, 0), BlockKey::new(0, 1)]
    );
}

#[test]
fn seek_uses_peer_capacity_freed_by_retracts() {
    let mut h = H::new(MIB as u32, 256 * MIB, 64 * MIB, no_dup());
    h.join(0, Some(&[128]), true);
    h.join(1, None, true);
    for peer in 0..2 {
        h.sample(peer, 5_000_000.0, ticks::ms(50));
        h.unchoke(peer);
    }
    h.open(1, 16 * MIB, None);
    h.at(T0 + ticks::ms(100)).tick();

    let commands = h.moved(1, 128 * MIB);
    assert!(commands.iter().any(|command| matches!(
        command,
        Command::Request { peer: PeerSlot(1), key, critical: true, .. } if key.piece == PieceIdx(128)
    )));
}

#[test]
fn delayed_move_preserves_the_wait_for_the_destination_piece() {
    let mut h = H::simple(MIB as u32, 4 * MIB, 16 * MIB);
    h.open(1, MIB / 2, None);
    h.ev(Event::ReaderWaiting {
        id: ReaderId(1),
        piece: PieceIdx(1),
    });
    let expected = h.now + h.s.config().stall_ladder[0];
    h.at(T0 + ticks::ms(50)).moved(1, MIB);

    assert_eq!(h.s.next_wakeup(), Some(expected));
}

/// Deadline of a block's start for the readers that want it (min), and its class
/// (0 critical, 1 urgent, 2 readahead, 3 other).
fn deadline_and_class(h: &H, key: BlockKey, readers: &[(u64, u64, f64)]) -> (f64, u8) {
    let off = h.s.geometry().block_range(key).start;
    let mut best = (f64::MAX, 3u8);
    for &(id, pos, rate) in readers {
        let info = h.s.reader_info(ReaderId(id)).unwrap();
        let p = key.piece.0;
        let class = if info.critical.contains(&p) {
            0
        } else if info.urgent.contains(&p) {
            1
        } else if info.readahead.contains(&p) {
            2
        } else {
            continue;
        };
        let dl = off.saturating_sub(pos) as f64 / rate;
        if class < best.1 || (class == best.1 && dl < best.0) {
            best = (dl, class);
        }
    }
    best
}

#[test]
fn edf_orders_blocks_by_deadline() {
    let mut h = H::files(
        256 * KIB as u32,
        &[256 * MIB, 256 * MIB],
        1024 * MIB,
        SchedConfig::default(),
    );
    // Readers on two files at different rates, then one deep peer: one fill turn
    // and then a steady stream of arrivals.
    h.open_file(1, 0, 0, Some(MIB));
    h.open_file(2, 1, 256 * MIB, Some(2 * MIB));
    h.join(0, None, true);
    h.sample(0, 50e6, ticks::ms(50));
    let mut all = requests_to(&h.unchoke(0), 0);
    let mut i = 0;
    while all.len() < 2500 {
        let key = all[i];
        i += 1;
        let t = h.now + ticks::ms(1);
        h.at(t);
        all.extend(requests_to(&h.deliver(0, key), 0));
    }
    let readers = [(1, 0, MIB as f64), (2, 256 * MIB, 2.0 * MIB as f64)];
    let tagged: Vec<(f64, u8)> = all
        .iter()
        .map(|&k| deadline_and_class(&h, k, &readers))
        .collect();
    // Strict class order while the earlier class still had open blocks, and deadline
    // order inside each class.
    for class in 0..3u8 {
        let seq: Vec<f64> = tagged
            .iter()
            .filter(|t| t.1 == class)
            .map(|t| t.0)
            .collect();
        assert!(seq.len() > 50, "class {class} has {} requests", seq.len());
        for w in seq.windows(2) {
            assert!(
                w[0] <= w[1] + 1e-9,
                "class {class}: deadline {} after {}",
                w[1],
                w[0]
            );
        }
    }
    let last_urgent = tagged.iter().rposition(|t| t.1 == 1).unwrap();
    let first_ra = tagged.iter().position(|t| t.1 == 2).unwrap();
    assert!(
        first_ra > last_urgent,
        "readahead before the urgent class was exhausted"
    );
    // Both readers were interleaved in the urgent class.
    let urgent_pieces: BTreeSet<bool> = all
        .iter()
        .zip(&tagged)
        .filter(|(_, t)| t.1 == 1)
        .map(|(k, _)| k.piece.0 < 1024)
        .collect();
    assert_eq!(urgent_pieces.len(), 2);
}

#[test]
fn two_readers_share_by_rate() {
    let mut h = H::files(
        256 * KIB as u32,
        &[512 * MIB, 512 * MIB],
        2048 * MIB,
        SchedConfig::default(),
    );
    h.open_file(1, 0, 0, Some(4 * MIB));
    h.open_file(2, 1, 512 * MIB, Some(2 * MIB));
    h.join(0, None, true);
    h.sample(0, 50e6, ticks::ms(50));
    let mut all = requests_to(&h.unchoke(0), 0);
    let mut i = 0;
    while all.len() < 3000 {
        let key = all[i];
        i += 1;
        let t = h.now + ticks::ms(1);
        h.at(t);
        all.extend(requests_to(&h.deliver(0, key), 0));
    }
    let all = &all[..3000];
    let a = all.iter().filter(|k| k.piece.0 < 2048).count() as f64;
    let b = all.len() as f64 - a;
    let ratio = a / b;
    assert!(
        (ratio / 2.0 - 1.0).abs() <= 0.15,
        "shares {a}:{b}, ratio {ratio:.3}, want 2 within 15%"
    );
}

#[test]
fn critical_push_spreads_by_eta() {
    let mut h = H::simple(MIB as u32, 256 * MIB, 512 * MIB);
    let rates = [4.0, 2.0, 1.0, 1.0];
    let lat = ticks::ms(30);
    for (i, r) in rates.iter().enumerate() {
        h.join(i as u32, None, true);
        h.sample(i as u32, r * MIB as f64, lat);
        h.unchoke(i as u32);
    }
    let c = h.open(1, 0, None);
    let crit: Vec<(u32, BlockKey, bool)> = requests(&c).into_iter().filter(|r| r.2).collect();
    assert_eq!(crit.len(), 64, "the whole critical piece is pushed");
    let mut per: BTreeMap<u32, u64> = BTreeMap::new();
    for r in &crit {
        *per.entry(r.0).or_default() += 1;
    }
    assert!(
        per.len() >= 3,
        "critical piece spread over {} peers",
        per.len()
    );
    let makespan = per
        .iter()
        .map(|(&p, &n)| {
            ticks::as_secs_f64(lat) + (n * BLOCK) as f64 / (rates[p as usize] * MIB as f64)
        })
        .fold(0.0, f64::max);
    let ideal = ticks::as_secs_f64(lat) + MIB as f64 / (rates.iter().sum::<f64>() * MIB as f64);
    assert!(
        makespan <= 1.3 * ideal,
        "makespan {makespan:.3} s vs ideal {ideal:.3} s ({per:?})"
    );
}

#[test]
fn unknown_peer_capped_4_critical() {
    let mut h = H::simple(MIB as u32, 64 * MIB, 256 * MIB);
    for s in 0..2 {
        h.join(s, None, true);
        h.unchoke(s);
    }
    let c = h.open(1, 0, None);
    for s in 0..2 {
        let n = requests(&c).iter().filter(|r| r.0 == s && r.2).count();
        assert!(
            n <= 4 && n > 0,
            "unsampled peer {s} got {n} critical blocks"
        );
        assert!(h.s.peer_info(PeerSlot(s)).unwrap().critical_on_wire <= 4);
    }
    // A sampled peer takes the rest; the unsampled ones stay capped.
    h.join(2, None, true);
    h.sample(2, 10.0 * MIB as f64, ticks::ms(20));
    let c = h.unchoke(2);
    assert!(requests(&c).iter().filter(|r| r.0 == 2 && r.2).count() > 8);
    for s in 0..2 {
        assert!(h.s.peer_info(PeerSlot(s)).unwrap().critical_on_wire <= 4);
    }
}

#[test]
fn bdp_depth_formula() {
    let formula = |rate: f64, lat: f64, reqq: u32| -> u32 {
        let blocks = (rate * (lat + 0.05) * 1.5 / BLOCK as f64) as u32;
        blocks.clamp(4, reqq.min(250))
    };
    let cases = [
        (MIB as f64, 0.05, 250u16),
        (10.0 * MIB as f64, 0.1, 250),
        (100.0 * KIB as f64, 0.01, 250),
        (50.0 * MIB as f64, 0.2, 250),
        (50.0 * MIB as f64, 0.2, 100),
        (3.0 * MIB as f64, 0.03, 250),
    ];
    let mut h = H::simple(MIB as u32, 64 * MIB, 256 * MIB);
    for (i, &(rate, lat, reqq)) in cases.iter().enumerate() {
        let n = h.s.geometry().num_pieces() as usize;
        h.ev(Event::PeerJoined {
            peer: PeerSlot(i as u32),
            has: BitSet::full(n),
            fast: true,
            reqq,
            origin: std::net::SocketAddr::from(([10, 0, 0, i as u8], 6881)),
        });
        h.sample(i as u32, rate, ticks::from_secs_f64(lat));
        let info = h.s.peer_info(PeerSlot(i as u32)).unwrap();
        assert_eq!(
            info.depth,
            formula(rate, lat, reqq as u32),
            "case {i}: rate {rate} lat {lat} reqq {reqq}"
        );
    }
    // A peer that ignores Cancel (over half of cancelled requests arrive) is halved.
    let p = h.s.peers[1].as_mut().unwrap();
    p.cancels = 20;
    p.cancelled_arrived = 15;
    assert_eq!(
        h.s.peer_info(PeerSlot(1)).unwrap().depth,
        formula(10.0 * MIB as f64, 0.1, 250) / 2
    );
}

#[test]
fn slow_start_doubles_per_rtt() {
    let h = H::simple(MIB as u32, 1024 * MIB, 1024 * MIB);
    let mut sim = Sim::new(h);
    sim.check_every = 50;
    sim.h.open(1, 0, None);
    sim.add_peer(0, Link::new(ticks::ms(100), 1e9));
    let start = sim.h.now;
    let mut seen = Vec::new();
    for k in 0..5u64 {
        sim.run_until(start + ticks::ms(100 * k + 50));
        let info = sim.h.s.peer_info(PeerSlot(0)).unwrap();
        assert!(info.slow_start, "still in slow start at RTT {k}");
        seen.push(info.depth);
    }
    // The first arrivals only start the count (`slow_start_drain`).
    assert_eq!(seen, vec![8, 8, 16, 32, 64], "depth by RTT");

    // Once the depth is at its limit the rate stops growing and slow start
    // ends, though the peer still drains its window.
    sim.run_until(start + ticks::secs(5));
    let info = sim.h.s.peer_info(PeerSlot(0)).unwrap();
    assert!(!info.slow_start, "slow start must end at a plateau");
    assert!(info.depth >= 64, "depth {} after slow start", info.depth);

    // A capacity-bound link: the peer cannot drain its depth within a round
    // trip (64 blocks/s, 50 ms) and slow start ends on the second such one.
    let h = H::simple(MIB as u32, 1024 * MIB, 1024 * MIB);
    let mut sim = Sim::new(h);
    sim.check_every = 50;
    sim.h.open(1, 0, None);
    sim.add_peer(0, Link::new(ticks::ms(50), MIB as f64));
    let start = sim.h.now;
    sim.run_until(start + ticks::secs(5));
    let info = sim.h.s.peer_info(PeerSlot(0)).unwrap();
    assert!(
        !info.slow_start,
        "slow start must end when the rate plateaus"
    );
    assert!(
        info.depth >= 4 && info.depth < 64,
        "depth {} after slow start",
        info.depth
    );
}

/// A slow peer cannot drain its start depth within a round trip, so slow
/// start never doubles it (`slow_start_drain`); the rate rule alone doubled
/// it while the estimate was still climbing.
#[test]
fn slow_start_does_not_double_a_peer_that_cannot_drain_its_depth() {
    let peak = |drain: f64| {
        let cfg = SchedConfig {
            slow_start_drain: drain,
            ..SchedConfig::default()
        };
        let h = H::new(MIB as u32, 1024 * MIB, 1024 * MIB, cfg);
        let mut sim = Sim::new(h);
        sim.check_every = 50;
        sim.h.open(1, 0, None);
        sim.add_peer(0, Link::new(ticks::ms(50), 100e3));
        let start = sim.h.now;
        let mut peak = 0;
        for k in 1..=40u64 {
            sim.run_until(start + ticks::ms(100 * k));
            peak = peak.max(sim.h.s.peer_info(PeerSlot(0)).unwrap().depth);
        }
        assert!(!sim.h.s.peer_info(PeerSlot(0)).unwrap().slow_start);
        peak
    };
    assert_eq!(peak(0.75), 8, "8 blocks are over a second of 100 kB/s");
    assert!(peak(0.0) >= 16, "the rate rule alone: {}", peak(0.0));
}

/// Slow start must not hang on where a peer's blocks happen to fall: fast
/// peers of any latency reach a deep window within a few round trips, and a
/// peer whose request queue is shorter than the start depth still leaves slow
/// start (`slow_start_drain`).
#[test]
fn slow_start_ramps_fast_peers_of_any_latency() {
    for (lat, rate) in [
        (30u64, 50e6),
        (100, 1e9),
        (100, 10e6),
        (300, 5e6),
        (400, 20e6),
        (700, 20e6),
    ] {
        let h = H::simple(MIB as u32, 1024 * MIB, 1024 * MIB);
        let mut sim = Sim::new(h);
        sim.check_every = 50;
        sim.h.open(1, 0, None);
        sim.add_peer(0, Link::new(ticks::ms(lat), rate));
        let start = sim.h.now;
        // What the link carries in a round trip, up to the request queue.
        let want = ((rate * lat as f64 / 1e3 / BLOCK_LEN as f64) as u32).min(250) / 2;
        let mut peak = 0;
        for k in 1..=8u64 {
            sim.run_until(start + ticks::ms(lat * k + lat / 2));
            peak = peak.max(sim.h.s.peer_info(PeerSlot(0)).unwrap().depth);
        }
        assert!(
            peak >= want.min(64),
            "{lat} ms, {rate} B/s: depth {peak} after 8 round trips, want {want}"
        );
    }
    // The same with every request's latency off by up to 5%: where a peer's
    // blocks fall within a round trip must not end its slow start. Judging
    // every step by the rate's growth as well ended it at 16 to 64 blocks in
    // a quarter of the 100 ms runs.
    for (lat, rate) in [(30u64, 50e6), (100, 1e9), (100, 10e6), (300, 5e6)] {
        let want = (((rate * lat as f64 / 1e3 / BLOCK_LEN as f64) as u32).min(250) / 2).min(64);
        let mut short = Vec::new();
        for seed in 0..100u64 {
            let h = H::simple(MIB as u32, 1024 * MIB, 1024 * MIB);
            let mut sim = Sim::new(h);
            sim.check_every = 50;
            sim.h.open(1, 0, None);
            let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut jitter = move || {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                ticks::ms(lat) * (950 + x % 101) / 1000
            };
            sim.add_peer(0, Link::new(jitter(), rate));
            let until = sim.h.now + ticks::ms(lat * 9);
            loop {
                sim.links[0].as_mut().unwrap().lat = jitter();
                if sim.step(until).is_none() {
                    break;
                }
            }
            let reached = sim.h.s.peers[0].as_ref().unwrap().ss_depth;
            if reached < want {
                short.push((seed, reached));
            }
        }
        assert!(
            short.is_empty(),
            "{lat} ms, {rate} B/s: slow start ended under {want} blocks in {} of 100 runs: {short:?}",
            short.len()
        );
    }
    for reqq in [4u16, 5, 6, 7] {
        for rate in [100e3, 10e6] {
            let h = H::simple(MIB as u32, 1024 * MIB, 1024 * MIB);
            let mut sim = Sim::new(h);
            sim.check_every = 50;
            sim.h.open(1, 0, None);
            sim.add_peer(0, Link::new(ticks::ms(50), rate));
            sim.h.ev(Event::PeerReqq {
                peer: PeerSlot(0),
                reqq,
            });
            sim.h.s.peers[0].as_mut().unwrap().ss_depth = 8;
            let start = sim.h.now;
            sim.run_until(start + ticks::secs(10));
            let info = sim.h.s.peer_info(PeerSlot(0)).unwrap();
            assert!(
                !info.slow_start,
                "reqq {reqq}, {rate} B/s: still in slow start"
            );
            assert!(info.depth <= reqq as u32);
        }
    }
}

/// Reader at 0 with one deep peer; returns the requests of the first fill.
fn seek_setup(cap: u64) -> (H, Vec<BlockKey>) {
    let mut h = H::simple(256 * KIB as u32, 64 * MIB, cap);
    h.join(0, None, true);
    h.sample(0, 50e6, ticks::ms(20));
    h.unchoke(0);
    let keys = requests_to(&h.open(1, 0, None), 0);
    assert!(keys.len() > 100);
    (h, keys)
}

fn wanted_now(h: &H, key: BlockKey) -> bool {
    let p = key.piece.0;
    h.s.readers.iter().any(|r| r.wants(p))
}

#[test]
fn seek_retracts_unsent() {
    let (mut h, keys) = seek_setup(16 * MIB);
    let c = h.moved(1, 40 * MIB);
    let retracted: BTreeSet<BlockKey> = c
        .iter()
        .filter_map(|c| {
            if let Command::Retract { key, .. } = c {
                Some(*key)
            } else {
                None
            }
        })
        .collect();
    assert!(
        !c.iter().any(|c| matches!(c, Command::Cancel { .. })),
        "nothing was on the wire: no Cancel"
    );
    let unwanted: BTreeSet<BlockKey> = keys
        .iter()
        .copied()
        .filter(|&k| !wanted_now(&h, k))
        .collect();
    assert!(!unwanted.is_empty());
    assert_eq!(
        retracted, unwanted,
        "exactly the unwanted unsent requests are retracted"
    );
    assert_eq!(h.s.stats().retracts as usize, unwanted.len());
}

#[test]
fn seek_cancels_onwire() {
    let (mut h, keys) = seek_setup(16 * MIB);
    let last = *keys.last().unwrap();
    h.ev(Event::Sent {
        peer: PeerSlot(0),
        key: last,
    });
    let c = h.moved(1, 40 * MIB);
    assert!(
        !c.iter().any(|c| matches!(c, Command::Retract { .. })),
        "everything was on the wire: no Retract"
    );
    let cancelled: BTreeSet<BlockKey> = c
        .iter()
        .filter_map(|c| {
            if let Command::Cancel { key, .. } = c {
                Some(*key)
            } else {
                None
            }
        })
        .collect();
    let unwanted: BTreeSet<BlockKey> = keys
        .iter()
        .copied()
        .filter(|&k| !wanted_now(&h, k))
        .collect();
    assert_eq!(cancelled, unwanted);
    // A cancelled block that still arrives is accepted (never discard received data).
    let k = *cancelled.iter().next().unwrap();
    let before = h.s.stats().blocks_received;
    h.deliver(0, k);
    assert_eq!(h.s.stats().blocks_received, before + 1);
    assert_eq!(h.s.stats().cancelled_arrived, 1);
}

#[test]
fn seek_keeps_half_done_pieces() {
    let (mut h, keys) = seek_setup(16 * MIB);
    // Piece 2 is 12/16 received, piece 3 has nothing yet.
    for b in 0..12 {
        h.deliver(0, BlockKey::new(2, b));
    }
    let last = *keys.last().unwrap();
    h.ev(Event::Sent {
        peer: PeerSlot(0),
        key: last,
    });
    let window = h.s.reader_info(ReaderId(1)).unwrap().window;
    assert!(
        window < 12 * MIB && 2 * window > 12 * MIB,
        "window {window} must make 12 MiB a seek within 2x window"
    );
    let c = h.moved(1, 12 * MIB);
    let cancelled: BTreeSet<BlockKey> = c
        .iter()
        .filter_map(|c| {
            if let Command::Cancel { key, .. } = c {
                Some(*key)
            } else {
                None
            }
        })
        .collect();
    assert!(
        cancelled.iter().all(|k| k.piece.0 != 2),
        "half-done piece 2 near the reader is kept"
    );
    assert!(
        (0..16).all(|b| cancelled.contains(&BlockKey::new(3, b))),
        "piece 3 (not half done) is cancelled"
    );
    assert!(!wanted_now(&h, BlockKey::new(2, 12)));
}

#[test]
fn dup_after_timeout() {
    let mut h = H::simple(256 * KIB as u32, 64 * MIB, 256 * MIB);
    h.join(0, None, true);
    h.sample(0, 10.0 * MIB as f64, ticks::ms(20));
    h.unchoke(0);
    h.join(1, None, true);
    h.sample(1, 2.0 * MIB as f64, ticks::ms(50));
    h.unchoke(1);
    let c = h.open(1, 0, None);
    let to_a: BTreeSet<BlockKey> = requests(&c)
        .into_iter()
        .filter(|r| r.0 == 0 && r.2)
        .map(|r| r.1)
        .collect();
    assert!(!to_a.is_empty());
    let first = *to_a.iter().next().unwrap();
    // Peer 0 answers nothing. Before its lateness bound nothing is duplicated.
    let t0 = h.now;
    h.at(t0 + ticks::ms(100));
    assert!(requests(&h.tick()).iter().all(|r| !to_a.contains(&r.1)));
    let due = h.s.next_wakeup().unwrap();
    assert!(due <= t0 + ticks::ms(400), "a lateness check is armed");
    h.at(t0 + ticks::ms(400));
    let c = h.tick();
    let dups: Vec<BlockKey> = requests(&c)
        .into_iter()
        .filter(|r| r.0 == 1 && to_a.contains(&r.1))
        .map(|r| r.1)
        .collect();
    assert!(
        dups.contains(&first),
        "late critical block is also requested from the next-best holder"
    );
    assert!(
        !c.iter().any(|c| matches!(
            c,
            Command::Cancel {
                peer: PeerSlot(0),
                ..
            }
        )),
        "the first request stays open"
    );
    assert!(h.s.stats().duplicates >= dups.len() as u64);
    // The late copy still counts: peer 0 delivers, the duplicate at peer 1 is dropped.
    let c = h.deliver(0, first);
    assert!(c.iter().any(|c| matches!(c, Command::Retract { peer: PeerSlot(1), key } | Command::Cancel { peer: PeerSlot(1), key } if *key == first)));
}

#[test]
fn dup_bucket_caps_5pct() {
    let h = H::simple(256 * KIB as u32, 512 * MIB, 64 * MIB);
    let mut sim = Sim::new(h);
    sim.check_every = 10;
    for s in 0..4 {
        sim.add_peer(
            s,
            Link::new(ticks::ms(30 + 20 * s as u64), (1 + s) as f64 * MIB as f64),
        );
    }
    // A peer that looks best but never answers keeps producing late blocks.
    sim.add_peer(
        4,
        Link {
            dead: true,
            ..Link::new(ticks::ms(10), 1e9)
        },
    );
    sim.h.sample(4, 20.0 * MIB as f64, ticks::ms(10));
    let start = sim.h.now;
    let mut pos = 0u64;
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    sim.h.open(1, 0, None);
    for k in 1..=60u64 {
        sim.run_until(start + ticks::secs(k));
        // Seek every second (endgame and seek duplicates every time).
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        pos = (pos + 37 * MIB + (rng % (64 * MIB))) % (500 * MIB);
        let c = sim.h.moved(1, pos);
        sim.absorb(&c);
    }
    let st = sim.h.s.stats().clone();
    let limit = 0.05 * st.bytes_received as f64 + (MIB as f64);
    assert!(st.dup_bytes > 0, "the scenario must produce duplicates");
    assert!(
        st.dup_bytes as f64 <= limit * 1.10,
        "duplicates {} bytes, received {} bytes: cap 5% + 1 MiB = {limit:.0}",
        st.dup_bytes,
        st.bytes_received
    );
    assert!(st.dup_bytes as f64 <= sim.h.s.bucket.allowance + 1.0);
}

#[test]
fn endgame_at_8_missing() {
    let mut h = H::simple(256 * KIB as u32, 64 * MIB, 256 * MIB);
    h.join(0, None, true);
    h.sample(0, 20.0 * MIB as f64, ticks::ms(20));
    h.unchoke(0);
    let c = h.open(1, 0, None);
    assert!((0..16).all(|b| requests_to(&c, 0).contains(&BlockKey::new(0, b))));
    // 7 received: 9 missing, no endgame yet even with other holders around.
    for b in 0..7 {
        h.deliver(0, BlockKey::new(0, b));
    }
    for s in 1..3 {
        h.join(s, None, true);
        h.sample(s, 5.0 * MIB as f64, ticks::ms(30));
    }
    let c = h.unchoke(1);
    assert!(
        requests(&c).iter().all(|r| r.1.piece.0 != 0),
        "9 missing: no endgame"
    );
    // At eight blocks remaining, start one backup per block. A later unchoke
    // should not add a second backup while the existing requests are still fresh.
    let c = h.deliver(0, BlockKey::new(0, 7));
    let c2 = h.unchoke(2);
    let dups: Vec<(u32, BlockKey, bool)> = requests(&c)
        .into_iter()
        .chain(requests(&c2))
        .filter(|r| r.1.piece.0 == 0)
        .collect();
    for b in 8..16 {
        let holders: Vec<u32> = dups
            .iter()
            .filter(|r| r.1 == BlockKey::new(0, b))
            .map(|r| r.0)
            .collect();
        assert_eq!(holders, [1], "block {b} should have one backup");
    }
    assert!(dups.iter().all(|r| r.2), "endgame copies are critical");
    assert_eq!(h.s.stats().duplicates, 8);
}

#[test]
fn window_by_rho() {
    let mut h = H::simple(256 * KIB as u32, 1024 * MIB, 4096 * MIB);
    let play = 2.0 * MIB as f64;
    h.open(1, 0, Some(2 * MIB));
    for (rho, t) in [(5.0, 20u64), (3.0, 40), (2.0, 40), (1.5, 90), (0.5, 90)] {
        let now = h.now;
        h.s.rate_dl.force(rho * play, now);
        h.ev(Event::CapChanged { bytes: 4096 * MIB });
        let info = h.s.reader_info(ReaderId(1)).unwrap();
        assert_eq!(info.window_secs, t, "rho {rho}");
        assert_eq!(
            info.window,
            (play * t as f64) as u64,
            "window = rate_play x T at rho {rho}"
        );
    }
    // The floor: max(2 pieces, 4 MiB); the ceiling: the reader's budget share (R2).
    let mut h = H::simple(256 * KIB as u32, 1024 * MIB, 64 * MIB);
    h.open(1, 0, Some(100 * KIB));
    let now = h.now;
    h.s.rate_dl.force(10.0 * MIB as f64, now);
    h.ev(Event::CapChanged { bytes: 64 * MIB });
    assert_eq!(h.s.reader_info(ReaderId(1)).unwrap().window, 4 * MIB);
    h.open(2, 512 * MIB, Some(100 * MIB));
    let w = h.s.reader_info(ReaderId(2)).unwrap().window;
    assert!(w < 64 * MIB * 8 / 10, "budget share caps the window: {w}");
}

#[test]
fn admission_reserves_per_slab() {
    let mut h = H::simple(2 * MIB as u32, 256 * MIB, 256 * MIB);
    h.join(0, None, true);
    h.unchoke(0);
    // Unsampled peer: 4 critical blocks, then its depth (8 slow-start blocks).
    let c = h.open(1, 0, None);
    let keys = requests_to(&c, 0);
    assert!(!keys.is_empty());
    let slabs: BTreeSet<(u32, u16)> = keys.iter().map(|k| (k.piece.0, k.block / 4)).collect();
    assert_eq!(
        h.b.log.len(),
        slabs.len(),
        "one reservation per new 64 KiB slab"
    );
    assert_eq!(h.s.reserved_slabs(), slabs.len() as u64);
    assert!(
        h.b.used < 32,
        "a 2 MiB piece does not reserve all 32 slabs up front"
    );
    // More requests in the same slabs reserve nothing new.
    h.sample(0, 50e6, ticks::ms(20));
    let before = h.b.log.len();
    let c = h.tick();
    let more: BTreeSet<(u32, u16)> = requests_to(&c, 0)
        .iter()
        .map(|k| (k.piece.0, k.block / 4))
        .filter(|s| !slabs.contains(s))
        .collect();
    assert_eq!(h.b.log.len() - before, more.len());
}

#[test]
fn critical_uses_emergency_headroom_only() {
    let mut h = H::files(
        256 * KIB as u32,
        &[64 * MIB, 64 * MIB],
        4 * MIB,
        SchedConfig::default(),
    );
    for s in 0..2 {
        h.join(s, None, true);
        h.sample(s, 50e6, ticks::ms(20));
        h.unchoke(s);
    }
    // Reader A fills the cap with partial pieces it still wants (nothing evictable).
    h.open_file(1, 0, 0, Some(4 * MIB));
    // One reader leaves room to make progress; a second inside its range takes it.
    h.open_file(7, 0, 2 * MIB, Some(4 * MIB));
    assert_eq!(h.b.used, h.b.cap, "readahead fills the cap exactly");
    assert!(
        h.b.log
            .iter()
            .all(|&(a, u)| a == Admit::Normal && u <= h.b.cap)
    );
    // Reader B seeks into the other file: its critical blocks use the headroom.
    let c = h.open_file(2, 1, 64 * MIB, None);
    assert!(h.b.used > h.b.cap, "critical blocks went over the cap");
    assert!(h.b.max_used <= h.b.cap + h.b.extra, "by at most one piece");
    for &(admit, used) in &h.b.log {
        if used > h.b.cap {
            assert_eq!(admit, Admit::Critical, "only Critical exceeds the cap");
        }
    }
    let new: Vec<(u32, BlockKey, bool)> = requests(&c)
        .into_iter()
        .filter(|r| r.1.piece.0 >= 256)
        .collect();
    assert!(
        !new.is_empty() && new.iter().all(|r| r.2),
        "only critical requests for the new reader"
    );
}

/// A critical piece that has all its slabs leaves the rest of the emergency space to
/// a piece it is enough for, and to no other.
#[test]
fn emergency_slabs_left_over_go_to_a_piece_they_complete() {
    // Pieces have 4 slabs, the last one (64) has 2.
    let mut h = H::new(
        256 * KIB as u32,
        16 * MIB + 128 * KIB,
        2 * MIB,
        SchedConfig::default(),
    );
    let has: Vec<u32> = (0..64).collect();
    h.join(0, Some(&has), true);
    h.sample(0, 50e6, ticks::ms(20));
    h.unchoke(0);
    // Nobody has the last piece yet. Two readers leave two slabs of the cap free.
    h.open(1, 16 * MIB, None);
    h.open(7, 0, Some(4 * MIB));
    h.b.cap = h.b.used + 2;
    // Piece 40 takes them and two emergency slabs. Piece 41 is critical too, but the
    // two slabs left are not enough for it.
    let out = h.open(2, 10 * MIB, None);
    let of = |cmds: &[Command], p: u32| requests(cmds).iter().filter(|r| r.1.piece.0 == p).count();
    assert_eq!((of(&out, 40), of(&out, 41)), (16, 0));
    assert_eq!(h.b.used, h.b.cap + 2);
    // They are enough for the last piece.
    let out = h.ev(Event::Have {
        peer: PeerSlot(0),
        piece: PieceIdx(64),
    });
    assert_eq!(of(&out, 64), 8);
    assert_eq!(h.b.used, h.b.cap + h.b.extra);
}

#[test]
fn evict_order_and_protection() {
    let cfg = SchedConfig {
        abandon_after: ticks::secs(1),
        ..SchedConfig::default()
    };
    let mut h = H::new(256 * KIB as u32, 64 * MIB, 10 * 256 * KIB, cfg);
    h.join(0, None, true);
    h.sample(0, 50e6, ticks::ms(10));
    h.unchoke(0);
    let keys = requests_to(&h.open(1, 0, None), 0);
    let pieces: BTreeSet<u32> = keys.iter().map(|k| k.piece.0).collect();
    // The cap holds 10 pieces: one is pinned (the head) and one left for progress.
    assert_eq!(pieces, (0..8).collect(), "one reader wants 8 pieces");
    // Pieces 0..=6 complete, piece 7 a quarter.
    let mut hashes = BTreeMap::new();
    for p in 0..7 {
        for b in 0..16 {
            for c in h.deliver(0, BlockKey::new(p, b)) {
                if let Command::Hash { .. } = c {
                    hashes.insert(p, c);
                }
            }
        }
    }
    for b in 0..4 {
        h.deliver(0, BlockKey::new(7, b));
    }
    // Verify 0, 1, 2, then 3, 4, 5 one after another; 6 stays Hashing.
    for p in 0..6 {
        let t = h.now + ticks::ms(1);
        h.at(t);
        let c = hashes[&p].clone();
        let out = h.hash_all(&[c], true);
        assert!(
            out.iter()
                .any(|c| matches!(c, Command::Publish { piece, .. } if piece.0 == p))
        );
    }
    // The player reads through 0, 1, 2.
    for p in 1..4u64 {
        let t = h.now + ticks::ms(10);
        h.at(t);
        h.moved(1, p * 256 * KIB);
    }
    // Seek far away: 3, 4, 5 (never read, oldest first), then 1, 2 (LRU); piece 0 is
    // the pinned head and 6 is hashing.
    let t = h.now + ticks::ms(10);
    h.at(t);
    let c = h.moved(1, 40 * MIB);
    let evicted: Vec<u32> = c
        .iter()
        .filter_map(|c| {
            if let Command::Evict(p) = c {
                Some(p.0)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(evicted, vec![3, 4, 5, 1, 2]);
    // Later, when the reader moves on and needs memory, the abandoned partials (7,
    // and 8 the window reached while the player read) go too; 0 and 6 never. (The
    // instant deliveries above pulled the peer's latency estimate to 0; restore a
    // deep peer.)
    let t = h.now + ticks::ms(1500);
    h.at(t);
    h.sample(0, 50e6, ticks::ms(10));
    let c = h.moved(1, 40 * MIB + 512 * KIB);
    let reset: BTreeSet<u32> = c
        .iter()
        .filter_map(|c| {
            if let Command::Reset { piece, .. } = c {
                Some(piece.0)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(reset, BTreeSet::from([7, 8]));
    for (_, c) in &h.log {
        match c {
            Command::Evict(p) | Command::Reset { piece: p, .. } => {
                assert!(p.0 != 0 && p.0 != 6, "evicted {p}")
            }
            _ => {}
        }
    }
    assert!(h.s.is_verified(PieceIdx(0)));
}

#[test]
fn stale_gen_dropped() {
    let mut h = H::simple(32 * KIB as u32, 4 * MIB, 64 * MIB);
    h.join(0, None, true);
    h.sample(0, 10.0 * MIB as f64, ticks::ms(20));
    h.unchoke(0);
    h.open(1, 0, None);
    let k = BlockKey::new(0, 0);
    h.ev(Event::BlockDone {
        peer: PeerSlot(0),
        key: k,
        generation: Gen(7),
        dup: false,
    });
    assert_eq!(
        h.s.stats().blocks_received,
        0,
        "a block of another generation is ignored"
    );
    // Fail the piece: generation 1. Old blocks and old hash results are ignored.
    h.deliver(0, k);
    let c = h.deliver(0, BlockKey::new(0, 1));
    let reset = h.hash_all(&c, false);
    assert!(reset.iter().any(|c| matches!(
        c,
        Command::Reset {
            new_generation: Gen(1),
            ..
        }
    )));
    assert_eq!(h.generation(0), Gen(1));
    let before = h.s.stats().clone();
    h.ev(Event::BlockDone {
        peer: PeerSlot(0),
        key: k,
        generation: Gen(0),
        dup: false,
    });
    let c = h.ev(Event::HashProgress {
        piece: PieceIdx(0),
        generation: Gen(0),
        upto: 32 * 1024,
        verdict: Some(true),
    });
    assert!(!c.iter().any(|c| matches!(c, Command::Publish { .. })));
    assert_eq!(h.s.stats().blocks_received, before.blocks_received);
    assert!(!h.s.is_verified(PieceIdx(0)));
    // The current generation still works. (Deliveries above took no time, which
    // pulled the base latency to 0 and the depth down; restore the peer first.)
    let t = h.now + ticks::ms(10);
    h.at(t);
    h.sample(0, 10.0 * MIB as f64, ticks::ms(20));
    let c = h.tick();
    assert!(
        requests_to(&c, 0).contains(&k),
        "the reset piece is requested again"
    );
    h.deliver(0, k);
    let c = h.deliver(0, BlockKey::new(0, 1));
    let out = h.hash_all(&c, true);
    assert!(out.iter().any(|c| matches!(
        c,
        Command::Publish {
            generation: Gen(1),
            ..
        }
    )));
}

#[test]
fn hash_fail_strikes_and_bans() {
    let mut h = H::simple(32 * KIB as u32, 8 * MIB, 64 * MIB);
    for s in 0..3 {
        h.join(s, None, true);
        h.sample(s, 10.0 * MIB as f64, ticks::ms(20));
        h.unchoke(s);
    }
    h.open(1, 0, None);
    let fail = |h: &mut H, piece: u32, from: [u32; 2]| -> Vec<Command> {
        h.deliver(from[0], BlockKey::new(piece, 0));
        let c = h.deliver(from[1], BlockKey::new(piece, 1));
        h.hash_all(&c, false)
    };
    let banned = |c: &[Command], s: u32| {
        c.iter().any(|c| {
            *c == Command::Disconnect {
                peer: PeerSlot(s),
                why: DropReason::BadData,
            }
        })
    };
    // Peer 0 alone: banned after its second sole-source failure.
    let c = fail(&mut h, 0, [0, 0]);
    assert!(
        c.iter().any(
            |c| matches!(c, Command::Reset { strike, .. } if strike.as_slice() == [PeerSlot(0)])
        )
    );
    assert!(!banned(&c, 0));
    let c = fail(&mut h, 1, [0, 0]);
    assert!(banned(&c, 0), "two sole-source failures ban");
    // Repeated mixed-source failures do not identify either contributor.
    for p in 2..6 {
        let c = fail(&mut h, p, [1, 2]);
        assert!(
            c.iter()
                .any(|c| matches!(c, Command::Reset { strike, .. } if strike.len() == 2))
        );
        assert!(
            !banned(&c, 1) && !banned(&c, 2),
            "a mixed failure cannot justify a ban"
        );
    }
    assert_eq!(h.s.stats().bans, 1);
    assert!(h.s.peer_info(PeerSlot(1)).is_some());
    assert!(h.s.peer_info(PeerSlot(2)).is_some());
}

#[test]
fn mixed_failure_with_departed_contributor_is_not_solo() {
    let mut h = H::simple(32 * KIB as u32, 8 * MIB, 64 * MIB);
    h.join(0, None, true);
    h.unchoke(0);
    h.open(1, 0, None);
    for piece in 0..2 {
        h.join(1, None, true);
        h.unchoke(1);
        h.deliver(0, BlockKey::new(piece, 0));
        let hash = h.deliver(1, BlockKey::new(piece, 1));
        h.ev(Event::PeerLeft(PeerSlot(1)));
        h.hash_all(&hash, false);
    }
    assert_eq!(h.s.stats().pieces_failed, 2);
    assert_eq!(h.s.stats().bans, 0);
    assert!(h.s.peer_info(PeerSlot(0)).is_some());
}

#[test]
fn parole_after_two_mixed_failures_fetches_from_one_peer() {
    // DESIGN §7 parole: two equally fast peers share piece 0 until it has failed
    // twice with both contributing; then one peer owns each generation, and a
    // choked owner hands it over.
    // One 256 KiB piece, so piece 0 is all the peers are asked for. Not Fast
    // peers: a choke drops their requests.
    let mut h = H::new(256 * KIB as u32, 256 * KIB, 64 * MIB, no_dup());
    for s in 0..2 {
        h.join(s, None, false);
        h.sample(s, 10.0 * MIB as f64, ticks::ms(20));
        h.unchoke(s);
    }
    h.open(1, 0, None);
    let takers = |c: &[Command]| -> BTreeSet<u32> {
        requests(c)
            .into_iter()
            .filter(|r| r.1.piece.0 == 0)
            .map(|r| r.0)
            .collect()
    };
    let mut refill = Vec::new();
    for round in 0..2 {
        let mut hash = Vec::new();
        for b in 0..16u16 {
            hash.extend(h.deliver(u32::from(b % 2), BlockKey::new(0, b)));
        }
        refill = h.hash_all(&hash, false);
        refill.extend(h.tick());
        if round == 0 {
            assert_eq!(takers(&refill).len(), 2, "one mixed failure: no parole");
        }
    }
    let owner = *takers(&refill).iter().next().expect("piece 0 refetched");
    assert_eq!(
        takers(&refill).len(),
        1,
        "on parole one peer owns the generation"
    );
    assert_eq!(h.s.stats().bans, 0);
    let mut c = h.ev(Event::Choked(PeerSlot(owner)));
    c.extend(h.tick());
    assert_eq!(
        takers(&c).into_iter().collect::<Vec<_>>(),
        vec![1 - owner],
        "a choked owner gives way"
    );
    // The new owner sends a block and leaves: the first takes the rest.
    let k = requests_to(&c, 1 - owner)[0];
    h.deliver(1 - owner, k);
    h.ev(Event::PeerLeft(PeerSlot(1 - owner)));
    let mut c = h.unchoke(owner);
    c.extend(h.tick());
    assert!(
        requests_to(&c, owner).iter().any(|r| r.piece.0 == 0),
        "a departed contributor does not hold the piece back"
    );
}

/// Parole (DESIGN §7): piece 0 on parole; slow peer 0 (8 KB/s), the only one
/// unchoked, takes blocks of it, sends one and rejects the rest (BEP 6); then fast
/// peer 1 unchokes us. Neither parole nor the slow rule may leave the piece to
/// the other forever.
#[test]
fn parole_and_slow_rule_do_not_hold_each_other_back() {
    let mut h = H::new(256 * KIB as u32, 8 * MIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.join(1, None, true);
    h.sample(0, 8e3, ticks::ms(50));
    h.sample(1, 4e6, ticks::ms(30));
    h.s.pieces[0].mixed_fails = 2;
    h.unchoke(0);
    let mut c = h.open(1, 0, None);
    c.extend(h.tick());
    let to0: Vec<_> = requests_to(&c, 0)
        .into_iter()
        .filter(|k| k.piece.0 == 0)
        .collect();
    h.deliver(0, to0[0]);
    let mut c = Vec::new();
    for k in &to0[1..] {
        c.extend(h.reject(0, *k));
    }
    c.extend(h.unchoke(1));
    for _ in 0..600 {
        let t = h.now + ticks::ms(100);
        c.extend(h.at(t).tick());
        let mine1 = requests_to(&c, 1);
        c.clear();
        // Peer 0 keeps rejecting; peer 1 delivers at once.
        let keys0: Vec<BlockKey> = h.s.peers[0]
            .as_ref()
            .unwrap()
            .reqs
            .iter()
            .map(|e| e.key)
            .collect();
        for k in keys0 {
            c.extend(h.reject(0, k));
        }
        for k in mine1 {
            c.extend(h.deliver(1, k));
        }
        let cc = c.clone();
        c.extend(h.hash_all(&cc, true));
        if h.s.is_verified(PieceIdx(0)) {
            break;
        }
    }
    assert!(
        h.s.is_verified(PieceIdx(0)),
        "piece 0 not fetched in 60 s: {}",
        h.s.stall_debug(ReaderId(1))
    );
}

/// Parole: piece 0 on parole; slow peer 0 (8 KB/s), the only one unchoked, takes
/// blocks of it and delivers one every 2 s; fast peer 1 unchokes us. The slow
/// owner gives the generation up instead of keeping the reader for 30 s.
#[test]
fn parole_slow_owner_gives_way_to_a_much_faster_holder() {
    let mut h = H::new(256 * KIB as u32, 8 * MIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.join(1, None, true);
    h.sample(0, 8e3, ticks::ms(50));
    h.sample(1, 4e6, ticks::ms(30));
    h.s.pieces[0].mixed_fails = 2;
    h.unchoke(0);
    let mut c = h.open(1, 0, None);
    c.extend(h.tick());
    let mut q0: std::collections::VecDeque<BlockKey> = requests_to(&c, 0).into_iter().collect();
    c = h.unchoke(1);
    let mut next0 = h.now + ticks::ms(2000);
    let start = h.now;
    for _ in 0..1200 {
        let t = h.now + ticks::ms(100);
        h.at(t);
        if h.now >= next0 {
            if let Some(k) = q0.pop_front() {
                c.extend(h.deliver(0, k));
            }
            next0 = h.now + ticks::ms(2000);
        }
        c.extend(h.tick());
        q0.extend(requests_to(&c, 0));
        let mine1 = requests_to(&c, 1);
        c.clear();
        for k in mine1 {
            c.extend(h.deliver(1, k));
        }
        let cc = c.clone();
        c.extend(h.hash_all(&cc, true));
        if h.s.is_verified(PieceIdx(0)) {
            break;
        }
    }
    assert!(
        h.s.is_verified(PieceIdx(0)) && h.now - start < ticks::secs(10),
        "piece 0 verified {} after {} s: {}",
        h.s.is_verified(PieceIdx(0)),
        (h.now - start) / 1_000_000,
        h.s.stall_debug(ReaderId(1))
    );
}

/// Parole: peer 0 sent one block of the generation, then rejects every request
/// for piece 0 (BEP 6, as a peer that evicted it does) while serving other
/// pieces. It gives the generation up at its first reject, not at its snub.
#[test]
fn parole_rejecting_contributor_gives_way() {
    let mut h = H::new(256 * KIB as u32, 8 * MIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.join(1, None, true);
    h.sample(0, 2e6, ticks::ms(30));
    h.sample(1, 2e6, ticks::ms(30));
    h.s.pieces[0].mixed_fails = 2;
    h.unchoke(0);
    let mut c = h.open(1, 0, None);
    c.extend(h.tick());
    let first = requests_to(&c, 0)
        .into_iter()
        .find(|k| k.piece.0 == 0)
        .unwrap();
    c.extend(h.deliver(0, first));
    c.extend(h.unchoke(1));
    let start = h.now;
    for _ in 0..1800 {
        let t = h.now + ticks::ms(100);
        c.extend(h.at(t).tick());
        let mut next = Vec::new();
        for slot in [0u32, 1] {
            for k in requests_to(&c, slot) {
                if slot == 0 && k.piece.0 == 0 {
                    next.extend(h.reject(0, k));
                } else {
                    next.extend(h.deliver(slot, k));
                }
            }
        }
        let nn = next.clone();
        next.extend(h.hash_all(&nn, true));
        c = next;
        if h.s.is_verified(PieceIdx(0)) {
            break;
        }
    }
    assert!(
        h.s.is_verified(PieceIdx(0)) && h.now - start < ticks::secs(5),
        "piece 0 verified {} after {} ms",
        h.s.is_verified(PieceIdx(0)),
        (h.now - start) / 1000
    );
}

/// Parole: the owner (peer 0) chokes us for a moment. Its outbox is dropped
/// (local rejects), which alone costs it nothing; the choke hands the rest of
/// the generation to peer 1, and peer 0 is not asked again. What peer 0 still
/// sends of what it was asked is kept.
#[test]
fn parole_an_owner_that_chokes_us_hands_the_generation_on() {
    let mut h = H::new(256 * KIB as u32, 8 * MIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.join(1, None, true);
    h.sample(0, 2e6, ticks::ms(30));
    h.sample(1, 2e6, ticks::ms(30));
    h.s.pieces[0].mixed_fails = 2;
    h.unchoke(0);
    let mut c = h.open(1, 0, None);
    c.extend(h.tick());
    let mine: Vec<_> = requests_to(&c, 0)
        .into_iter()
        .filter(|k| k.piece.0 == 0)
        .collect();
    assert!(mine.len() >= 3, "{} requests to peer 0", mine.len());
    c = h.deliver(0, mine[0]);
    c.extend(h.unchoke(1));
    let (sent, unsent) = mine[1..].split_at(mine.len() / 2);
    for &key in sent {
        h.ev(Event::Sent {
            peer: PeerSlot(0),
            key,
        });
    }
    // The engine drops the outbox before it reports the choke, then the peer's
    // own rejects arrive.
    let g = h.generation(0);
    for &key in unsent {
        c.extend(h.ev(Event::Rejected {
            peer: PeerSlot(0),
            key,
            refused: false,
        }));
    }
    assert_eq!(h.generation(0), g, "a local drop gave the generation up");
    assert!(
        !h.s.solo_blocked(0, 0),
        "a local drop cost the owner the generation"
    );
    // Peer 0 is choking us: what it was asked before goes unanswered.
    c.retain(|cmd| {
        !matches!(
            cmd,
            Command::Request {
                peer: PeerSlot(0),
                ..
            }
        )
    });
    c.extend(h.ev(Event::Choked(PeerSlot(0))));
    assert_eq!(h.generation(0), g, "the choke dropped the generation");
    assert_eq!(h.s.stats().parole_given_up, 1);
    // A Fast peer that chokes and then serves what was on the wire anyway:
    // it was asked for those blocks, so they count.
    let before = h.s.stats().blocks_received;
    for &key in sent {
        c.extend(h.ev(Event::BlockDone {
            peer: PeerSlot(0),
            key,
            generation: g,
            dup: false,
        }));
    }
    assert_eq!(
        h.s.stats().blocks_received,
        before + sent.len() as u64,
        "a block peer 0 was asked for was dropped"
    );
    c.extend(h.unchoke(0));
    let mut from_0 = 0;
    for _ in 0..600 {
        let t = h.now + ticks::ms(100);
        c.extend(h.at(t).tick());
        let mut next = Vec::new();
        for slot in [0u32, 1] {
            for k in requests_to(&c, slot) {
                if slot == 0 && k.piece.0 == 0 {
                    from_0 += 1;
                }
                next.extend(h.deliver(slot, k));
            }
        }
        let nn = next.clone();
        next.extend(h.hash_all(&nn, true));
        c = next;
        if h.s.is_verified(PieceIdx(0)) {
            break;
        }
    }
    assert!(h.s.is_verified(PieceIdx(0)), "piece 0 never verified");
    assert_eq!(from_0, 0, "peer 0 fetched {from_0} blocks after its turn");
}

/// Parole: both holders already had a turn (`Piece::passed`). That must not
/// free them both: one of them still fetches the generation alone, so its
/// failure strikes a single peer.
#[test]
fn parole_when_every_holder_had_a_turn_one_still_owns_the_generation() {
    let mut h = H::new(256 * KIB as u32, 8 * MIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.join(1, None, true);
    h.sample(0, 2e6, ticks::ms(30));
    h.sample(1, 2e6, ticks::ms(30));
    h.s.pieces[0].mixed_fails = 2;
    h.s.pieces[0].passed.push(PeerSlot(0));
    h.s.pieces[0].passed.push(PeerSlot(1));
    h.unchoke(0);
    h.unchoke(1);
    let mut c = h.open(1, 0, None);
    let mut senders = [0u32; 2];
    for _ in 0..600 {
        let t = h.now + ticks::ms(100);
        c.extend(h.at(t).tick());
        let mut next = Vec::new();
        for slot in [0u32, 1] {
            for k in requests_to(&c, slot) {
                if k.piece.0 == 0 {
                    senders[slot as usize] += 1;
                }
                next.extend(h.deliver(slot, k));
            }
        }
        let nn = next.clone();
        next.extend(h.hash_all(&nn, true));
        c = next;
        if h.s.is_verified(PieceIdx(0)) {
            break;
        }
    }
    assert!(h.s.is_verified(PieceIdx(0)), "piece 0 never verified");
    assert!(
        senders.contains(&0),
        "both peers fetched the generation: {senders:?}"
    );
}

/// Parole: both holders give up a generation (each keeps one block back until
/// it times out), so both go to the back of the turn order in turn. Each later
/// generation must still come from one peer, so its failure is a sole one and
/// strikes that peer (reviewer's probe).
#[test]
fn parole_when_both_holders_defected_one_still_owns_each_generation() {
    let mut h = H::new(256 * KIB as u32, 256 * KIB, 64 * MIB, no_dup());
    for s in 0..2 {
        h.join(s, None, true);
        h.sample(s, 4e6, ticks::ms(20));
    }
    h.s.pieces[0].mixed_fails = 2;
    h.unchoke(0);
    let mut c = h.open(1, 0, None);
    c.extend(h.tick());
    h.unchoke(1);
    for round in 0..6 {
        let g = h.generation(0);
        let mut owner: Option<u32> = None;
        let mut lost: Option<BlockKey> = None;
        let mut takers = std::collections::BTreeSet::new();
        let mut hashc = Vec::new();
        let mut n = 0;
        while h.generation(0) == g && n < 400 {
            n += 1;
            for (s, k, _) in requests(&c) {
                if k.piece.0 != 0 {
                    continue;
                }
                takers.insert(s);
                // In the first two generations the owner keeps its first block.
                if round < 2 && owner.is_none() {
                    owner = Some(s);
                    lost = Some(k);
                    continue;
                }
                if Some(k) == lost && Some(s) == owner {
                    continue;
                }
                let mut o = h.deliver(s, k);
                hashc.append(&mut o);
            }
            c.clear();
            if !hashc.is_empty() {
                let hc = std::mem::take(&mut hashc);
                c.extend(h.hash_all(&hc, false));
                c.extend(hc);
            }
            if h.generation(0) != g {
                break;
            }
            let t = h.now + ticks::ms(100);
            c.extend(h.at(t).tick());
        }
        assert_ne!(
            h.generation(0),
            g,
            "round {round}: generation never completed"
        );
        if round >= 2 {
            assert_eq!(
                takers.len(),
                1,
                "round {round}: generation fetched by {takers:?}, passed {:?}",
                h.s.pieces[0].passed
            );
        }
    }
    let struck = (0..2).any(|s| h.s.peers[s].as_ref().is_none_or(|p| p.strikes_sole > 0));
    assert!(struck, "nobody struck, passed {:?}", h.s.pieces[0].passed);
}

/// Parole: the fastest holder (peer 0) evicted the piece and rejects it. It
/// gives the generation up, and one of the slower holders owns the next one
/// instead of both fetching it (a mixed generation again).
#[test]
fn parole_a_fast_rejecting_holder_leaves_the_generation_to_one_peer() {
    let mut h = H::new(256 * KIB as u32, 8 * MIB, 64 * MIB, no_dup());
    for s in 0..3 {
        h.join(s, None, true);
    }
    h.sample(0, 4e6, ticks::ms(20));
    h.sample(1, 1e5, ticks::ms(20));
    h.sample(2, 1e5, ticks::ms(20));
    h.s.pieces[0].mixed_fails = 2;
    for s in 0..3 {
        h.unchoke(s);
    }
    let mut c = h.open(1, 0, None);
    c.extend(h.tick());
    let to0: Vec<_> = requests_to(&c, 0)
        .into_iter()
        .filter(|k| k.piece.0 == 0)
        .collect();
    assert!(!to0.is_empty(), "the fastest holder is asked first");
    assert!(
        requests(&c).iter().all(|r| r.1.piece.0 != 0 || r.0 == 0),
        "nobody else before it refuses"
    );
    let mut c = Vec::new();
    for k in to0 {
        c.extend(h.reject(0, k));
    }
    let mut takers = BTreeSet::new();
    for _ in 0..20 {
        let t = h.now + ticks::ms(100);
        c.extend(h.at(t).tick());
        for r in requests(&c) {
            if r.1.piece.0 == 0 {
                assert_ne!(r.0, 0, "a peer that rejected is not asked again");
                takers.insert(r.0);
            }
        }
        c.clear();
    }
    assert_eq!(takers.len(), 1, "one slow holder owns it: {takers:?}");
}

/// Parole: fast peer 0 delivered all of the generation but one block, whose
/// request timed out. Peer 0 hands the generation on, and slow peer 1 gets the
/// lost block: neither the slow rule nor parole keeps it for peer 0.
#[test]
fn parole_a_timed_out_fast_owner_hands_the_rest_to_a_slow_one() {
    // One piece, so the slow peer has room for nothing else.
    let mut h = H::new(256 * KIB as u32, 256 * KIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.join(1, None, true);
    h.sample(0, 4e6, ticks::ms(20));
    h.sample(1, 1e5, ticks::ms(20));
    h.s.pieces[0].mixed_fails = 2;
    h.unchoke(0);
    let mut c = h.open(1, 0, Some(4_000_000));
    c.extend(h.tick());
    let to0: Vec<_> = requests_to(&c, 0)
        .into_iter()
        .filter(|k| k.piece.0 == 0)
        .collect();
    assert_eq!(to0.len(), 16, "the fast peer takes the whole piece");
    h.unchoke(1);
    let g = h.generation(0);
    for k in &to0[..15] {
        h.deliver(0, *k);
    }
    let mut got = false;
    for _ in 0..100 {
        let t = h.now + ticks::ms(100);
        let c = h.at(t).tick();
        if requests_to(&c, 1).contains(&to0[15]) {
            got = true;
            break;
        }
        assert!(requests_to(&c, 0).iter().all(|k| k.piece.0 != 0));
    }
    assert!(got, "the lost block never went to peer 1");
    assert_eq!(h.generation(0), g, "the generation was dropped");
    assert_eq!(h.s.stats().parole_given_up, 1);
}

#[test]
fn snub_and_timeout_rules() {
    // Timeout = clamp(4 x RTT, 2 s, 15 s); the block is reassigned and the old
    // request stays open.
    let mut h = H::new(256 * KIB as u32, 64 * MIB, 256 * MIB, no_dup());
    h.join(0, None, true);
    h.sample(0, 20.0 * MIB as f64, ticks::ms(50));
    h.unchoke(0);
    let c = h.open(1, 0, None);
    let to_a: BTreeSet<BlockKey> = requests_to(&c, 0).into_iter().collect();
    h.join(1, None, true);
    h.sample(1, MIB as f64, ticks::ms(80));
    h.unchoke(1);
    let t0 = T0;
    h.at(t0 + ticks::ms(1990));
    let c = h.tick();
    assert!(
        requests_to(&c, 1).iter().all(|k| !to_a.contains(k)),
        "no reassignment before 2 s"
    );
    h.at(t0 + ticks::secs(2));
    let c = h.tick();
    assert!(h.s.stats().timeouts > 0);
    let re: Vec<BlockKey> = requests_to(&c, 1)
        .into_iter()
        .filter(|k| to_a.contains(k))
        .collect();
    assert!(!re.is_empty(), "timed-out blocks are reassigned");
    assert!(!c.iter().any(|c| matches!(
        c,
        Command::Cancel {
            peer: PeerSlot(0),
            ..
        } | Command::Retract {
            peer: PeerSlot(0),
            ..
        }
    )));
    // 3 timeouts without data: snubbed, depth 1, no critical work.
    let info = h.s.peer_info(PeerSlot(0)).unwrap();
    assert!(info.snubbed && info.depth == 1);
    // A late block from the old request is still accepted, and un-snubs.
    let before = h.s.stats().blocks_received;
    h.deliver(0, *to_a.iter().next().unwrap());
    assert_eq!(h.s.stats().blocks_received, before + 1);
    assert!(!h.s.peer_info(PeerSlot(0)).unwrap().snubbed);

    // 15 s without a block while requests are outstanding: snubbed.
    let cfg = SchedConfig {
        req_timeout_min: ticks::secs(20),
        req_timeout_max: ticks::secs(30),
        ..no_dup()
    };
    let mut h = H::new(256 * KIB as u32, 64 * MIB, 256 * MIB, cfg);
    h.join(0, None, true);
    h.sample(0, 20.0 * MIB as f64, ticks::ms(50));
    h.unchoke(0);
    h.open(1, 0, None);
    h.at(T0 + ticks::ms(14_900));
    h.tick();
    assert!(!h.s.peer_info(PeerSlot(0)).unwrap().snubbed);
    let wake = h.s.next_wakeup().unwrap();
    assert_eq!(wake, T0 + ticks::secs(15), "the silence rule is a timer");
    h.at(wake);
    h.tick();
    assert!(h.s.peer_info(PeerSlot(0)).unwrap().snubbed);
    // 60 s unchoked without data: disconnected.
    let mut seen = None;
    while seen.is_none() {
        let Some(w) = h.s.next_wakeup() else { break };
        assert!(w <= T0 + ticks::secs(60));
        h.at(w);
        let c = h.tick();
        if c.contains(&Command::Disconnect {
            peer: PeerSlot(0),
            why: DropReason::Idle,
        }) {
            seen = Some(h.now);
        }
    }
    assert_eq!(seen, Some(T0 + ticks::secs(60)));
    assert!(h.s.peer_info(PeerSlot(0)).is_none());
}

#[test]
fn watchdog_ladder_steps() {
    let mut h = H::simple(256 * KIB as u32, 64 * MIB, 64 * MIB);
    // A holder that keeps choking us, and no one else.
    h.join(0, None, true);
    h.open(1, 0, None);
    let t0 = h.now;
    h.ev(Event::ReaderWaiting {
        id: ReaderId(1),
        piece: PieceIdx(0),
    });
    let mut events: Vec<(u64, Command)> = Vec::new();
    while let Some(w) = h.s.next_wakeup() {
        assert!(w <= t0 + ticks::secs(31), "runaway timer at {w}");
        h.at(w);
        for c in h.tick() {
            events.push((h.now - t0, c));
        }
    }
    let when = |f: &dyn Fn(&Command) -> bool| events.iter().find(|e| f(&e.1)).map(|e| e.0);
    assert_eq!(
        when(&|c| matches!(c, Command::Escalate { level: 1, .. })),
        Some(ticks::secs(1))
    );
    assert_eq!(
        when(&|c| matches!(c, Command::Escalate { level: 2, .. })),
        Some(ticks::secs(3))
    );
    assert_eq!(
        when(&|c| *c == Command::Discover(Poke::Stall)),
        Some(ticks::secs(3))
    );
    assert_eq!(
        when(&|c| *c
            == Command::Interest {
                peer: PeerSlot(0),
                on: true
            }),
        Some(ticks::secs(3))
    );
    assert_eq!(
        when(&|c| matches!(c, Command::Escalate { level: 3, .. })),
        Some(ticks::secs(10))
    );
    let fail = when(&|c| matches!(c, Command::Fail { .. })).unwrap();
    assert!(
        fail.abs_diff(ticks::secs(30)) <= ticks::ms(250),
        "Fail at {fail}"
    );
    assert!(events.iter().any(|e| e.1
        == Command::Fail {
            reader: ReaderId(1),
            err: StreamError::StallTimeout {
                holders: 1,
                peers: 1,
                cause: StallCause::NoProgress,
            }
        }));
    assert!(
        h.s.reader_info(ReaderId(1)).is_none(),
        "the failed reader is gone"
    );
    assert_eq!(h.s.next_wakeup(), None, "idle afterwards");
}

/// Wait on piece 0 with one unchoked holder, feed it a block every `every` until
/// `feed_until` (after the wait began), and return when the reader failed and why.
fn watchdog_fail_with_blocks(every: Tick, feed_until: Tick) -> (Tick, StallCause) {
    let cfg = SchedConfig {
        stall_hard_limit: ticks::secs(300),
        ..SchedConfig::default()
    };
    let mut h = H::new(MIB as u32, 64 * MIB, 64 * MIB, cfg);
    h.join(0, None, true);
    h.unchoke(0);
    h.open(1, 0, None);
    h.at(h.now + ticks::ms(10)).tick();
    let t0 = h.now;
    h.ev(Event::ReaderWaiting {
        id: ReaderId(1),
        piece: PieceIdx(0),
    });
    let mut feed = t0 + every;
    let mut block = 0u16;
    loop {
        let w = h.s.next_wakeup().unwrap_or(NEVER).min(feed);
        assert!(w <= t0 + ticks::secs(400), "never failed");
        h.at(w);
        let cmds = if w == feed && feed <= t0.saturating_add(feed_until) {
            feed += every;
            block += 1;
            h.deliver(
                0,
                BlockKey {
                    piece: PieceIdx(0),
                    block: block - 1,
                },
            )
        } else {
            if w == feed {
                feed = NEVER;
            }
            h.tick()
        };
        for c in cmds {
            if let Command::Fail {
                err: StreamError::StallTimeout { cause, .. },
                ..
            } = c
            {
                return (h.now - t0, cause);
            }
        }
    }
}

#[test]
fn watchdog_spares_a_piece_still_arriving_until_the_hard_limit() {
    // One block of a 1 MiB piece every 20 s: never 30 s without progress, so only
    // the hard limit ends the wait.
    let (at, cause) = watchdog_fail_with_blocks(ticks::secs(20), NEVER);
    assert_eq!((at, cause), (ticks::secs(300), StallCause::HardLimit));
}

#[test]
fn watchdog_counts_the_stall_timeout_from_the_last_block() {
    // Blocks for 40 s, then silence: fails 30 s after the last block.
    let (at, cause) = watchdog_fail_with_blocks(ticks::secs(20), ticks::secs(40));
    assert_eq!((at, cause), (ticks::secs(70), StallCause::NoProgress));
}

// ---- M3 real-swarm tuning ----

/// A reader that reads flat out never yields a playback sample (it always waited),
/// but its deadlines must follow how fast it actually advances.
#[test]
fn deadline_follows_advance_rate() {
    let pl = 256 * KIB;
    let mut h = H::simple(pl as u32, 2048 * MIB, 64 * MIB);
    h.join(0, None, true);
    h.unchoke(0);
    h.sample(0, 20e6, ticks::ms(50));
    h.open(1, 0, None);
    let mut pos = 0u64;
    for _ in 0..20 {
        let t = h.now + ticks::ms(200);
        h.at(t);
        // The swarm keeps supplying ~20 MB/s (the advance rate is clamped to it).
        h.sample(0, 20e6, ticks::ms(50));
        h.ev(Event::ReaderWaiting {
            id: ReaderId(1),
            piece: PieceIdx((pos / pl) as u32),
        });
        pos += 4 * MIB;
        h.moved(1, pos);
    }
    let r = &h.s.readers[0];
    assert!(r.adv_rate > 10e6, "advance rate {}", r.adv_rate);
    let dl = r.deadline_secs(pos + 20 * MIB, &h.s.cfg);
    assert!(
        dl < 2.0,
        "20 MiB ahead at ~20 MB/s is due in ~1 s, not {dl:.1} s"
    );
}

/// A player draining bytes already in memory advances at RAM speed. That must
/// neither stretch the urgent range past the window (everything up to the end of
/// the want ranges is protected, so the cache filled with unevictable pieces far
/// ahead and the critical piece got no memory: a real-swarm stall) nor make the
/// advance rate exceed what the swarm can supply.
#[test]
fn ram_speed_advance_stays_in_window() {
    let pl = 256 * KIB;
    let cap = 64 * MIB;
    let mut h = H::simple(pl as u32, 2048 * MIB, cap);
    h.join(0, None, true);
    h.unchoke(0);
    h.sample(0, 20e6, ticks::ms(50));
    h.open(1, 0, None);
    let mut pos = 0u64;
    for _ in 0..200 {
        let t = h.now + ticks::ms(15);
        h.at(t);
        // The swarm keeps supplying ~20 MB/s.
        h.sample(0, 20e6, ticks::ms(50));
        // Half the window every 15 ms (a continuation, not a seek): several
        // hundred MB/s, as when the player drains pieces already in memory.
        pos += (h.s.readers[0].window / 2).max(256 * KIB);
        h.moved(1, pos);
    }
    let r = &h.s.readers[0];
    let supply = h.s.supply_rate(h.now);
    assert!(
        r.adv_rate <= 2.0 * supply + 1.0,
        "advance rate {:.0} MB/s with {:.0} MB/s supply",
        r.adv_rate / 1e6,
        supply / 1e6
    );
    assert!(
        r.rate <= 2.0 * supply + 1.0,
        "playback rate {:.0} MB/s with {:.0} MB/s supply",
        r.rate / 1e6,
        supply / 1e6
    );
    let urg_bytes = (r.ranges[1].end as u64).saturating_sub(r.pos / pl) * pl;
    assert!(
        urg_bytes <= cap + pl,
        "urgent range spans {} MiB with a {} MiB cache",
        urg_bytes / MIB,
        cap / MIB
    );
    let win_end = ((r.pos + r.window).div_ceil(pl)) as u32;
    assert!(
        r.ranges[1].end <= win_end.max(r.ranges[0].end),
        "urgent {:?} past window end {win_end}",
        r.ranges[1]
    );
    let protected: u64 = r.prot.iter().map(|x| (x.end - x.start) as u64 * pl).sum();
    assert!(
        protected <= cap,
        "protects {} MiB with a {} MiB cap",
        protected / MIB,
        cap / MIB
    );
}

/// Drive reader 1 forward by `step` every 200 ms for `n` turns while the torrent
/// download rate reads `dl`. Each turn the reader first reports waiting, as a reader
/// that reads flat out does (so it never yields a playback sample).
fn advance_waiting(h: &mut H, pos: &mut u64, step: u64, dl: f64, n: usize) {
    let pl = h.s.lay.piece_len;
    for _ in 0..n {
        let t = h.now + ticks::ms(200);
        h.at(t);
        h.sample(0, 40e6, ticks::ms(50));
        let now = h.now;
        h.s.rate_dl.force(dl, now);
        h.ev(Event::ReaderWaiting {
            id: ReaderId(1),
            piece: PieceIdx((*pos / pl) as u32),
        });
        *pos += step;
        h.moved(1, *pos);
    }
}

/// A download-bound reader (it consumes about what arrives) has no playback
/// sample, so its play-rate window stays at 8 Mbit/s x 20 s. Its fetch range must
/// still reach its cache share, or peers holding nothing in a 19 MiB window idle
/// under partial availability. The urgent span keeps the play-rate window.
#[test]
fn download_bound_reader_reads_ahead_to_its_share() {
    let pl = 256 * KIB;
    let cap = 64 * MIB;
    let mut h = H::simple(pl as u32, 2048 * MIB, cap);
    h.join(0, None, true);
    h.unchoke(0);
    h.open(1, 0, None);
    let mut pos = 0;
    // 4 MiB per 200 ms is ~21 MB/s against a 25 MB/s download: rho ~1.2.
    advance_waiting(&mut h, &mut pos, 4 * MIB, 25e6, 30);
    let info = h.s.reader_info(ReaderId(1)).unwrap();
    assert!(h.s.readers[0].bulk, "rho ~1.2 is download-bound");
    assert!(!h.s.readers[0].rate_sampled);
    assert!(
        info.readahead_bytes >= 40 * MIB,
        "readahead {} MiB should reach the share of a 64 MiB cache",
        info.readahead_bytes >> 20
    );
    assert!(
        info.readahead_bytes <= cap * 95 / 100,
        "R2b still bounds it"
    );
    assert!(
        info.window < info.readahead_bytes,
        "play-rate window {}",
        info.window
    );
    let urg_end = h.s.lay.piece_start(info.urgent.end as usize);
    assert!(
        urg_end <= pos + info.window + pl,
        "urgent work stays inside the play-rate window"
    );
    let ra_end = h.s.lay.piece_start(info.readahead.end as usize);
    assert!(
        ra_end >= pos + 40 * MIB,
        "readahead range follows the extent"
    );
}

/// The R2b bound on the readahead extents of the open download-bound readers:
/// `min(bulk share x cap, cap - keep_behind - 1 piece) - pinned - critical`.
fn r2b_bound(h: &H) -> u64 {
    let cfg = h.s.config();
    let (cap, pl) = (h.s.cap_bytes(), h.s.lay.piece_len);
    let keep_behind = cfg
        .keep_behind
        .min(((1.0 - cfg.readahead_share) * cap as f64) as u64);
    let room = ((cap as f64 * cfg.bulk_readahead_share) as u64).min(cap - keep_behind - pl);
    // Pins count once per file, as in `replan`; every reader here reads file 0.
    let pinned = h.s.readers.first().map_or(0, |r| r.pinned_bytes);
    let crit = h.s.readers.iter().filter(|r| r.active()).count() as u64
        * (cfg.critical_bytes.div_ceil(pl) + 1)
        * pl;
    room - pinned - crit
}

/// One download-bound reader at `cap` under `cfg`, driven as in
/// `download_bound_reader_reads_ahead_to_its_share`.
fn bulk_reader(cfg: SchedConfig, cap: u64) -> H {
    let mut h = H::new((256 * KIB) as u32, 2048 * MIB, cap, cfg);
    h.join(0, None, true);
    h.unchoke(0);
    h.open(1, 0, None);
    let mut pos = 0;
    advance_waiting(&mut h, &mut pos, 4 * MIB, 25e6, 30);
    assert!(h.s.readers[0].bulk, "rho ~1.2 is download-bound");
    h
}

/// R2b: a download-bound reader's readahead extent grows past the R2 share to
/// the bulk share, less what is kept behind it, a piece to make progress with,
/// the pins and the critical ranges. Its window, urgent span and protection of
/// what lies behind it are those of R2.
#[test]
fn bulk_readahead_r2b() {
    let r2 = SchedConfig {
        bulk_readahead_share: SchedConfig::default().readahead_share,
        ..SchedConfig::default()
    };
    for cap in [32 * MIB, 64 * MIB] {
        let h = bulk_reader(SchedConfig::default(), cap);
        let r = &h.s.readers[0];
        let bound = r2b_bound(&h);
        assert!(
            r.readahead <= bound,
            "{} MiB cap: readahead {} > R2b bound {}",
            cap >> 20,
            r.readahead,
            bound
        );
        let info = h.s.reader_info(ReaderId(1)).unwrap();
        let old = bulk_reader(r2.clone(), cap);
        let old_info = old.s.reader_info(ReaderId(1)).unwrap();
        assert_eq!(info.window, old_info.window, "window keeps R2");
        assert_eq!(info.window_secs, old_info.window_secs);
        assert_eq!(info.urgent, old_info.urgent, "urgent span keeps R2");
        assert_eq!(info.critical, old_info.critical);
        assert_eq!(
            r.prot.first().map(|x| x.start),
            old.s.readers[0].prot.first().map(|x| x.start),
            "what is kept behind keeps R2"
        );
        if cap == 64 * MIB {
            let crit = (h.s.config().critical_bytes.div_ceil(256 * KIB) + 1) * 256 * KIB;
            let r2 = cap * 8 / 10 - r.pinned_bytes - crit;
            assert!(
                r.readahead > r2,
                "readahead {} MiB should pass the R2 share",
                r.readahead >> 20
            );
        }
    }
}

/// A reader that is not download-bound gets the same extent with or without the
/// bulk share: R2b never applies to it.
#[test]
fn bulk_share_leaves_players_alone() {
    let run = |bulk_readahead_share: f64| {
        let cfg = SchedConfig {
            bulk_readahead_share,
            ..SchedConfig::default()
        };
        let mut h = H::new((256 * KIB) as u32, 2048 * MIB, 64 * MIB, cfg);
        h.join(0, None, true);
        h.unchoke(0);
        h.open(1, 0, None);
        let mut pos = 0;
        // ~2.6 MB/s against a 40 MB/s download: well ahead of the swarm.
        advance_waiting(&mut h, &mut pos, 512 * KIB, 40e6, 30);
        assert!(!h.s.readers[0].bulk);
        h.s.reader_info(ReaderId(1)).unwrap()
    };
    let (with, without) = (run(0.95), run(0.8));
    assert_eq!(with.readahead_bytes, without.readahead_bytes);
    assert_eq!(with.readahead, without.readahead);
    assert_eq!(with.urgent, without.urgent);
}

/// Two download-bound readers split the bulk share: their extents together stay
/// inside the R2b bound.
#[test]
fn bulk_readers_share_r2b() {
    let pl = 256 * KIB;
    let cap = 64 * MIB;
    let mut h = H::simple(pl as u32, 2048 * MIB, cap);
    h.join(0, None, true);
    h.unchoke(0);
    h.open(1, 0, None);
    h.open(2, 1024 * MIB, None);
    let mut pos = [0, 1024 * MIB];
    for _ in 0..30 {
        let t = h.now + ticks::ms(200);
        h.at(t);
        h.sample(0, 40e6, ticks::ms(50));
        let now = h.now;
        h.s.rate_dl.force(12e6, now);
        for (i, pos) in pos.iter_mut().enumerate() {
            let id = i as u64 + 1;
            h.ev(Event::ReaderWaiting {
                id: ReaderId(id),
                piece: PieceIdx((*pos / pl) as u32),
            });
            // ~10.5 MB/s each against a 12 MB/s download: rho ~1.1.
            *pos += 2 * MIB;
            h.moved(id, *pos);
        }
    }
    assert!(h.s.readers.iter().all(|r| r.bulk), "both download-bound");
    let total: u64 = h.s.readers.iter().map(|r| r.readahead).sum();
    let bound = r2b_bound(&h);
    assert!(total <= bound, "readahead {total} > R2b bound {bound}");
}

/// A player well ahead of the swarm (rho ~16) keeps its play-rate window even
/// though it waited after each move: queuing further ahead only delays its next
/// seek behind peers that ignore cancels.
#[test]
fn player_ahead_of_swarm_keeps_its_window() {
    let pl = 256 * KIB;
    let mut h = H::simple(pl as u32, 2048 * MIB, 64 * MIB);
    h.join(0, None, true);
    h.unchoke(0);
    h.open(1, 0, None);
    let mut pos = 0;
    // 512 KiB per 200 ms is ~2.6 MB/s against a 40 MB/s download.
    advance_waiting(&mut h, &mut pos, 512 * KIB, 40e6, 30);
    let info = h.s.reader_info(ReaderId(1)).unwrap();
    assert!(!h.s.readers[0].bulk);
    assert_eq!(info.readahead_bytes, info.window);
}

/// A flat-out client that reconnects with a new Range (close, then re-open inside
/// the plan) is the same consumer: its readahead extent must survive the handover,
/// or what it just fetched far ahead loses protection and is evicted first.
#[test]
fn continuation_keeps_the_readahead_extent() {
    let pl = 256 * KIB;
    let mut h = H::simple(pl as u32, 2048 * MIB, 64 * MIB);
    h.join(0, None, true);
    h.unchoke(0);
    h.open(1, 0, None);
    let mut pos = 0;
    advance_waiting(&mut h, &mut pos, 4 * MIB, 25e6, 30);
    let before = h.s.reader_info(ReaderId(1)).unwrap().readahead_bytes;
    assert!(before >= 40 * MIB);
    h.ev(Event::ReaderClosed(ReaderId(1)));
    // A new HTTP request is a new reader id.
    h.open(2, pos + MIB, None);
    let r = h.s.readers.iter().find(|r| r.id == ReaderId(2)).unwrap();
    assert!(r.bulk, "download-bound state handed over");
    assert_eq!(r.readahead, before, "extent kept across the reconnect");
}

/// A reader draining cached data advances at RAM speed but never waits: it is not
/// download-bound, so its readahead and share stay on the (clamped) play rate.
#[test]
fn cache_drain_is_not_download_bound() {
    let pl = 256 * KIB;
    let mut h = H::simple(pl as u32, 2048 * MIB, 64 * MIB);
    h.join(0, None, true);
    h.unchoke(0);
    h.open(1, 0, None);
    h.open(2, 1024 * MIB, Some(MIB));
    let mut pos = 0;
    for _ in 0..30 {
        let t = h.now + ticks::ms(100);
        h.at(t);
        h.sample(0, 20e6, ticks::ms(50));
        let now = h.now;
        h.s.rate_dl.force(20e6, now);
        // 16 MiB per 100 ms without waiting: ~170 MB/s from memory.
        pos += 16 * MIB;
        h.moved(1, pos);
    }
    let r1 = h.s.readers.iter().find(|r| r.id == ReaderId(1)).unwrap();
    assert!(!r1.bulk, "a reader that never waits is not download-bound");
    assert_eq!(
        r1.readahead, r1.window,
        "no extension beyond the play-rate window"
    );
}

/// A download-bound reader that waited on a gap drains everything completed
/// behind it in one jump, which can pass the play-rate window. Inside the
/// readahead extent that is a continuation, not a seek: no cancel sweep, and the
/// download-bound state survives.
#[test]
fn drain_past_the_window_is_a_continuation() {
    let pl = 256 * KIB;
    let mut h = H::simple(pl as u32, 2048 * MIB, 64 * MIB);
    h.join(0, None, true);
    h.unchoke(0);
    h.open(1, 0, None);
    let mut pos = 0;
    advance_waiting(&mut h, &mut pos, 4 * MIB, 25e6, 30);
    let r = &h.s.readers[0];
    assert!(r.bulk);
    let (window, ahead, seek_pos) = (r.window, r.readahead, r.seek_pos);
    let jump = window + 8 * MIB;
    assert!(
        jump < ahead,
        "test needs window {window} < jump < readahead {ahead}"
    );
    h.moved(1, pos + jump);
    let r = &h.s.readers[0];
    assert!(r.bulk, "still download-bound");
    assert_eq!(r.seek_pos, seek_pos, "not treated as a seek");
}

/// A seek starts a new measurement: the download-bound state and the consumption
/// estimate restart from the new position.
#[test]
fn seek_resets_the_download_bound_state() {
    let pl = 256 * KIB;
    let mut h = H::simple(pl as u32, 2048 * MIB, 64 * MIB);
    h.join(0, None, true);
    h.unchoke(0);
    h.open(1, 0, None);
    let mut pos = 0;
    advance_waiting(&mut h, &mut pos, 4 * MIB, 25e6, 30);
    assert!(h.s.readers[0].bulk);
    h.moved(1, 1500 * MIB);
    let r = &h.s.readers[0];
    assert!(!r.bulk);
    assert_eq!(r.adv_estimate(h.now), 0.0);
    let info = h.s.reader_info(ReaderId(1)).unwrap();
    assert_eq!(info.readahead_bytes, info.window);
}

/// The download-bound state has hysteresis: entered at rho <= 1.5, kept up to
/// rho 3, left above it. A rho hovering near 1.5 (seedpipe downloads past the
/// gaps it waits on) must not resize the protected range every turn: each shrink
/// left pieces fetched beyond the window unprotected and first to be evicted.
#[test]
fn download_bound_state_has_hysteresis() {
    let pl = 256 * KIB;
    let mut h = H::simple(pl as u32, 2048 * MIB, 64 * MIB);
    h.join(0, None, true);
    h.unchoke(0);
    h.open(1, 0, None);
    let mut pos = 0;
    advance_waiting(&mut h, &mut pos, 4 * MIB, 25e6, 30);
    assert!(h.s.readers[0].bulk);
    // ~21 MB/s against 40 MB/s: rho ~1.9, between the thresholds.
    advance_waiting(&mut h, &mut pos, 4 * MIB, 40e6, 10);
    assert!(h.s.readers[0].bulk, "kept between the thresholds");
    let kept = h.s.reader_info(ReaderId(1)).unwrap().readahead_bytes;
    assert!(kept >= 40 * MIB, "extent kept: {} MiB", kept >> 20);
    // ~21 MB/s against 100 MB/s: rho ~5.
    advance_waiting(&mut h, &mut pos, 4 * MIB, 100e6, 10);
    assert!(!h.s.readers[0].bulk, "left above rho 3");
    let info = h.s.reader_info(ReaderId(1)).unwrap();
    assert_eq!(info.readahead_bytes, info.window);
}

#[test]
fn fast_readers_keep_urgent_work_inside_their_cache_shares() {
    let pl = 256 * KIB;
    let mut h = H::simple(pl as u32, 512 * MIB, 64 * MIB);
    for (id, pos) in [(1, 8 * MIB + BLOCK), (2, 256 * MIB + BLOCK)] {
        h.open(id, pos, Some(60 * MIB));
    }

    for reader in &h.s.readers {
        let window_end = (reader.pos + reader.window).div_ceil(pl) as u32;
        assert!(!reader.ranges[1].is_empty());
        assert_eq!(reader.ranges[1].end, window_end);
        assert!(!reader.protects(window_end));
    }
}

/// A stalled reader's widened duplicates cover every missing block of the waited
/// piece, not only the first one (it used to stop at the first block whose holders
/// were all used, leaving the rest of the piece on the slow peer alone).
#[test]
fn wide_dup_covers_every_missing_block() {
    let mut h = H::simple(256 * KIB as u32, 256 * MIB, 64 * MIB);
    h.join(0, None, true);
    h.sample(0, 8e3, ticks::ms(200));
    h.unchoke(0);
    let first = requests_to(&h.open(1, 0, None), 0);
    let on_slow: BTreeSet<u16> = first
        .iter()
        .filter(|k| k.piece.0 == 0)
        .map(|k| k.block)
        .collect();
    assert!(on_slow.len() >= 2, "slow peer got {on_slow:?}");
    for s in 1..4 {
        h.join(s, None, true);
        h.sample(s, 5e6, ticks::ms(30));
    }
    h.ev(Event::ReaderWaiting {
        id: ReaderId(1),
        piece: PieceIdx(0),
    });
    let mut cmds = Vec::new();
    for s in 1..4 {
        cmds.extend(h.unchoke(s));
    }
    let t = h.now + ticks::ms(1100);
    cmds.extend(h.at(t).tick());
    // Fast peers are full with later critical pieces; as each delivers one of
    // those, the freed slot should go to the piece the player waits on.
    let mut outstanding: Vec<std::collections::VecDeque<BlockKey>> = (0..4)
        .map(|s| {
            requests_to(&cmds, s)
                .into_iter()
                .filter(|k| k.piece.0 != 0)
                .collect()
        })
        .collect();
    let mut all = cmds.clone();
    for _ in 0..16 {
        let t = h.now + ticks::ms(30);
        h.at(t);
        for s in 1..4u32 {
            if let Some(k) = outstanding[s as usize].pop_front() {
                let c = h.deliver(s, k);
                for (ps, q) in (1..4u32).map(|ps| (ps, requests_to(&c, ps))) {
                    outstanding[ps as usize].extend(q.into_iter().filter(|k| k.piece.0 != 0));
                }
                all.extend(c);
            }
        }
        all.extend(h.tick());
    }
    let copied: BTreeSet<u16> = (1..4)
        .flat_map(|s| requests_to(&all, s))
        .filter(|k| k.piece.0 == 0)
        .map(|k| k.block)
        .collect();
    let missing: Vec<u16> = on_slow.difference(&copied).copied().collect();
    assert!(
        missing.is_empty(),
        "blocks {missing:?} of the waited piece stay on the slow peer alone"
    );
}

/// The slow rule compares a peer's eta with the block's deadline, not with the
/// lowest-latency peer: a 25 MB/s peer at 210 ms keeps everything due later than
/// it can deliver, and only loses blocks due sooner than that.
#[test]
fn slow_rule_is_deadline_aware() {
    let mut h = H::simple(256 * KIB as u32, 512 * MIB, 64 * MIB);
    h.join(0, None, true);
    h.join(1, None, true);
    h.unchoke(0);
    h.unchoke(1);
    h.sample(0, 25e6, ticks::ms(210));
    h.sample(1, 0.7e6, ticks::ms(40));
    // Snapshots with empty queues (no reader, so nothing is filled after them).
    h.tick();
    // Imminent block: the close slow peer makes it, the far fast one does not.
    assert!(h.s.slow_skip(0, 5, 0.1, false));
    // Due in 1 s or 5 s: the fast peer is not held back (the old ratio rule held
    // it back up to the 10 s horizon).
    assert!(!h.s.slow_skip(0, 5, 1.0, false));
    assert!(!h.s.slow_skip(0, 5, 5.0, false));
}

/// A slow peer is not handed a piece it cannot finish before the piece is due,
/// whatever the deadline (there used to be a 10 s horizon beyond which anything
/// went), and when nobody can meet a deadline the much faster holder gets it
/// rather than whichever peer is filled first.
#[test]
fn slow_peer_not_handed_a_piece_it_cannot_finish() {
    let mut h = H::new(256 * KIB as u32, 512 * MIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.join(1, None, true);
    h.sample(0, 8e3, ticks::ms(50));
    h.sample(1, 4e6, ticks::ms(30));
    h.unchoke(0);
    h.unchoke(1);
    h.tick();
    // 256 KiB at 8 KB/s is ~32 s; due in 15 s, and the fast peer makes it.
    assert!(h.s.slow_skip(0, 40, 15.0, true));
    // Due in 60 s: the slow peer finishes in time and may take it.
    assert!(!h.s.slow_skip(0, 40, 60.0, true));
    // Nobody makes 10 ms; the 4 MB/s peer is far faster, so it gets the piece.
    assert!(h.s.slow_skip(0, 40, 0.01, true));
    assert!(!h.s.slow_skip(1, 40, 0.01, true));

    // In a real fill, the slow peer only gets readahead it can finish in time.
    let mut cmds = h.open(1, 0, None);
    for _ in 0..5 {
        let t = h.now + ticks::ms(100);
        cmds.extend(h.at(t).tick());
    }
    let pl = 256 * KIB;
    for k in requests_to(&cmds, 0) {
        let dl = h.s.readers[0].deadline_secs(k.piece.0 as u64 * pl, &h.s.cfg);
        assert!(
            dl >= 30.0,
            "slow peer got piece {} due in {dl:.1} s",
            k.piece.0
        );
    }
}

/// A sampled slow peer that recovers from a snub goes back to the depth its rate
/// supports, not to slow start (depth 8, plus 8 more when boosted, was how an 8
/// KB/s peer came to hold a whole piece).
#[test]
fn unsnub_of_sampled_slow_peer_keeps_bdp_depth() {
    let mut h = H::new(256 * KIB as u32, 512 * MIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.sample(0, 8e3, ticks::ms(50));
    h.unchoke(0);
    h.tick();
    h.s.peers[0].as_mut().unwrap().snubbed = true;
    let c = h.open(1, 0, None);
    let k = *requests_to(&c, 0)
        .first()
        .expect("a snubbed peer still gets one");
    h.deliver(0, k);
    let now = h.now;
    let pr = h.s.peers[0].as_ref().unwrap();
    assert!(!pr.snubbed);
    assert!(!pr.slow_start, "unsnub restarted slow start");
    assert!(
        pr.fill_depth(&h.s.cfg, now) <= h.s.cfg.depth_min_blocks,
        "depth {} at 8 KB/s",
        pr.fill_depth(&h.s.cfg, now)
    );
}

/// The capacity a peer showed while busy survives idle time (nothing asked), so a
/// seek after a pause sizes its pipe and eta from it, not from a decayed rate.
#[test]
fn shown_capacity_survives_idle() {
    let mut h = H::simple(MIB as u32, 512 * MIB, 64 * MIB);
    h.join(0, None, true);
    h.unchoke(0);
    h.sample(0, 10e6, ticks::ms(100));
    let now = h.now;
    h.s.peers[0].as_mut().unwrap().note_bw(now);
    let busy_depth = h.s.peer_info(PeerSlot(0)).unwrap().depth;
    let later = now + ticks::secs(30);
    let p = h.s.peers[0].as_ref().unwrap();
    assert!(
        p.rate.get(later) < 1e6,
        "the live estimate decays while idle"
    );
    assert!(p.cap_rate(later) >= 9.9e6, "shown capacity is kept");
    assert_eq!(p.depth(&h.s.cfg, later), busy_depth, "and so is the pipe");
}

/// A block already in flight when its Cancel went out arrives within a round trip:
/// that does not make the peer one that ignores Cancel (which halves its depth).
#[test]
fn in_flight_cancel_is_not_ignoring() {
    let mut h = H::simple(MIB as u32, 512 * MIB, 64 * MIB);
    h.join(0, None, true);
    h.unchoke(0);
    h.sample(0, 5e6, ticks::ms(100));
    // Mid-file, so the requests are not for the file's pinned head.
    let cmds = h.open(1, 100 * MIB, None);
    let reqs = requests_to(&cmds, 0);
    assert!(reqs.len() >= 4, "requests went out");
    for k in &reqs {
        h.ev(Event::Sent {
            peer: PeerSlot(0),
            key: *k,
        });
    }
    // A seek far away cancels the on-wire requests.
    let t = h.now + ticks::ms(10);
    h.at(t);
    let seek = h.moved(1, 400 * MIB);
    let cancelled: Vec<BlockKey> = seek
        .iter()
        .filter_map(|c| match c {
            Command::Cancel { peer, key } if peer.0 == 0 => Some(*key),
            _ => None,
        })
        .collect();
    assert!(
        reqs[..3].iter().all(|k| cancelled.contains(k)),
        "the seek cancels the on-wire requests"
    );
    // Two arrive at once (in flight), one long after the Cancel (ignored).
    let t = h.now + ticks::ms(20);
    h.at(t);
    h.deliver(0, reqs[0]);
    h.deliver(0, reqs[1]);
    assert_eq!(h.s.peers[0].as_ref().unwrap().cancelled_arrived, 0);
    // 1 s later: well past a round trip, still before the cancelled entry expires
    // (the 2 s minimum request timeout).
    let t = h.now + ticks::secs(1);
    h.at(t);
    h.deliver(0, reqs[2]);
    assert_eq!(h.s.peers[0].as_ref().unwrap().cancelled_arrived, 1);
}

#[test]
fn reader_hints_seed_an_unsampled_rate() {
    use crate::MediaHints;
    use seedpipe_types::FileIdx;
    let mut h = H::files(
        256 * KIB as u32,
        &[512 * MIB, 512 * MIB],
        4096 * MIB,
        SchedConfig::default(),
    );
    let now = h.now;
    h.s.rate_dl.force(100.0 * MIB as f64, now);
    h.open_file(1, 0, 0, None);
    h.open_file(2, 1, 512 * MIB, None);
    let before = h.s.reader_info(ReaderId(1)).unwrap();
    assert!(!before.rate_sampled);
    assert_eq!(before.rate_play, SchedConfig::default().default_rate as f64);
    h.ev(Event::ReaderHints {
        file: FileIdx(0),
        hints: MediaHints {
            bytes_per_sec: Some(4 * MIB),
            index: Default::default(),
        },
    });
    let after = h.s.reader_info(ReaderId(1)).unwrap();
    assert_eq!(
        after.rate_play,
        (4 * MIB) as f64,
        "the seed follows the probe"
    );
    assert!(
        after.window > before.window,
        "the window grows with the rate: {} -> {}",
        before.window,
        after.window
    );
    // Another file's reader is untouched.
    let other = h.s.reader_info(ReaderId(2)).unwrap();
    assert_eq!(other.rate_play, SchedConfig::default().default_rate as f64);

    // A sampled rate is the player's own measure: hints do not replace it.
    let t = h.now + ticks::secs(1);
    h.at(t);
    h.moved(2, 512 * MIB + 3 * MIB);
    let sampled = h.s.reader_info(ReaderId(2)).unwrap();
    assert!(sampled.rate_sampled);
    h.ev(Event::ReaderHints {
        file: FileIdx(1),
        hints: MediaHints {
            bytes_per_sec: Some(40 * MIB),
            index: Default::default(),
        },
    });
    assert_eq!(
        h.s.reader_info(ReaderId(2)).unwrap().rate_play,
        sampled.rate_play
    );
}

/// A prober's index range (an MP4 moov or MKV Cues far from the head) is
/// requested in the first fill after the head, before the readahead, and gets the
/// pin budget before the rest of the head: on a TV-sized cache with 2 MiB pieces
/// the head's first piece and the index fit, the second head piece does not.
#[test]
fn a_probed_index_range_is_fetched_right_after_the_head() {
    use crate::MediaHints;
    use seedpipe_types::{ByteRange, FileIdx};
    let open = |h: &mut H, index: &[ByteRange]| {
        h.ev(Event::ReaderOpen {
            id: ReaderId(1),
            file: FileIdx(0),
            pos: 0,
            end: None,
            hints: MediaHints {
                bytes_per_sec: None,
                index: index.iter().copied().collect(),
            },
        })
    };
    let all: Vec<u32> = (0..2048).collect();
    let ix = ByteRange::new(400 * MIB, 400 * MIB + 512 * KIB);
    let ix_pieces = 1600u32..1602;
    // Two peers: the critical push fills the first one's room with the head.
    let peers = |h: &mut H| {
        for s in 0..2 {
            h.join(s, Some(&all), true);
            h.sample(s, 10e6, ticks::ms(20));
            h.unchoke(s);
        }
    };
    let mut h = H::files(256 * KIB as u32, &[512 * MIB], 64 * MIB, no_dup());
    peers(&mut h);
    let c = open(&mut h, &[ix]);
    let r = &h.s.readers[0];
    assert_eq!(r.index[1], ix_pieces, "{:?}", r.index);
    assert_eq!(r.index_hinted, 0b10);
    let urgent_and_readahead = (r.ranges[1].end - r.ranges[1].start) as usize
        + (r.ranges[2].end - r.ranges[2].start) as usize;
    let reqs = requests(&c);
    assert!(
        reqs.len() < urgent_and_readahead * 16,
        "the urgent and readahead ranges alone would take every peer's room"
    );
    assert!(
        reqs.iter().any(|(_, k, _)| ix_pieces.contains(&k.piece.0)),
        "the index range in the first fill: {:?}",
        reqs.iter().map(|(_, k, _)| k.piece.0).collect::<Vec<_>>()
    );
    // Without hints the first fill takes nothing near there (the generic tail
    // comes after the readahead).
    let mut h = H::files(256 * KIB as u32, &[512 * MIB], 64 * MIB, no_dup());
    peers(&mut h);
    let c = open(&mut h, &[]);
    assert!(requests(&c).iter().all(|(_, k, _)| k.piece.0 < 1600));

    // 32 MiB cache, 2 MiB pieces: 4.8 MiB of pins.
    let mut h = H::files(2 * MIB as u32, &[512 * MIB], 32 * MIB, no_dup());
    open(&mut h, &[ix]);
    let r = &h.s.readers[0];
    assert_eq!(r.index.as_slice(), [0..1, 200..201], "{:?}", r.index);
    assert_eq!(r.index_hinted, 0b10);
    // Without hints the head takes both pieces.
    let mut h = H::files(2 * MIB as u32, &[512 * MIB], 32 * MIB, no_dup());
    open(&mut h, &[]);
    let r = &h.s.readers[0];
    assert!(r.index.len() == 1 && r.index[0] == (0..2), "{:?}", r.index);
    // A probe range at the head is counted once.
    let mut h = H::files(256 * KIB as u32, &[512 * MIB], 64 * MIB, no_dup());
    open(&mut h, &[ByteRange::new(0, 2 * MIB)]);
    let r = &h.s.readers[0];
    assert_eq!(
        r.index.as_slice(),
        [0..1, 1..8, 2044..2048],
        "{:?}",
        r.index
    );
}

/// The prober's index range shares a peer's room with the urgent window instead
/// of taking all of it: ffmpeg and mpv read the MKV Cues only at their first
/// seek, so the start they read next must not wait behind a large index.
#[test]
fn a_probed_index_range_leaves_the_urgent_window_room() {
    use crate::MediaHints;
    use seedpipe_types::{ByteRange, FileIdx};
    let all: Vec<u32> = (0..2048).collect();
    let mut h = H::files(256 * KIB as u32, &[512 * MIB], 64 * MIB, no_dup());
    for s in 0..2 {
        h.join(s, Some(&all), true);
        h.sample(s, 10e6, ticks::ms(20));
        h.unchoke(s);
    }
    // 4 MiB of Cues: more blocks than a peer's room.
    let ix = 1600u32..1616;
    let c = h.ev(Event::ReaderOpen {
        id: ReaderId(1),
        file: FileIdx(0),
        pos: 0,
        end: None,
        hints: MediaHints {
            bytes_per_sec: None,
            index: [ByteRange::new(400 * MIB, 404 * MIB)].into_iter().collect(),
        },
    });
    let urgent = h.s.readers[0].ranges[1].clone();
    let reqs = requests(&c);
    // The second peer: the critical push filled the first one's room.
    let second: Vec<u32> = reqs
        .iter()
        .filter(|(s, _, crit)| *s == 1 && !crit)
        .map(|(_, k, _)| k.piece.0)
        .collect();
    let n_ix = second.iter().filter(|p| ix.contains(p)).count();
    let n_urg = second.iter().filter(|p| urgent.contains(p)).count();
    assert!(n_ix > 0 && n_urg > 0, "urgent {urgent:?}: {second:?}");
    assert!(n_ix.abs_diff(n_urg) <= 1, "half each: {n_ix} {n_urg}");
}

/// A probe range at the end of the file (MKV Cues last, MP4 moov after mdat)
/// overlaps the generic tail: its pieces are pinned and charged once, so they do
/// not take readahead budget twice.
#[test]
fn a_probed_index_range_at_the_end_is_pinned_once() {
    use crate::MediaHints;
    use seedpipe_types::{ByteRange, FileIdx};
    let open = |h: &mut H, index: &[ByteRange]| {
        h.ev(Event::ReaderOpen {
            id: ReaderId(1),
            file: FileIdx(0),
            pos: 0,
            end: None,
            hints: MediaHints {
                bytes_per_sec: None,
                index: index.iter().copied().collect(),
            },
        });
    };
    // 2 MiB pieces, 64 MiB cache: the Cues in the last 900 KiB share the tail's piece.
    let mut h = H::files(2 * MIB as u32, &[512 * MIB], 64 * MIB, no_dup());
    open(&mut h, &[ByteRange::new(512 * MIB - 900 * KIB, 512 * MIB)]);
    let r = &h.s.readers[0];
    assert_eq!(r.index.as_slice(), [0..1, 255..256, 1..2], "{:?}", r.index);
    assert_eq!(r.pinned_bytes, 6 * MIB);
    // 256 KiB pieces: an index inside the 1 MiB tail leaves the tail's other pieces.
    let mut h = H::files(256 * KIB as u32, &[512 * MIB], 64 * MIB, no_dup());
    open(
        &mut h,
        &[ByteRange::new(512 * MIB - 700 * KIB, 512 * MIB - 600 * KIB)],
    );
    let r = &h.s.readers[0];
    assert_eq!(
        r.index.as_slice(),
        [0..1, 2045..2046, 1..2, 2044..2045, 2046..2048],
        "{:?}",
        r.index
    );
    assert_eq!(r.pinned_bytes, 6 * 256 * KIB);
}

/// A head that fits in one piece leaves nothing for the rest of the head: that
/// empty part is skipped, so the generic tail is still pinned.
#[test]
fn a_one_piece_head_still_pins_the_tail() {
    use crate::MediaHints;
    use seedpipe_types::FileIdx;
    let mut h = H::files(4 * MIB as u32, &[512 * MIB], 64 * MIB, no_dup());
    h.ev(Event::ReaderOpen {
        id: ReaderId(1),
        file: FileIdx(0),
        pos: 0,
        end: None,
        hints: MediaHints::default(),
    });
    let r = &h.s.readers[0];
    assert_eq!(r.index.as_slice(), [0..1, 127..128], "{:?}", r.index);
}

#[test]
fn prebuffer_moves_are_seeks_and_hand_over_no_rate() {
    use crate::MediaHints;
    use seedpipe_types::FileIdx;
    let mut h = H::files(
        256 * KIB as u32,
        &[512 * MIB],
        4096 * MIB,
        SchedConfig::default(),
    );
    let now = h.now;
    h.s.rate_dl.force(100.0 * MIB as f64, now);
    h.ev(Event::PrebufferOpen {
        id: ReaderId(1),
        file: FileIdx(0),
        pos: 0,
        hints: MediaHints::default(),
    });
    // The caller re-aims the session a little forward, well inside its readahead:
    // for a player that would be a 1 MiB/s playback sample.
    let t = h.now + ticks::secs(3);
    h.at(t);
    h.moved(1, 3 * MIB);
    let info = h.s.reader_info(ReaderId(1)).unwrap();
    assert!(!info.rate_sampled, "a prebuffer move is not playback");
    assert_eq!(info.pos, 3 * MIB);
    assert_eq!(info.rate_play, SchedConfig::default().default_rate as f64);
    // The player takes over the warm plan without inheriting a bogus rate.
    h.ev(Event::ReaderClosed(ReaderId(1)));
    h.open(2, 3 * MIB, None);
    let player = h.s.reader_info(ReaderId(2)).unwrap();
    assert!(!player.rate_sampled);
    assert_eq!(player.rate_play, SchedConfig::default().default_rate as f64);
    assert_eq!(
        player.readahead_bytes, info.readahead_bytes,
        "the plan carries over"
    );
    // The player's own moves sample as usual.
    let t = h.now + ticks::secs(1);
    h.at(t);
    h.moved(2, 4 * MIB);
    assert!(h.s.reader_info(ReaderId(2)).unwrap().rate_sampled);
}

#[test]
fn suspend_keeps_what_a_paused_reader_protects() {
    let pl = 256 * KIB;
    let mut sim = Sim::new(H::simple(pl as u32, 64 * MIB, 64 * MIB));
    sim.add_peer(0, Link::new(ticks::ms(5), 50e6));
    let c = sim.h.open(1, 3 * pl + 100, None);
    sim.absorb(&c);
    let until = sim.h.now + ticks::secs(2);
    sim.run_until(until);
    let verified =
        |h: &H| -> Vec<u32> { (0..256).filter(|&p| h.s.is_verified(PieceIdx(p))).collect() };
    let before = verified(&sim.h);
    sim.feed(Event::ReaderPaused(ReaderId(1)));
    let critical = sim.h.s.reader_info(ReaderId(1)).unwrap().critical;
    // Its critical range and the bytes behind it, and the file's pinned ends.
    let protected: Vec<u32> = before
        .iter()
        .copied()
        .filter(|&p| sim.h.s.protected(p))
        .collect();
    assert!(
        before.iter().any(|&p| p >= critical.end),
        "readahead went past the critical range"
    );
    let mut out = Vec::new();
    let now = sim.h.now;
    sim.h.s.suspend(now, &mut sim.h.b, &mut out);
    sim.h.s.check_invariants(&sim.h.b).unwrap();
    let kept = verified(&sim.h);
    assert!(
        critical.clone().all(|p| kept.contains(&p)),
        "critical piece kept"
    );
    assert!(kept.len() < before.len());
    assert_eq!(
        kept, protected,
        "only what the paused reader protects survives"
    );
    assert_eq!(sim.h.s.piece_counts(), (0, kept.len()));
    assert_eq!(sim.h.s.reserved_slabs(), sim.h.b.used as u64);
    assert!(sim.h.b.used > 0);
    // The paused player goes away while the torrent sleeps: suspending again frees it.
    sim.feed(Event::ReaderClosed(ReaderId(1)));
    out.clear();
    sim.h.s.suspend(now, &mut sim.h.b, &mut out);
    sim.h.s.check_invariants(&sim.h.b).unwrap();
    assert!(verified(&sim.h).is_empty());
    assert_eq!((sim.h.s.reserved_slabs(), sim.h.b.used), (0, 0));
}

#[test]
fn useless_peers_rank_first_when_making_room() {
    let mut h = H::simple(256 * KIB as u32, 64 * MIB, 64 * MIB);
    let after = SchedConfig::default().replace_after;
    // 0 fast, 1 slow: both useful. 2 chokes us throughout, 3 holds nothing,
    // 4 choked us again only lately.
    for s in [0, 1, 4] {
        h.join(s, None, true);
        h.unchoke(s);
    }
    h.join(2, None, true);
    h.join(3, Some(&[]), true);
    assert_eq!(h.s.replaceable(h.now), 0, "a new peer gets a grace period");
    h.at(T0 + after - ticks::secs(10));
    h.ev(Event::Choked(PeerSlot(4)));
    h.at(T0 + after);
    assert_eq!(h.s.replaceable(h.now), 2);
    let mut out = Vec::new();
    let now = h.now;
    assert_eq!(h.s.drop_worst_peers(5, true, now, &mut out), 2);
    let dropped = |out: &[Command]| -> BTreeSet<u32> {
        out.iter()
            .filter_map(|c| match c {
                Command::Disconnect {
                    peer,
                    why: DropReason::Replaced,
                } => Some(peer.0),
                _ => None,
            })
            .collect()
    };
    assert_eq!(dropped(&out), BTreeSet::from([2, 3]));
    assert!(h.s.peer_info(PeerSlot(2)).is_none() && h.s.peer_info(PeerSlot(3)).is_none());
    // Trimming useful peers drops the one that has shown the least.
    h.sample(0, 5.0 * MIB as f64, ticks::ms(20));
    h.sample(1, MIB as f64, ticks::ms(20));
    h.sample(4, 2.0 * MIB as f64, ticks::ms(20));
    out.clear();
    assert_eq!(h.s.drop_worst_peers(1, false, now, &mut out), 1);
    assert_eq!(dropped(&out), BTreeSet::from([1]));
    out.clear();
    assert_eq!(
        h.s.drop_worst_peers(1, true, now, &mut out),
        0,
        "nobody useless left"
    );
    h.tick();
}

#[test]
fn advertised_reqq_caps_the_pipeline() {
    let mut h = H::simple(256 * KIB as u32, 64 * MIB, 64 * MIB);
    h.join(0, None, true);
    h.unchoke(0);
    // BEP 10 handshake after the bitfield: the peer queues at most 3 requests.
    h.ev(Event::PeerReqq {
        peer: PeerSlot(0),
        reqq: 3,
    });
    let c = h.open(1, 0, None);
    assert_eq!(
        requests_to(&c, 0).len(),
        3,
        "critical push stays within reqq"
    );
    assert_eq!(h.s.peer_info(PeerSlot(0)).unwrap().depth, 3);
    let key = requests_to(&c, 0)[0];
    let c = h.deliver(0, key);
    assert_eq!(requests_to(&c, 0).len(), 1, "one out, one in");
    // A peer that advertised nothing gets the usual slow-start pipeline.
    h.join(1, None, true);
    let c = h.unchoke(1);
    assert!(requests_to(&c, 1).len() > 3);
}

#[test]
fn nobody_is_replaceable_once_nothing_is_lacking() {
    let mut sim = Sim::new(H::simple(256 * KIB as u32, MIB, 64 * MIB));
    sim.add_peer(0, Link::new(ticks::ms(5), 50e6));
    sim.h.join(1, None, true);
    let c = sim.h.open(1, 0, None);
    sim.absorb(&c);
    let after = SchedConfig::default().replace_after;
    sim.run_until(T0 + after);
    assert!((0..4).all(|p| sim.h.s.is_verified(PieceIdx(p))));
    let now = sim.h.now;
    assert_eq!(
        sim.h.s.replaceable(now),
        0,
        "the choking peer could not help"
    );
    let mut out = Vec::new();
    assert_eq!(sim.h.s.drop_worst_peers(1, true, now, &mut out), 0);
}

#[test]
fn critical_overshoot_counts_requests_on_the_wire_against_reqq() {
    // 1000 blocks/s and reqq 20: the BDP depth is the reqq ceiling (20). Near
    // (1 ms) every live request sits in the peer's queue, so the critical push
    // stops at reqq; far (100 ms) about 99 are on the wire, so the usual
    // overshoot (8) fits.
    let rate = 1000.0 * f64::from(seedpipe_types::BLOCK_LEN);
    for (lat, live) in [(ticks::ms(1), 20), (ticks::ms(100), 28)] {
        let mut h = H::simple(256 * KIB as u32, 64 * MIB, 64 * MIB);
        h.join(0, None, true);
        h.unchoke(0);
        h.ev(Event::PeerReqq {
            peer: PeerSlot(0),
            reqq: 20,
        });
        h.sample(0, rate, lat);
        let c = h.open(1, 0, None);
        assert_eq!(requests_to(&c, 0).len(), live, "base_lat {lat} us");
    }
}

#[test]
fn a_reqq_after_join_drops_requests_above_it() {
    // The BEP 10 handshake comes after the bitfield and unchoke, once a deep
    // pipeline is live: the requests above the advertised queue go (a Retract
    // while still in the outbox, a Cancel once written) and are reopened.
    let rate = 1000.0 * f64::from(seedpipe_types::BLOCK_LEN);
    let mut h = H::simple(256 * KIB as u32, 64 * MIB, 64 * MIB);
    h.join(0, None, true);
    h.unchoke(0);
    h.sample(0, rate, ticks::ms(100));
    let c = h.open(1, 0, None);
    let sent = requests_to(&c, 0);
    assert!(sent.len() > 20, "a deep pipeline: {}", sent.len());
    // The last one was written already: it can only be cancelled.
    let last = *sent.last().unwrap();
    h.ev(Event::Sent {
        peer: PeerSlot(0),
        key: last,
    });
    // `ev` checks I5 (live <= reqq + 2 x overshoot) after the event. The
    // pipeline is critical: it is trimmed to the critical push's soft cap
    // (reqq + 2 x overshoot here, as most of it is on the wire), not to reqq.
    let c = h.ev(Event::PeerReqq {
        peer: PeerSlot(0),
        reqq: 4,
    });
    let kept = 4 + 2 * h.s.cfg.critical_overshoot_blocks as usize;
    assert_eq!(h.s.peer_info(PeerSlot(0)).unwrap().on_wire as usize, kept);
    let dropped: Vec<BlockKey> = c
        .iter()
        .filter_map(|c| match c {
            Command::Retract { peer, key } | Command::Cancel { peer, key } if peer.0 == 0 => {
                Some(*key)
            }
            _ => None,
        })
        .collect();
    assert_eq!(dropped.len(), sent.len() - kept);
    assert!(
        c.iter()
            .any(|c| matches!(c, Command::Cancel { key, .. } if *key == last))
    );
    assert!(
        dropped.iter().all(|k| !sent[..kept].contains(k)),
        "the oldest requests stay"
    );
    assert!(requests_to(&c, 0).is_empty(), "nothing new above the cap");
    // What stays is the critical push's cap, so the next fill adds nothing.
    assert!(requests_to(&h.tick(), 0).is_empty());
    // Another peer picks the dropped blocks up.
    h.join(1, None, true);
    let c = h.unchoke(1);
    assert!(
        requests_to(&c, 1).iter().any(|k| dropped.contains(k)),
        "the dropped blocks were reopened"
    );
}

#[test]
fn a_paused_readers_next_piece_holders_are_kept_when_trimming() {
    // 0 is fast but lacks piece 0; 1 is slow and holds it.
    let setup = |paused: bool| {
        let mut h = H::simple(256 * KIB as u32, 64 * MIB, 64 * MIB);
        let rest: Vec<u32> = (1..256).collect();
        h.join(0, Some(&rest), true);
        h.join(1, None, true);
        if paused {
            h.open(1, 0, None);
            h.ev(Event::ReaderPaused(ReaderId(1)));
        }
        h.sample(0, 5.0 * MIB as f64, ticks::ms(20));
        h.sample(1, MIB as f64, ticks::ms(20));
        let mut out = Vec::new();
        let now = h.now;
        assert_eq!(h.s.drop_worst_peers(1, false, now, &mut out), 1);
        (0..2u32)
            .filter(|&s| h.s.peer_info(PeerSlot(s)).is_some())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        setup(false),
        [0],
        "without a paused reader the slow peer goes"
    );
    assert_eq!(
        setup(true),
        [1],
        "the holder of the paused reader's next piece stays"
    );
}

/// A new request elsewhere in the file (a player's seek) starts at the consumption
/// rate of the file's last reader, not the 1 MiB/s floor: at the floor a piece a few
/// MiB ahead looks due seconds away, so slow peers were given the pieces the player
/// was about to wait on. Without a previous reader it starts from what the swarm
/// supplies, clamped as advance samples are.
#[test]
fn seek_request_starts_at_the_consumption_rate() {
    let mut h = H::new(256 * KIB as u32, 512 * MIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.join(1, None, true);
    h.unchoke(0);
    h.unchoke(1);
    h.sample(0, 12e6, ticks::ms(30));
    h.sample(1, 0.3e6, ticks::ms(40));
    h.tick();
    let supply = h.s.supply_rate(h.now);
    // No earlier reader: the swarm's supply.
    h.open(1, 0, None);
    let first = h.s.readers[0].adv_rate;
    assert!((first - supply).abs() < 1.0, "{first} vs supply {supply}");
    // The first reader consumed at 9 MB/s; a new request at 300 MiB inherits that.
    h.s.readers[0].adv_rate = 9e6;
    h.open(2, 300 * MIB, None);
    let r2 = h.s.readers.iter().find(|r| r.id == ReaderId(2)).unwrap();
    assert!((r2.adv_rate - 9e6).abs() < 1.0, "{}", r2.adv_rate);
    // 4 MiB ahead is due in under half a second, not four.
    let due = r2.deadline_secs(r2.pos + 4 * MIB, &h.s.cfg);
    assert!(due < 0.5, "due in {due:.2} s");
    // The seed tightens deadlines only: the urgent span is not widened by it (at
    // 9 MB/s x 3 s it would reach 27 MB; at the 1 MiB/s floor it is about 3 MiB).
    let (crit, urg) = (crate::reader::CRIT, crate::reader::URG);
    let urgent = (r2.ranges[urg].end - r2.ranges[crit].start) as u64 * 256 * KIB;
    assert!(urgent <= 4 * MIB, "urgent span {} KiB", urgent / KIB);
    // And the inherited rate is clamped to twice the supply.
    h.s.readers
        .iter_mut()
        .find(|r| r.id == ReaderId(2))
        .unwrap()
        .adv_rate = 1e9;
    h.open(3, 400 * MIB, None);
    let r3 = h.s.readers.iter().find(|r| r.id == ReaderId(3)).unwrap();
    assert!(
        r3.adv_rate <= 2.0 * supply + 1.0,
        "{} > 2 x {supply}",
        r3.adv_rate
    );
}

/// A prebuffer is not a player: it starts from nothing, as before.
#[test]
fn prebuffer_does_not_inherit_a_consumption_rate() {
    let mut h = H::new(256 * KIB as u32, 512 * MIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.unchoke(0);
    h.sample(0, 12e6, ticks::ms(30));
    h.tick();
    h.open(1, 0, None);
    h.s.readers[0].adv_rate = 9e6;
    h.ev(Event::PrebufferOpen {
        id: ReaderId(2),
        file: seedpipe_types::FileIdx(0),
        pos: 300 * MIB,
        hints: crate::MediaHints::default(),
    });
    let r2 = h.s.readers.iter().find(|r| r.id == ReaderId(2)).unwrap();
    assert_eq!(r2.adv_rate, 0.0);
}

/// A reader that closes after a newer reader of the file started elsewhere (the
/// player's seek opened its request first) gives up its requests at once; a reader
/// that just closes keeps them for the linger, so a reconnect inherits them.
#[test]
fn superseded_reader_releases_its_requests_on_close() {
    let (mut h, keys) = seek_setup(16 * MIB);
    for k in &keys {
        h.ev(Event::Sent {
            peer: PeerSlot(0),
            key: *k,
        });
    }
    // Plain close: nothing cancelled while it lingers.
    let c = h.ev(Event::ReaderClosed(ReaderId(1)));
    assert!(
        !c.iter().any(|c| matches!(c, Command::Cancel { .. })),
        "{c:?}"
    );
    // Reopen at the same place (a reconnect), then a seek's request opens before
    // the old one closes.
    h.open(1, 0, None);
    h.open(2, 40 * MIB, None);
    let c = h.ev(Event::ReaderClosed(ReaderId(1)));
    let cancelled = c
        .iter()
        .filter(|c| matches!(c, Command::Cancel { .. }))
        .count();
    assert!(cancelled > 0, "the old readahead stays on the wire: {c:?}");
}

/// A seek behind a playing reader (the new request opened before the old one
/// closed) inherits its consumption rate, so a piece critical for the old reader is
/// urgent for the new one with a close deadline too. A slow peer that would meet
/// the new reader's block deadline but miss the old reader's, and could not finish
/// the piece before the new reader reaches it, is held back while the fast holder
/// is full: each reader judges the block as the fill does (I4 judged it at the
/// urgent reader's block deadline; sim seeds 13 and 41).
#[test]
fn block_critical_for_one_reader_urgent_for_another_waits_for_the_fast_peer() {
    let mut h = H::new(256 * KIB as u32, 512 * MIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    let p = 162u32;
    h.join(1, Some(&[p]), true);
    h.unchoke(0);
    h.unchoke(1);
    h.sample(0, 12e6, ticks::ms(20));
    h.sample(1, 1e6, ticks::ms(100));
    // The fast peer queues 2 requests: the critical push fills it at once.
    h.ev(Event::PeerReqq {
        peer: PeerSlot(0),
        reqq: 2,
    });
    h.tick();
    // The old reader plays from 40 MiB (piece 160) at 8 MB/s: piece 162 is due in
    // 66-98 ms, sooner than the slow peer's 116 ms, which the fast peer makes.
    h.open(1, 40 * MIB, None);
    h.s.readers[0].adv_rate = 8e6;
    // The new request 1 MiB behind inherits 8 MB/s: piece 162 is urgent for it,
    // each block due after 116 ms, but the whole piece (362 ms) is not.
    let c = h.open(2, 39 * MIB, None);
    let (a, b) = (&h.s.readers[0], &h.s.readers[1]);
    assert!(
        a.ranges[0].contains(&p) && b.ranges[1].contains(&p),
        "{:?} {:?}",
        a.ranges,
        b.ranges
    );
    assert!((b.adv_rate - 8e6).abs() < 1.0, "{}", b.adv_rate);
    let slow = h.s.peers[1].as_ref().unwrap();
    assert!(
        slow.live < slow.fill_depth(&h.s.cfg, h.now),
        "the slow peer has room"
    );
    assert!(
        requests_to(&c, 1).is_empty(),
        "slow peer got {:?}",
        requests_to(&c, 1)
    );
    // The fast peer's free slots take the critical piece, earliest deadline first.
    let all: Vec<Command> = h.log.iter().map(|(_, c)| c.clone()).collect();
    let mut wire: std::collections::VecDeque<BlockKey> = requests_to(&all, 0).into();
    let mut got = false;
    while let Some(k) = wire.pop_front().filter(|_| !got) {
        let c = h.deliver(0, k);
        assert!(
            requests_to(&c, 1).is_empty(),
            "slow peer got {:?}",
            requests_to(&c, 1)
        );
        got = requests_to(&c, 0).iter().any(|k| k.piece.0 == p);
        wire.extend(requests_to(&c, 0));
    }
    assert!(got, "piece {p} never went to the fast peer");
}

/// With memory full and nothing to evict, the class fill only takes blocks of slabs
/// already reserved. The critical push reserving a new slab (critical admission)
/// makes that slab's other blocks fillable for every holder, not only for the peer
/// whose event ran the turn: a holder the critical push skips (here snubbed) but the
/// index fill would serve must be offered them in the same turn (I4; sim seeds 59
/// and 72).
#[test]
fn a_slab_reserved_for_critical_work_is_offered_to_idle_peers() {
    let mut h = H::files(256 * KIB as u32, &[64 * MIB, 64 * MIB], 4 * MIB, no_dup());
    let file0: Vec<u32> = (0..256).collect();
    for s in 0..2 {
        h.join(s, Some(&file0), true);
        h.sample(s, 50e6, ticks::ms(20));
        h.unchoke(s);
    }
    // Reader 1 fills the cap with partial pieces it still wants (nothing evictable).
    h.open_file(1, 0, 0, Some(4 * MIB));
    // One reader leaves room to make progress; a second inside its range takes it.
    h.open_file(7, 0, 2 * MIB, Some(4 * MIB));
    assert_eq!(h.b.used, h.b.cap, "readahead fills the cap exactly");
    let p = 256u32;
    // Peer 2 is fast but queues 4 requests: the critical push gives it one slab.
    h.join(2, Some(&[p]), true);
    h.sample(2, 12e6, ticks::ms(1));
    h.ev(Event::PeerReqq {
        peer: PeerSlot(2),
        reqq: 4,
    });
    h.unchoke(2);
    // Peer 3 is snubbed: no critical work, but the class fill may use it.
    h.join(3, Some(&[p]), true);
    h.s.peers[3].as_mut().unwrap().snubbed = true;
    h.unchoke(3);
    // Reader 2 opens at the start of file 1: piece 256 is critical for it and in its
    // head index range.
    let c = h.open_file(2, 1, 64 * MIB, None);
    let r = &h.s.readers[2];
    assert!(
        r.ranges[0].contains(&p) && r.index.iter().any(|x| x.contains(&p)),
        "{:?} {:?}",
        r.ranges,
        r.index
    );
    let fast = requests_to(&c, 2);
    assert_eq!(
        fast.iter().map(|k| k.block).collect::<Vec<_>>(),
        [0, 1, 2, 3],
        "one slab to the fast peer"
    );
    assert!(
        requests_to(&c, 3).is_empty(),
        "no reserved slab left for the snubbed peer"
    );
    // The fast peer delivers: its next critical block reserves slab 1, whose other
    // blocks go to the idle snubbed peer in the same turn.
    let c = h.deliver(2, fast[0]);
    assert_eq!(
        requests_to(&c, 2)
            .iter()
            .map(|k| k.block)
            .collect::<Vec<_>>(),
        [4]
    );
    let snubbed = requests_to(&c, 3);
    assert!(
        snubbed.len() == 1 && snubbed[0].piece.0 == p && (5..8).contains(&snubbed[0].block),
        "{snubbed:?}"
    );
}

/// With memory full and nothing to evict, a piece critical for one reader and in
/// another reader's index range is held back from a slow peer for two different
/// reasons: the critical push skips it for the slow-peer rule (the fast holder meets
/// the block deadlines), the index fill because its slabs cannot be reserved for
/// normal work. Each reader is judged as the fill judges it (I4 once took the
/// critical label of one reader and the slow-rule verdict of the other, and saw an
/// idle peer; sim seeds 59 and 72).
#[test]
fn memory_and_slow_rule_hold_a_block_back_for_different_readers() {
    let cfg = SchedConfig {
        pinned_share: 0.5,
        ..no_dup()
    };
    let mut h = H::files(256 * KIB as u32, &[64 * MIB, 64 * MIB], 4 * MIB, cfg);
    let file0: Vec<u32> = (0..256).collect();
    for s in 0..2 {
        h.join(s, Some(&file0), true);
        h.sample(s, 50e6, ticks::ms(20));
        h.unchoke(s);
    }
    // Reader 1 fills the cap with partial pieces it still wants (nothing evictable).
    h.open_file(1, 0, 0, Some(4 * MIB));
    // One reader leaves room to make progress; a second inside its range takes it.
    h.open_file(7, 0, 2 * MIB, Some(4 * MIB));
    assert_eq!(h.b.used, h.b.cap, "readahead fills the cap exactly");
    let p = 264u32;
    // A fast peer that queues 4 requests and a slow one, both holding only piece p.
    h.join(2, Some(&[p]), true);
    h.sample(2, 12e6, ticks::ms(1));
    h.ev(Event::PeerReqq {
        peer: PeerSlot(2),
        reqq: 4,
    });
    h.unchoke(2);
    h.join(3, Some(&[p]), true);
    h.sample(3, 1e6, ticks::ms(100));
    h.unchoke(3);
    // Reader 2 at the start of file 1 has piece p (2 MiB on) in an index range, due
    // in about a second at 2 MB/s: the slow peer could finish it in time.
    let mut index = smallvec::SmallVec::new();
    index.push(seedpipe_types::ByteRange {
        start: 66 * MIB,
        end: 66 * MIB + 256 * KIB,
    });
    h.ev(Event::ReaderOpen {
        id: ReaderId(2),
        file: seedpipe_types::FileIdx(1),
        pos: 64 * MIB,
        end: None,
        hints: crate::MediaHints {
            bytes_per_sec: None,
            index,
        },
    });
    h.s.readers[2].adv_rate = 2e6;
    // Reader 3 seeks to piece p: critical for it, at 8 ms a block.
    let c = h.open_file(3, 1, 66 * MIB, None);
    let (idx, crit) = (&h.s.readers[2], &h.s.readers[3]);
    assert!(
        crit.ranges[0].contains(&p)
            && !idx.ranges[0].contains(&p)
            && idx.index.iter().any(|x| x.contains(&p)),
        "{:?} {:?} {:?}",
        crit.ranges,
        idx.ranges,
        idx.index
    );
    assert!(h.b.used > h.b.cap, "only critical admission found memory");
    let fast: Vec<u16> = requests_to(&c, 2).iter().map(|k| k.block).collect();
    assert_eq!(fast, [0, 1, 2, 3], "one slab to the fast peer");
    // The slow peer has room, but none of slab 1 (blocks 4..8): the fast peer
    // meets those deadlines, and the index fill cannot reserve the slab.
    let slow = h.s.peers[3].as_ref().unwrap();
    assert!(
        slow.live < slow.fill_depth(&h.s.cfg, h.now),
        "the slow peer has room"
    );
    let to_slow = requests_to(&c, 3);
    assert!(
        to_slow.iter().all(|k| !(4..8).contains(&k.block)),
        "{to_slow:?}"
    );
}

/// Read `pos..end` as a player would: move on as pieces verify, waiting in 5 ms
/// steps. Fails when the reader cannot move for 10 s.
fn read_to(sim: &mut Sim, id: ReaderId, mut pos: u64, end: u64) -> Result<(), String> {
    let pl = sim.h.s.geometry().piece_len() as u64;
    let mut last = sim.h.now;
    while pos < end {
        let from = pos;
        while pos < end && sim.h.s.is_verified(PieceIdx((pos / pl) as u32)) {
            pos = ((pos / pl + 1) * pl).min(end);
        }
        if pos != from {
            sim.feed(Event::ReaderMoved { id, pos });
            last = sim.h.now;
            continue;
        }
        let t = sim.h.now + ticks::ms(5);
        sim.run_until(t);
        if sim.h.now - last > ticks::secs(10) {
            return Err(format!("stalled at {pos}: {}", sim.h.s.stall_debug(id)));
        }
    }
    Ok(())
}

fn open_at(sim: &mut Sim, id: u64, file: u32, pos: u64) -> ReaderId {
    sim.feed(Event::ReaderOpen {
        id: ReaderId(id),
        file: seedpipe_types::FileIdx(file),
        pos,
        end: None,
        hints: Default::default(),
    });
    ReaderId(id)
}

/// A cap below keep-behind + critical span (1 MiB < 2 MiB + 1 MiB). The player reads
/// 0..1.5 MiB, then seeks back to 0.75 MiB, into what it kept behind. The pieces it
/// kept fill the cap, all protected; the one emergency slab went to a critical piece
/// that verified and stayed protected behind the reader, so nothing was ever admitted
/// again and the reader stalled. One reader's protection now leaves room in the cap,
/// and a critical piece may evict a piece only kept behind a reader.
#[test]
fn backward_seek_in_a_small_cache_keeps_reading() {
    let h = H::new(64 * KIB as u32, 4 * MIB, MIB, SchedConfig::default());
    let mut sim = Sim::new(h);
    for s in 0..2 {
        sim.add_peer(s, Link::new(ticks::ms(2), 20e6));
    }
    let a = open_at(&mut sim, 1, 0, 0);
    read_to(&mut sim, a, 0, 3 * MIB / 2).unwrap();
    let b = open_at(&mut sim, 2, 0, 3 * MIB / 4);
    sim.feed(Event::ReaderClosed(a));
    read_to(&mut sim, b, 3 * MIB / 4, 3 * MIB).unwrap();
    assert!(sim.h.b.max_used <= sim.h.b.cap + sim.h.b.extra);
}

/// Two readers in a small cache: one idles with its window fetched, the other
/// reads. Each reader's protection fits in the cap, but together they fill it: the
/// reader's own critical piece takes the emergency slab, verifies and is kept behind
/// it. Only evicting such a piece (the last resort of a critical reservation) lets it
/// move on.
#[test]
fn a_reader_moves_on_while_another_fills_the_cap() {
    let h = H::files(
        64 * KIB as u32,
        &[4 * MIB, 4 * MIB],
        MIB,
        SchedConfig::default(),
    );
    let mut sim = Sim::new(h);
    for s in 0..2 {
        sim.add_peer(s, Link::new(ticks::ms(2), 20e6));
    }
    open_at(&mut sim, 1, 0, 0);
    let t = sim.h.now + ticks::secs(1);
    sim.run_until(t);
    let b = open_at(&mut sim, 2, 1, 4 * MIB);
    read_to(&mut sim, b, 4 * MIB, 6 * MIB).unwrap();
}

/// The fake-swarm test's random ranges (crates/engine/tests/swarm.rs) against the
/// simulated swarm, down to the smallest cap R3 allows (4 pieces).
#[test]
fn random_ranges_never_stall_in_small_caches() {
    let files = [700_000u64, 0, 3 * MIB + 7, 1, 2 * MIB];
    for cap in [2 * MIB, MIB, 512 * KIB, 384 * KIB, 256 * KIB] {
        let h = H::files(64 * KIB as u32, &files, cap, SchedConfig::default());
        let mut sim = Sim::new(h);
        for s in 0..3 {
            sim.add_peer(s, Link::new(ticks::ms(2), 20e6));
        }
        let mut x = 0x1234_5678_u64;
        for i in 0..60u64 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let f = (x % files.len() as u64) as usize;
            let len = files[f];
            let start = if len == 0 { 0 } else { (x >> 8) % len };
            let end = (start + 1 + (x >> 24) % 600_000).min(len);
            let file = seedpipe_types::FileIdx(f as u32);
            let base = sim.h.s.geometry().file_span(file).unwrap().start;
            let id = open_at(&mut sim, i + 1, f as u32, base + start);
            read_to(&mut sim, id, base + start, base + end)
                .unwrap_or_else(|e| panic!("cap {cap}, range {i}: {e}"));
            sim.feed(Event::ReaderClosed(id));
        }
    }
}

/// Several players read at once, as the engine reports them: a move only every
/// `every` pieces (the engine throttles `ReaderMoved`), and `ReaderWaiting` for the
/// piece a player blocks on. Fails when some reader cannot move for 10 s.
fn read_together(
    sim: &mut Sim,
    readers: &[(ReaderId, u64, u64)],
    every: u64,
) -> Result<(), String> {
    let pl = sim.h.s.geometry().piece_len() as u64;
    let mut pos: Vec<u64> = readers.iter().map(|r| r.1).collect();
    let mut sent: Vec<u64> = pos.clone();
    let mut waiting: Vec<Option<u32>> = vec![None; readers.len()];
    let mut last = vec![sim.h.now; readers.len()];
    loop {
        let mut done = true;
        for (i, &(id, _, end)) in readers.iter().enumerate() {
            if pos[i] >= end {
                continue;
            }
            done = false;
            let from = pos[i];
            while pos[i] < end && sim.h.s.is_verified(PieceIdx((pos[i] / pl) as u32)) {
                pos[i] = ((pos[i] / pl + 1) * pl).min(end);
            }
            if pos[i] != from {
                last[i] = sim.h.now;
                waiting[i] = None;
                if pos[i] >= end || (pos[i] - sent[i]) / pl >= every {
                    sent[i] = pos[i];
                    sim.feed(Event::ReaderMoved { id, pos: pos[i] });
                }
            } else {
                let piece = (pos[i] / pl) as u32;
                if waiting[i] != Some(piece) {
                    waiting[i] = Some(piece);
                    sim.feed(Event::ReaderWaiting {
                        id,
                        piece: PieceIdx(piece),
                    });
                }
                if sim.h.now - last[i] > ticks::secs(10) {
                    return Err(format!(
                        "reader {} stalled at {}: {}",
                        id.0,
                        pos[i],
                        sim.h.s.stall_debug(id)
                    ));
                }
            }
        }
        if done {
            return Ok(());
        }
        let t = sim.h.now + ticks::ms(5);
        sim.run_until(t);
    }
}

/// Two and three players read whole files at once in small caches, with throttled
/// moves: the scheduler's position lags the player's. A player that blocks on a
/// piece ahead of the position it knows has read the pieces before it, so they are
/// kept behind it (evictable by the last resort), not wanted ahead of it.
#[test]
fn concurrent_readers_with_lagging_moves_never_stall() {
    for n in [2u64, 3] {
        for cap in [384 * KIB, 512 * KIB, MIB, 2 * MIB] {
            let files = [4 * MIB, 4 * MIB, 4 * MIB];
            let h = H::files(64 * KIB as u32, &files, cap, SchedConfig::default());
            let mut sim = Sim::new(h);
            for s in 0..3 {
                sim.add_peer(s, Link::new(ticks::ms(2), 20e6));
            }
            let rs: Vec<_> = (0..n)
                .map(|f| {
                    (
                        open_at(&mut sim, f + 1, f as u32, f * 4 * MIB),
                        f * 4 * MIB,
                        (f + 1) * 4 * MIB,
                    )
                })
                .collect();
            read_together(&mut sim, &rs, 4)
                .unwrap_or_else(|e| panic!("{n} readers, cap {cap}: {e}"));
        }
    }
}

/// An idle or paused reader keeps its window (bounded per reader) while two others
/// read: together with their pinned head pieces, the readers protect the whole cap,
/// and the emergency slab stays with a verified pinned piece. A critical piece may
/// then evict a verified piece no active reader needs critically.
#[test]
fn an_idle_reader_and_pins_never_stall_two_readers() {
    for (pause, every) in [(false, 1), (true, 1), (false, 4), (true, 4)] {
        for cap in [512 * KIB, 768 * KIB, MIB] {
            let files = [4 * MIB, 4 * MIB, 4 * MIB];
            let h = H::files(64 * KIB as u32, &files, cap, SchedConfig::default());
            let mut sim = Sim::new(h);
            for s in 0..3 {
                sim.add_peer(s, Link::new(ticks::ms(2), 20e6));
            }
            let a = open_at(&mut sim, 1, 0, 0);
            let t = sim.h.now + ticks::secs(1);
            sim.run_until(t);
            if pause {
                sim.feed(Event::ReaderPaused(a));
            }
            let rs: Vec<_> = (1..3u64)
                .map(|f| {
                    (
                        open_at(&mut sim, f + 1, f as u32, f * 4 * MIB),
                        f * 4 * MIB,
                        (f + 1) * 4 * MIB,
                    )
                })
                .collect();
            read_together(&mut sim, &rs, every)
                .unwrap_or_else(|e| panic!("pause {pause}, every {every}, cap {cap}: {e}"));
        }
    }
}

/// As the engine behaves: each player polls every `step`, sends
/// `ReaderWaiting` once per piece it misses (until a hit), and the actor sees
/// it `delay` later, by when the piece may have verified. Moves are sent every
/// `every` pieces. A finished reader closes.
fn read_together_engine_like(
    sim: &mut Sim,
    readers: &[(ReaderId, u64, u64)],
    every: u64,
    delay: seedpipe_types::Tick,
    step: seedpipe_types::Tick,
) -> Result<(), String> {
    let pl = sim.h.s.geometry().piece_len() as u64;
    let mut pos: Vec<u64> = readers.iter().map(|r| r.1).collect();
    let mut sent = pos.clone();
    let mut waiting: Vec<Option<u32>> = vec![None; readers.len()];
    let mut last = vec![sim.h.now; readers.len()];
    let mut inbox: Vec<(seedpipe_types::Tick, ReaderId, u32)> = Vec::new();
    loop {
        let now = sim.h.now;
        let due: Vec<_> = inbox.iter().filter(|e| e.0 <= now).copied().collect();
        inbox.retain(|e| e.0 > now);
        for (_, id, piece) in due {
            sim.feed(Event::ReaderWaiting {
                id,
                piece: PieceIdx(piece),
            });
        }
        let mut done = true;
        for (i, &(id, _, end)) in readers.iter().enumerate() {
            if pos[i] >= end {
                continue;
            }
            done = false;
            let from = pos[i];
            while pos[i] < end && sim.h.s.is_verified(PieceIdx((pos[i] / pl) as u32)) {
                pos[i] = ((pos[i] / pl + 1) * pl).min(end);
            }
            if pos[i] != from {
                last[i] = sim.h.now;
                waiting[i] = None;
                if pos[i] >= end || (pos[i] - sent[i]) / pl >= every {
                    sent[i] = pos[i];
                    sim.feed(Event::ReaderMoved { id, pos: pos[i] });
                }
                if pos[i] >= end {
                    sim.feed(Event::ReaderClosed(id));
                }
                continue;
            }
            let piece = (pos[i] / pl) as u32;
            if waiting[i] != Some(piece) {
                waiting[i] = Some(piece);
                inbox.push((sim.h.now + delay, id, piece));
            }
            if sim.h.now - last[i] > ticks::secs(10) {
                return Err(format!(
                    "reader {} stalled at {} (piece {piece}): {}",
                    id.0,
                    pos[i],
                    sim.h.s.stall_debug(id)
                ));
            }
        }
        if done {
            return Ok(());
        }
        let t = sim.h.now + step;
        sim.run_until(t);
    }
}

/// A wait the actor handles after its piece verified still moves the reader:
/// otherwise the scheduler keeps it pieces behind the player, the piece can be
/// evicted before the player reads it, and nobody wants it again.
#[test]
fn a_late_wait_on_a_verified_piece_still_moves_the_reader() {
    let h = H::files(
        64 * KIB as u32,
        &[8 * MIB, 8 * MIB, 8 * MIB],
        384 * KIB,
        SchedConfig::default(),
    );
    let mut sim = Sim::new(h);
    for s in 0..3 {
        sim.add_peer(s, Link::new(ticks::ms(2), 20e6));
    }
    let rs: Vec<_> = (0..3u64)
        .map(|f| {
            let start = f * 300 * KIB;
            (open_at(&mut sim, f + 1, 0, start), start, start + 5 * MIB)
        })
        .collect();
    read_together_engine_like(&mut sim, &rs, 4, ticks::ms(1), ticks::ms(7)).unwrap();
}

/// Slow players, late waits and throttled moves, in small caches.
#[test]
fn slow_players_with_late_waits_never_stall() {
    let mut fails = Vec::new();
    for step_ms in [2u64, 7] {
        for delay_ms in [1u64, 6, 15] {
            for every in [1u64, 4, 16] {
                for cap in [256 * KIB, 384 * KIB, 512 * KIB] {
                    for (n, same) in [(2u64, false), (3, true)] {
                        let files = [8 * MIB, 8 * MIB, 8 * MIB];
                        let h = H::files(64 * KIB as u32, &files, cap, SchedConfig::default());
                        let mut sim = Sim::new(h);
                        for s in 0..3 {
                            sim.add_peer(s, Link::new(ticks::ms(2), 20e6));
                        }
                        let rs: Vec<_> = (0..n)
                            .map(|f| {
                                let start = if same { f * 300 * KIB } else { f * 8 * MIB };
                                let file = if same { 0 } else { f as u32 };
                                let id = open_at(&mut sim, f + 1, file, start);
                                (id, start, start + 3 * MIB)
                            })
                            .collect();
                        let r = read_together_engine_like(
                            &mut sim,
                            &rs,
                            every,
                            ticks::ms(delay_ms),
                            ticks::ms(step_ms),
                        );
                        if let Err(e) = r {
                            fails.push(format!(
                                "step {step_ms} delay {delay_ms} every {every} cap {cap} n {n} same {same}: {e}"
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(fails.is_empty(), "{}", fails.join("\n"));
}

/// A paused reader's window may be evicted for a playing reader, but must not
/// take a last-resort victim back: the two would evict each other's pieces
/// for as long as it stays paused.
#[test]
fn a_paused_window_and_a_player_do_not_churn() {
    for cap in [256 * KIB, 512 * KIB, MIB, 4 * MIB] {
        let h = H::files(
            64 * KIB as u32,
            &[16 * MIB, 16 * MIB],
            cap,
            SchedConfig::default(),
        );
        let mut sim = Sim::new(h);
        for s in 0..2 {
            sim.add_peer(s, Link::new(ticks::ms(2), 20e6));
        }
        let a = open_at(&mut sim, 1, 0, 0);
        let t = sim.h.now + ticks::ms(300);
        sim.run_until(t);
        sim.feed(Event::ReaderPaused(a));
        let b = open_at(&mut sim, 2, 1, 16 * MIB);
        read_to(&mut sim, b, 16 * MIB, 32 * MIB).unwrap();
        let n = (cap / (64 * KIB)) as usize;
        let gens: Vec<_> = (0..n).map(|p| sim.h.s.pieces[p].generation.0).collect();
        assert!(
            gens.iter().all(|&g| g <= 2),
            "cap {cap}: paused window refetched: {gens:?}"
        );
    }
}

/// A wait that a backed-up inbox delivers after a newer move, for a piece the
/// player has since read, must not seek the reader back.
#[test]
fn a_stale_wait_behind_the_position_is_not_a_backward_seek() {
    let h = H::files(
        64 * KIB as u32,
        &[64 * MIB],
        16 * MIB,
        SchedConfig::default(),
    );
    let mut sim = Sim::new(h);
    sim.add_peer(0, Link::new(ticks::ms(2), 20e6));
    let id = open_at(&mut sim, 1, 0, 0);
    let t = sim.h.now + ticks::secs(2);
    sim.run_until(t);
    assert!(sim.h.s.is_verified(PieceIdx(3)));
    sim.feed(Event::ReaderMoved { id, pos: 2 * MIB });
    let before = (sim.h.s.readers[0].pos, sim.h.s.readers[0].ranges.clone());
    sim.feed(Event::ReaderWaiting {
        id,
        piece: PieceIdx(3),
    });
    let after = (sim.h.s.readers[0].pos, sim.h.s.readers[0].ranges.clone());
    assert_eq!(before, after);
}

/// Paused readers whose current pieces fill a 4-piece cache must not stall
/// two players: their current pieces are the very last resort.
#[test]
fn paused_readers_filling_the_cache_never_stall_players() {
    for cap in [MIB, 1536 * KIB] {
        let files = [8 * MIB, 8 * MIB, 8 * MIB, 8 * MIB, 8 * MIB];
        let h = H::files(256 * KIB as u32, &files, cap, SchedConfig::default());
        let mut sim = Sim::new(h);
        for s in 0..3 {
            sim.add_peer(s, Link::new(ticks::ms(2), 20e6));
        }
        for f in 2..5u64 {
            let r = open_at(&mut sim, f + 1, f as u32, f * 8 * MIB);
            let t = sim.h.now + ticks::ms(300);
            sim.run_until(t);
            sim.feed(Event::ReaderPaused(r));
        }
        let rs: Vec<_> = (0..2u64)
            .map(|f| {
                let start = f * 8 * MIB;
                (
                    open_at(&mut sim, f + 1, f as u32, start),
                    start,
                    start + 4 * MIB,
                )
            })
            .collect();
        read_together(&mut sim, &rs, 1).unwrap_or_else(|e| panic!("cap {cap}: {e}"));
    }
}

/// Several paused readers beside one or two players in a 4-piece cache: their
/// windows may be taken for the players, but are not fetched back while a
/// player plays, so no piece is downloaded over and over.
#[test]
fn paused_windows_beside_players_do_not_churn() {
    for (open, paused) in [(1u64, 3u64), (2, 3), (3, 1)] {
        let files = [4 * MIB; 7];
        let h = H::files(64 * KIB as u32, &files, 256 * KIB, SchedConfig::default());
        let mut sim = Sim::new(h);
        for s in 0..3 {
            sim.add_peer(s, Link::new(ticks::ms(2), 20e6));
        }
        for f in 0..paused {
            let file = 3 + f;
            let r = open_at(&mut sim, 10 + f, file as u32, file * 4 * MIB);
            let t = sim.h.now + ticks::ms(300);
            sim.run_until(t);
            sim.feed(Event::ReaderPaused(r));
        }
        let rs: Vec<_> = (0..open)
            .map(|f| {
                let start = f * 4 * MIB;
                (
                    open_at(&mut sim, f + 1, f as u32, start),
                    start,
                    start + 2 * MIB,
                )
            })
            .collect();
        read_together(&mut sim, &rs, 1)
            .unwrap_or_else(|e| panic!("{open} open, {paused} paused: {e}"));
        // The players' own pieces may churn among themselves in so small a
        // cache; the paused readers' (files 3 and up) must not.
        let hot: Vec<_> = (3 * 64..sim.h.s.pieces.len())
            .filter(|&i| sim.h.s.pieces[i].generation.0 > 1)
            .map(|i| (i, sim.h.s.pieces[i].generation.0))
            .collect();
        assert!(
            hot.is_empty(),
            "{open} open, {paused} paused: refetched {hot:?}"
        );
    }
}

/// When the last player closes, paused readers whose current pieces were taken
/// for it get them back at once, not when its linger ends: the torrent may
/// sleep by then (keep_warm 0), and sleep keeps only what is resident.
#[test]
fn paused_heads_return_when_the_players_close() {
    for (open, paused) in [(1u64, 3u64), (2, 3), (3, 1)] {
        let files = [4 * MIB; 7];
        let h = H::files(64 * KIB as u32, &files, 256 * KIB, SchedConfig::default());
        let mut sim = Sim::new(h);
        for s in 0..3 {
            sim.add_peer(s, Link::new(ticks::ms(2), 20e6));
        }
        let mut ids = Vec::new();
        for f in 0..paused {
            let file = 3 + f;
            let r = open_at(&mut sim, 10 + f, file as u32, file * 4 * MIB);
            let t = sim.h.now + ticks::ms(300);
            sim.run_until(t);
            sim.feed(Event::ReaderPaused(r));
            ids.push(r);
        }
        let rs: Vec<_> = (0..open)
            .map(|f| {
                let start = f * 4 * MIB;
                (
                    open_at(&mut sim, f + 1, f as u32, start),
                    start,
                    start + 2 * MIB,
                )
            })
            .collect();
        read_together(&mut sim, &rs, 1)
            .unwrap_or_else(|e| panic!("{open} open, {paused} paused: {e}"));
        for &(id, _, _) in &rs {
            sim.feed(Event::ReaderClosed(id));
        }
        let t = sim.h.now + ticks::secs(1);
        sim.run_until(t);
        for id in ids {
            let r = sim.h.s.readers.iter().find(|r| r.id == id).unwrap();
            let head = r.ranges[crate::reader::CRIT].start;
            assert!(
                sim.h.s.is_verified(PieceIdx(head)),
                "{open} open, {paused} paused: reader {} lacks piece {head} 1 s after close",
                id.0
            );
        }
    }
}
