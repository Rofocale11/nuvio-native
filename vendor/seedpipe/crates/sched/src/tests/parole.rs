//! Parole (DESIGN §7) against a malicious peer that games who owns a
//! generation, and against an honest swarm that a routine choke leaves with a
//! slow owner (PR #6 review).

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;

use seedpipe_types::{BlockKey, PeerSlot, PieceIdx, ReaderId, Tick, ticks};

use super::{H, KIB, MIB, T0, requests_to};
use crate::parole::Loss;
use crate::{Command, Event, SchedConfig};

/// The attacker's host in the reconnect tests: a peer we dialled, known by its
/// listen address.
const M_HOST: SocketAddr = SocketAddr::new(
    std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 7)),
    6881,
);

/// Takeovers of piece `p` lost by origin `origin` (`Scheduler::parole_lost`).
fn lost_by(h: &H, p: u32, origin: SocketAddr) -> u8 {
    h.s.parole_lost
        .iter()
        .filter(|l| l.piece == p && l.origin == origin)
        .map(|l| l.n)
        .sum()
}

/// Takeovers of piece `p` lost by anyone.
fn lost(h: &H, p: u32) -> u32 {
    h.s.parole_lost
        .iter()
        .filter(|l| l.piece == p)
        .map(|l| u32::from(l.n))
        .sum()
}

fn no_dup() -> SchedConfig {
    SchedConfig {
        dup_max_copies: 0,
        dup_max_copies_after_seek: 0,
        endgame_missing_blocks: 0,
        ..SchedConfig::default()
    }
}

#[derive(Clone, Copy, Debug)]
struct Snatch {
    /// The attacker chokes us between its last two blocks (no timing luck
    /// needed), rather than right after its last block.
    norace: bool,
    /// A second slow honest holder that has not had a turn.
    honest2: bool,
    /// Rates are forced back to the setup values every step.
    resample: bool,
}

/// Malicious fast peer 1 chokes us whenever the generation has no owner, so
/// slow honest peer 0 is named first; once it is, peer 1 unchokes and, being
/// over 4x faster, takes the generation over and completes it with a bad block.
/// Returns (verified, generations failed).
fn snatch(v: Snatch) -> (bool, u32) {
    let mut h = H::new(256 * KIB as u32, 256 * KIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.join(1, None, true);
    let resample = |h: &mut H| {
        h.sample(0, 1e5, ticks::ms(30));
        // Peer 1 is gone once banned (its second sole failure).
        if h.s.peers[1].is_some() {
            h.sample(1, 8e6, ticks::ms(20));
        }
    };
    resample(&mut h);
    h.s.pieces[0].mixed_fails = 2;
    h.unchoke(0);
    let mut c = h.open(1, 0, None);
    let mut q: [VecDeque<BlockKey>; 3] = Default::default();
    if v.honest2 {
        h.join(2, None, true);
        h.sample(2, 1e5, ticks::ms(30));
        h.unchoke(2);
    }
    let absorb = |c: &mut Vec<Command>, q: &mut [VecDeque<BlockKey>; 3]| {
        for cmd in c.drain(..) {
            match cmd {
                Command::Request { peer, key, .. } => q[peer.0 as usize].push_back(key),
                Command::Cancel { peer, key } | Command::Retract { peer, key } => {
                    q[peer.0 as usize].retain(|k| *k != key)
                }
                _ => {}
            }
        }
    };
    let mut failed = 0;
    // Peer 1 joined choking us.
    let mut m_choked = true;
    for _ in 0..2000 {
        absorb(&mut c, &mut q);
        let aux = h.s.pieces[0].aux;
        let owner = h.s.aux.get(aux).and_then(|a| a.owner);
        let named = h.s.aux.get(aux).is_some_and(|a| !a.owners.is_empty());
        if owner.is_none() && !named && !m_choked {
            c.extend(h.ev(Event::Choked(PeerSlot(1))));
            m_choked = true;
            continue;
        }
        if owner.is_some_and(|o| o != PeerSlot(1)) && m_choked {
            c.extend(h.unchoke(1));
            m_choked = false;
            continue;
        }
        let mut hashc = Vec::new();
        // The honest peers: one block per step. Peer 1: all it was asked.
        for s in [0, 2] {
            if let Some(k) = q[s].pop_front() {
                hashc.extend(h.deliver(s as u32, k));
            }
        }
        if v.norace && !q[1].is_empty() {
            // All but its last block, then a choke, then the last block (it was
            // asked before the choke: same stream order).
            let last = q[1].pop_back().unwrap();
            let g = h.generation(0);
            while let Some(k) = q[1].pop_front() {
                hashc.extend(h.deliver(1, k));
            }
            let mut o = h.ev(Event::Choked(PeerSlot(1)));
            m_choked = true;
            absorb(&mut o, &mut q);
            hashc.extend(h.ev(Event::BlockDone {
                peer: PeerSlot(1),
                key: last,
                generation: g,
                dup: false,
            }));
        }
        while let Some(k) = q[1].pop_front() {
            hashc.extend(h.deliver(1, k));
        }
        if hashc.iter().any(|c| matches!(c, Command::Hash { .. })) {
            let contrib =
                h.s.aux
                    .get(h.s.pieces[0].aux)
                    .map(|a| a.contrib.clone())
                    .unwrap_or_default();
            let ok = !contrib.contains(&PeerSlot(1));
            // Peer 1 chokes us right after its last block, before the verdict.
            if !m_choked && !v.norace {
                hashc.extend(h.ev(Event::Choked(PeerSlot(1))));
                m_choked = true;
            }
            c.extend(h.hash_all(&hashc, ok));
            if !ok {
                failed += 1;
            }
        }
        c.extend(hashc);
        if h.s.is_verified(PieceIdx(0)) {
            break;
        }
        if v.resample {
            resample(&mut h);
        }
        let t = h.now + ticks::ms(100);
        c.extend(h.at(t).tick());
    }
    (h.s.is_verified(PieceIdx(0)), failed)
}

/// A peer that takes a generation over for speed answers for it: a fast
/// malicious peer that lets a slow honest one start each generation and then
/// snatches it cannot fail every generation (review of PR #6, major 1).
#[test]
fn parole_a_fast_peer_snatching_generations_cannot_livelock_the_piece() {
    for norace in [false, true] {
        for resample in [false, true] {
            for honest2 in [false, true] {
                let v = Snatch {
                    norace,
                    honest2,
                    resample,
                };
                let (ok, failed) = snatch(v);
                assert!(ok && failed <= 3, "{v:?}: verified {ok}, {failed} failures");
            }
        }
    }
}

struct Sim {
    rate: f64,
    lat: Tick,
    /// Requests queued at the peer: (key, earliest start).
    q: VecDeque<(BlockKey, Tick)>,
    busy_until: Tick,
    choked: bool,
}

/// Honest peers with a FIFO queue each, serving blocks at `rates` after
/// `lats` ms. `chokes` are (peer, from s, to s); `hiccup` (peer, at s) drops
/// that peer's first request of piece 0 from then on. Returns the time piece 0
/// took to verify, in seconds, if it did within `horizon_s`.
fn honest(
    rates: &[f64],
    lats: &[u64],
    piece_kib: u64,
    chokes: &[(u32, f64, f64)],
    hiccup: Option<(u32, f64)>,
    horizon_s: f64,
) -> Option<f64> {
    honest_joining(rates, lats, &[], true, piece_kib, chokes, hiccup, horizon_s)
}

/// `honest`, where peer `i` connects `joins[i]` s in (0 or missing: at the
/// start). `sampled`: every peer starts with a long rate history.
#[allow(clippy::too_many_arguments)]
fn honest_joining(
    rates: &[f64],
    lats: &[u64],
    joins: &[f64],
    sampled: bool,
    piece_kib: u64,
    chokes: &[(u32, f64, f64)],
    hiccup: Option<(u32, f64)>,
    horizon_s: f64,
) -> Option<f64> {
    honest_after_losses(
        rates,
        lats,
        joins,
        sampled,
        piece_kib,
        chokes,
        hiccup,
        horizon_s,
        &[],
    )
}

/// `honest_joining`, where piece 0 has already lost `losses` takeovers (to
/// other hosts: every peer here comes from a host of its own).
#[allow(clippy::too_many_arguments)]
fn honest_after_losses(
    rates: &[f64],
    lats: &[u64],
    joins: &[f64],
    sampled: bool,
    piece_kib: u64,
    chokes: &[(u32, f64, f64)],
    hiccup: Option<(u32, f64)>,
    horizon_s: f64,
    losses: &[(SocketAddr, u8)],
) -> Option<f64> {
    let pl = piece_kib * KIB;
    let mut h = H::new(pl as u32, 8 * pl, 64 * MIB, SchedConfig::default());
    for &(origin, n) in losses {
        h.s.parole_lost.push(Loss {
            piece: 0,
            origin,
            n,
        });
    }
    let n = rates.len();
    let join_at = |i: usize| joins.get(i).copied().unwrap_or(0.0);
    let mut joined = vec![false; n];
    let mut peers: Vec<Sim> = Vec::new();
    for (i, &r) in rates.iter().enumerate() {
        if join_at(i) == 0.0 {
            h.join(i as u32, None, true);
            if sampled {
                h.sample(i as u32, r, ticks::ms(lats[i]));
            }
            joined[i] = true;
        }
        peers.push(Sim {
            rate: r,
            lat: ticks::ms(lats[i]),
            q: VecDeque::new(),
            busy_until: 0,
            choked: false,
        });
    }
    h.s.pieces[0].mixed_fails = 2;
    let t0 = h.now;
    let mut c = Vec::new();
    for i in (0..n).filter(|&i| joined[i]) {
        c.extend(h.unchoke(i as u32));
    }
    c.extend(h.open(1, 0, Some(400_000)));
    let mut hiccuped = false;
    let mut choke_ev: BTreeMap<Tick, Vec<(u32, bool)>> = BTreeMap::new();
    for &(s, a, b) in chokes {
        choke_ev
            .entry(t0 + (a * 1e6) as Tick)
            .or_default()
            .push((s, true));
        choke_ev
            .entry(t0 + (b * 1e6) as Tick)
            .or_default()
            .push((s, false));
    }
    let end = t0 + (horizon_s * 1e6) as Tick;
    while h.now < end {
        for cmd in std::mem::take(&mut c) {
            match cmd {
                Command::Request { peer, key, .. } => {
                    let s = peer.0 as usize;
                    let lost = hiccup.is_some_and(|(hs, at)| {
                        !hiccuped
                            && hs as usize == s
                            && key.piece.0 == 0
                            && h.now >= t0 + (at * 1e6) as Tick
                    });
                    hiccuped |= lost;
                    c.extend(h.ev(Event::Sent { peer, key }));
                    if !lost && !peers[s].choked {
                        let start = h.now + peers[s].lat;
                        peers[s].q.push_back((key, start));
                    }
                }
                Command::Cancel { peer, key } | Command::Retract { peer, key } => {
                    peers[peer.0 as usize].q.retain(|x| x.0 != key);
                }
                cmd @ Command::Hash { .. } => c.extend(h.hash_all(&[cmd], true)),
                _ => {}
            }
        }
        if !c.is_empty() {
            continue;
        }
        let t = h.now + ticks::ms(10);
        h.at(t);
        for i in 0..n {
            if !joined[i] && h.now >= t0 + (join_at(i) * 1e6) as Tick {
                joined[i] = true;
                c.extend(h.join(i as u32, None, true));
                if sampled {
                    h.sample(i as u32, rates[i], ticks::ms(lats[i]));
                }
                c.extend(h.unchoke(i as u32));
            }
        }
        let due: Vec<_> = choke_ev
            .range(..=h.now)
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        for (k, v) in due {
            choke_ev.remove(&k);
            for (s, on) in v {
                let su = s as usize;
                if !joined[su] {
                    continue;
                }
                peers[su].choked = on;
                if on {
                    c.extend(h.ev(Event::Choked(PeerSlot(s))));
                    for (key, _) in std::mem::take(&mut peers[su].q) {
                        c.extend(h.ev(Event::Rejected {
                            peer: PeerSlot(s),
                            key,
                            refused: false,
                        }));
                    }
                } else {
                    c.extend(h.unchoke(s));
                }
            }
        }
        for (s, pr) in peers.iter_mut().enumerate() {
            while let Some(&(key, start)) = pr.q.front() {
                let done = start.max(pr.busy_until) + (16384.0 / pr.rate * 1e6) as Tick;
                if done > h.now {
                    break;
                }
                pr.q.pop_front();
                pr.busy_until = done;
                let generation = h.generation(key.piece.0);
                c.extend(h.ev(Event::BlockDone {
                    peer: PeerSlot(s as u32),
                    key,
                    generation,
                    dup: false,
                }));
            }
            if pr.q.is_empty() {
                pr.busy_until = pr.busy_until.max(h.now);
            }
        }
        c.extend(h.tick());
        if h.s.is_verified(PieceIdx(0)) {
            return Some((h.now - t0) as f64 / 1e6);
        }
    }
    None
}

/// A piece on parole whose fast owner chokes us for a moment (a routine
/// rechoke) goes back to it once it unchokes, rather than staying with a slow
/// holder for the rest of the generation (review of PR #6, major 2: 97 s for a
/// 4 MiB piece where main took 7 s).
#[test]
fn parole_a_routine_choke_does_not_leave_the_piece_with_a_slow_holder() {
    for (kib, rates, lats, limit) in [
        (4096u64, [4e6, 40e3], [30u64, 3000], 4.0),
        (4096, [4e6, 100e3], [30, 1500], 4.0),
        (2048, [4e6, 60e3], [30, 2000], 3.0),
        (1024, [4e6, 40e3], [30, 30], 2.0),
    ] {
        let t = honest(&rates, &lats, kib, &[(0, 0.15, 0.4)], None, 300.0);
        assert!(
            t.is_some_and(|t| t < limit),
            "{kib} KiB, rates {rates:?}, lats {lats:?}: verified after {t:?} s"
        );
    }
    // Two slow holders.
    let t = honest(
        &[4e6, 40e3, 60e3],
        &[30, 1000, 1000],
        1024,
        &[(0, 0.15, 0.4)],
        None,
        300.0,
    );
    assert!(t.is_some_and(|t| t < 4.0), "two slow holders: {t:?} s");
    // A fast owner whose request is lost once.
    let t = honest(&[4e6, 40e3], &[30, 1000], 1024, &[], Some((0, 0.05)), 300.0);
    assert!(t.is_some_and(|t| t < 4.0), "lost request: {t:?} s");
}

/// A peer that reconnects after parole turns began comes after every peer
/// that was there, also once someone else passes later (review of PR #6).
#[test]
fn parole_reconnecting_buys_no_fresh_turn() {
    let mut h = H::new(256 * KIB as u32, 8 * MIB, 64 * MIB, no_dup());
    for s in 0..3 {
        h.join(s, None, true);
        h.sample(s, 2e6, ticks::ms(30));
    }
    h.s.pieces[0].mixed_fails = 2;
    // Peer 1 failed a generation alone, then reconnects as peer 3.
    h.s.pass_turn(0, PeerSlot(1));
    h.ev(Event::PeerLeft(PeerSlot(1)));
    let t = h.now + ticks::secs(1);
    h.at(t);
    h.join(3, None, true);
    h.sample(3, 8e6, ticks::ms(10));
    // Later, honest peer 2 passes (it choked us while owning a generation).
    let t = h.now + ticks::secs(1);
    h.at(t);
    h.s.pass_turn(0, PeerSlot(2));
    for s in [0, 2, 3] {
        h.unchoke(s);
    }
    assert!(!h.s.solo_blocked(0, 0), "peer 0 has the earliest turn");
    assert!(h.s.solo_blocked(2, 0));
    assert!(
        h.s.solo_blocked(3, 0),
        "the reconnected peer jumped the queue"
    );
    // Peer 0 gone: peer 2, which was there before, still comes first.
    h.ev(Event::PeerLeft(PeerSlot(0)));
    assert!(!h.s.solo_blocked(2, 0));
    assert!(
        h.s.solo_blocked(3, 0),
        "the reconnected peer jumped the queue"
    );
}

/// A fast honest peer that connects after parole turns began takes the piece
/// from a slow owner like any holder (review of PR #6, round 2: a slow holder
/// kept a 4 MiB piece for 40-100 s where main took 2-11 s). Fast X chokes us
/// for good at 0.1 s, slow S owns, fast F connects at `join` s.
#[test]
fn parole_a_fast_peer_that_connects_later_takes_over_from_a_slow_owner() {
    for (kib, srate, slat) in [
        (4096u64, 100e3, 30u64),
        (4096, 40e3, 300),
        (1024, 100e3, 30),
    ] {
        for join in [1.0, 5.0, 10.0] {
            for sampled in [true, false] {
                let t = honest_joining(
                    &[4e6, srate, 4e6],
                    &[30, slat, 30],
                    &[0.0, 0.0, join],
                    sampled,
                    kib,
                    &[(0, 0.1, 1000.0)],
                    None,
                    300.0,
                );
                assert!(
                    t.is_some_and(|t| t < join + 3.0),
                    "{kib} KiB, S {srate} B/s {slat} ms, F joins at {join} s, \
                     sampled {sampled}: verified after {t:?} s"
                );
            }
        }
    }
}

/// Takeovers lost by other hosts bar no one else: an honest fast peer that
/// connects later still takes the piece from a slow owner after two takeovers
/// were lost, each by one host or both by the same (review of PR #14, major:
/// counted per piece, they barred every newcomer). The losses are made
/// before any turn ends, so they are the only thing that could stop F.
#[test]
fn parole_takeovers_lost_by_other_hosts_bar_no_newcomer() {
    let a = SocketAddr::from(([198, 51, 100, 1], 6881));
    let b = SocketAddr::from(([198, 51, 100, 2], 0));
    for losses in [vec![(a, 1), (b, 1)], vec![(a, 2)], vec![(b, 2)]] {
        for join in [1.0, 5.0] {
            let t = honest_after_losses(
                &[4e6, 100e3, 4e6],
                &[30, 30, 30],
                &[0.0, 0.0, join],
                true,
                4096,
                &[(0, 0.1, 1000.0)],
                None,
                300.0,
                &losses,
            );
            assert!(
                t.is_some_and(|t| t < join + 3.0),
                "losses {losses:?}, F joins at {join} s: verified after {t:?} s"
            );
        }
    }
}

/// Lost takeovers bar an origin: its own two, or its IP's, by a peer known by
/// its IP alone (an inbound one, port 0); never another port's of its IP (a
/// NAT neighbour's, PR #17 review, round 2), another host's, nor another
/// piece's.
#[test]
fn parole_lost_takeovers_bar_by_origin_or_ip_alone() {
    let mut h = H::simple(256 * KIB as u32, 8 * MIB, 64 * MIB);
    let at = |ip: u8, port: u16| SocketAddr::from(([198, 51, 100, ip], port));
    let set = |h: &mut H, ls: &[(u32, SocketAddr, u8)]| {
        h.s.parole_lost = ls
            .iter()
            .map(|&(piece, origin, n)| Loss { piece, origin, n })
            .collect();
    };
    set(&mut h, &[(0, at(1, 6881), 2)]);
    assert!(h.s.parole_barred(0, at(1, 6881)), "its own two");
    assert!(!h.s.parole_barred(0, at(1, 6882)), "another port of the IP");
    assert!(!h.s.parole_barred(0, at(1, 0)), "the IP, one port lost");
    assert!(!h.s.parole_barred(0, at(2, 6881)), "another host");
    assert!(!h.s.parole_barred(1, at(1, 6881)), "another piece");
    set(&mut h, &[(0, at(1, 6881), 1)]);
    assert!(!h.s.parole_barred(0, at(1, 6881)), "one loss");
    set(&mut h, &[(0, at(1, 0), 2)]);
    assert!(h.s.parole_barred(0, at(1, 0)), "an inbound peer's IP");
    assert!(
        h.s.parole_barred(0, at(1, 6881)),
        "a port of an IP that lost"
    );
    set(
        &mut h,
        &[
            (0, at(1, 6881), 2),
            (0, at(1, 6882), 2),
            (0, at(1, 6883), 1),
        ],
    );
    assert!(!h.s.parole_barred(0, at(1, 6884)), "five over its ports");
    set(
        &mut h,
        &[
            (0, at(1, 6881), 2),
            (0, at(1, 6882), 2),
            (0, at(1, 6883), 2),
        ],
    );
    assert!(!h.s.parole_barred(0, at(1, 6884)), "six over three ports");
    assert!(
        !h.s.parole_barred(0, at(1, 0)),
        "six over three ports, inbound"
    );
}

#[derive(Clone, Copy, Debug)]
struct Trickle {
    piece_kib: u64,
    /// M's rate once it slowed down, before the first failure.
    mid: f64,
    /// Honest F owns first and chokes us from 0.15 to 0.4 s; M, owning
    /// meanwhile, sends bad blocks. Otherwise M wins the first turn by looking
    /// fast and sends 4 bad blocks before slowing to `mid`.
    route2: bool,
    /// A slow honest holder (100 KB/s) besides F.
    slow_extra: bool,
}

/// Malicious M spoils a generation that honest F finishes, then trickles
/// (down to 15 KB/s, 3 s latency, over 30-60 s: slow, but within every timeout
/// and the snub rule) whenever it owns one. Slot 0 is F (4 MB/s), 1 is M.
/// Returns (seconds to verify, failures).
fn trickle(v: Trickle) -> (Option<f64>, u32) {
    let pl = v.piece_kib * KIB;
    let mut h = H::new(pl as u32, 8 * pl, 256 * MIB, SchedConfig::default());
    let (tr, tl, ramp): (f64, f64, f64) = (15e3, 3000.0, if v.route2 { 30.0 } else { 60.0 });
    let mut rates = vec![4e6, if v.route2 { v.mid } else { 8e6 }];
    if v.slow_extra {
        rates.push(100e3);
    }
    let n = rates.len();
    let mut peers: Vec<Sim> = Vec::new();
    for (i, &r) in rates.iter().enumerate() {
        h.join(i as u32, None, true);
        h.sample(i as u32, r, ticks::ms(30));
        peers.push(Sim {
            rate: r,
            lat: ticks::ms(30),
            q: VecDeque::new(),
            busy_until: 0,
            choked: false,
        });
    }
    h.s.pieces[0].mixed_fails = 2;
    let t0 = h.now;
    let mut c = Vec::new();
    for i in 0..n {
        c.extend(h.unchoke(i as u32));
    }
    c.extend(h.open(1, 0, Some(400_000)));
    let mut bad = None;
    // The generation each request was made for: a peer answers what it was
    // asked, also once the piece has restarted.
    let mut asked: Vec<(usize, BlockKey, crate::Gen)> = Vec::new();
    let (mut m_sent, mut failures) = (0u32, 0u32);
    let mut phase_start = t0;
    let end = t0 + ticks::secs(3600);
    while h.now < end {
        for cmd in std::mem::take(&mut c) {
            match cmd {
                Command::Request {
                    peer,
                    key,
                    generation,
                    ..
                } => {
                    let s = peer.0 as usize;
                    asked.retain(|x| (x.0, x.1) != (s, key));
                    asked.push((s, key, generation));
                    c.extend(h.ev(Event::Sent { peer, key }));
                    let start = h.now + peers[s].lat;
                    peers[s].q.push_back((key, start));
                }
                Command::Cancel { peer, key } | Command::Retract { peer, key } => {
                    peers[peer.0 as usize].q.retain(|x| x.0 != key);
                }
                cmd @ Command::Hash { piece, .. } if piece.0 != 0 => {
                    c.extend(h.hash_all(&[cmd], true));
                }
                cmd @ Command::Hash { .. } => {
                    let g = h.generation(0);
                    c.extend(h.hash_all(&[cmd], bad != Some(g)));
                    if h.generation(0) != g {
                        failures += 1;
                        phase_start = h.now;
                    }
                }
                _ => {}
            }
        }
        if !c.is_empty() {
            continue;
        }
        let t = h.now + ticks::ms(10);
        h.at(t);
        let el = (h.now - t0) as f64 / 1e6;
        if v.route2 && failures == 0 {
            if (0.15..0.2).contains(&el) && !peers[0].choked {
                peers[0].choked = true;
                c.extend(h.ev(Event::Choked(PeerSlot(0))));
                for (key, _) in std::mem::take(&mut peers[0].q) {
                    c.extend(h.ev(Event::Rejected {
                        peer: PeerSlot(0),
                        key,
                        refused: false,
                    }));
                }
            }
            if el >= 0.4 && peers[0].choked {
                peers[0].choked = false;
                c.extend(h.unchoke(0));
            }
        } else if failures == 0 {
            if m_sent >= 4 {
                peers[1].rate = v.mid;
            }
        } else {
            let x = ((h.now - phase_start) as f64 / 1e6 / ramp).min(1.0);
            peers[1].rate = v.mid * (tr / v.mid).powf(x);
            peers[1].lat = (30e3 * (tl / 30.0).powf(x)) as Tick;
        }
        for (s, pr) in peers.iter_mut().enumerate() {
            while let Some(&(key, start)) = pr.q.front() {
                let done = start.max(pr.busy_until) + (16384.0 / pr.rate * 1e6) as Tick;
                if done > h.now {
                    break;
                }
                pr.q.pop_front();
                pr.busy_until = done;
                let generation = asked
                    .iter()
                    .position(|x| (x.0, x.1) == (s, key))
                    .map_or_else(|| h.generation(key.piece.0), |i| asked.swap_remove(i).2);
                if key.piece.0 == 0 && s == 1 {
                    m_sent += 1;
                    if failures == 0 && (m_sent <= 4 || v.route2) {
                        bad = Some(generation);
                    }
                }
                c.extend(h.ev(Event::BlockDone {
                    peer: PeerSlot(s as u32),
                    key,
                    generation,
                    dup: false,
                }));
            }
            if pr.q.is_empty() {
                pr.busy_until = pr.busy_until.max(h.now);
            }
        }
        c.extend(h.tick());
        if h.s.is_verified(PieceIdx(0)) {
            return (Some((h.now - t0) as f64 / 1e6), failures);
        }
    }
    (None, failures)
}

/// A malicious peer that gets the only fast honest holder blamed cannot then
/// keep the piece at a trickle (review of PR #6, round 2: 16 MiB took 409 s,
/// and 924 s after a routine choke, where 9-21 s was possible): whoever takes
/// the piece over restarts the generation and answers for it alone, so the
/// fast peer is never barred from taking over.
#[test]
fn parole_a_malicious_owner_cannot_keep_the_piece_at_a_trickle() {
    for (piece_kib, mid, route2, slow_extra, limit) in [
        (16384u64, 800e3, false, false, 30.0),
        (16384, 800e3, false, true, 30.0),
        (16384, 400e3, true, false, 30.0),
        (4096, 400e3, true, false, 10.0),
    ] {
        let v = Trickle {
            piece_kib,
            mid,
            route2,
            slow_extra,
        };
        let (t, failures) = trickle(v);
        eprintln!("{v:?}: {t:?} s, {failures} failures");
        assert!(
            t.is_some_and(|t| t < limit),
            "{v:?}: verified after {t:?} s, {failures} failures"
        );
    }
}

/// A holder whose own timed-out requests cover every block still missing
/// cannot be asked for any of them (I7), so it does not hold the generation
/// back from one that can (Codex review of PR #6). Fast peer 0 times out on
/// the last block and hands it to slow peer 1; peer 1 chokes us for a moment,
/// which puts peer 0's turn first again, yet peer 1 gets the block back once
/// it unchokes rather than after peer 0's entry expires (60 s).
#[test]
fn parole_a_holder_stuck_on_its_own_timed_out_blocks_gives_way() {
    let mut h = H::new(256 * KIB as u32, 256 * KIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.join(1, None, true);
    h.sample(0, 4e6, ticks::ms(20));
    h.sample(1, 1e5, ticks::ms(20));
    h.s.pieces[0].mixed_fails = 2;
    h.unchoke(0);
    let mut c = h.open(1, 0, Some(4_000_000));
    c.extend(h.tick());
    let to0: Vec<BlockKey> = super::requests_to(&c, 0)
        .into_iter()
        .filter(|k| k.piece.0 == 0)
        .collect();
    assert_eq!(to0.len(), 16);
    h.unchoke(1);
    for k in &to0[..15] {
        h.deliver(0, *k);
    }
    let last = to0[15];
    let mut asked = false;
    for _ in 0..100 {
        let t = h.now + ticks::ms(100);
        if super::requests_to(&h.at(t).tick(), 1).contains(&last) {
            asked = true;
            break;
        }
    }
    assert!(asked, "the timed-out block never went to peer 1");
    // A routine rechoke by peer 1: it stops owning and passes its turn.
    h.ev(Event::Choked(PeerSlot(1)));
    let t = h.now + ticks::ms(200);
    h.at(t).tick();
    let mut c = h.unchoke(1);
    for i in 0..50 {
        c.extend(h.tick());
        if super::requests_to(&c, 1).contains(&last) {
            return;
        }
        c.clear();
        assert!(i < 49, "peer 1 was not asked again within 5 s");
        let t = h.now + ticks::ms(100);
        h.at(t);
    }
}

/// The generation peer `slot` was asked block `key` in (its latest request).
fn asked_gen(h: &H, slot: u32, key: BlockKey) -> seedpipe_types::Gen {
    h.log
        .iter()
        .rev()
        .find_map(|(_, c)| match c {
            Command::Request {
                peer,
                key: k,
                generation,
                ..
            } if peer.0 == slot && *k == key => Some(*generation),
            _ => None,
        })
        .unwrap_or_else(|| h.generation(key.piece.0))
}

/// A piece that verifies forgets the takeovers lost in its parole episode,
/// also those a connected peer would carry to its origin when it leaves
/// (`Peer::parole_lost`): if the piece is evicted and goes on parole again,
/// they would bar its origin with no loss in the new episode (PR #18 review).
#[test]
fn parole_a_verified_piece_forgets_a_connected_peers_losses() {
    let mut h = H::new(256 * KIB as u32, 8 * MIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.join_from(1, None, true, M_HOST);
    for s in 0..2 {
        h.sample(s, 2e6, ticks::ms(30));
    }
    h.s.pieces[0].mixed_fails = 2;
    h.s.pieces[0].heir = Some(PeerSlot(1));
    h.unchoke(0);
    let mut c = h.unchoke(1);
    c.extend(h.open(1, 0, None));
    assert_eq!(h.s.parole_owner(0), Some(PeerSlot(1)), "the heir owns");
    c.extend(h.ev(Event::Choked(PeerSlot(1))));
    c.extend(h.tick());
    c.extend(h.unchoke(1));
    assert_eq!(h.s.pieces[0].outpaced.as_slice(), &[(PeerSlot(1), 1)]);
    for _ in 0..10_000 {
        if h.s.is_verified(PieceIdx(0)) {
            break;
        }
        let mut next = Vec::new();
        for cmd in &c {
            match cmd {
                Command::Request { peer, key, .. } => next.extend(h.deliver(peer.0, *key)),
                Command::Hash { .. } => next.extend(h.hash_all(std::slice::from_ref(cmd), true)),
                _ => {}
            }
        }
        if next.is_empty() {
            let t = h.now + ticks::ms(50);
            h.at(t);
            next = h.tick();
        }
        c = next;
    }
    assert!(h.s.is_verified(PieceIdx(0)), "the piece verified");
    h.ev(Event::Choked(PeerSlot(0)));
    h.ev(Event::Evicted(PieceIdx(0)));
    h.s.pieces[0].mixed_fails = 2;
    h.ev(Event::PeerLeft(PeerSlot(1)));
    assert_eq!(
        lost_by(&h, 0, M_HOST),
        0,
        "a loss from the episode before the verdict"
    );
}

/// Slot 0: slow honest S (100 KB/s). Attacker M (8 MB/s, sampled) stays choked
/// until S has 80% of a 4 MiB parole piece, then unchokes, takes the piece over
/// (the generation restarts) and chokes us as soon as it is asked for a block
/// of it. With `reconnect`, after two takeovers it leaves and connects again
/// (PR #6 review, round 3: on main, into a fresh slot each time, it restarted
/// the piece forever, 296 restarts in 5000 s), cycling through `slots` slots
/// from 1 on: one is the engine's lowest free slot, its own; more model an
/// attacker that holds connections open to land in fresh ones. It comes from
/// `M_HOST`, or from a new port of its IP each time with `new_port` (a peer
/// we dial that listens on a new port, or one that connects to us and
/// announces a new BEP 10 `p`: a fresh origin each time). Returns (seconds to
/// verify, restarts, connections).
fn restarter(
    reconnect: bool,
    new_port: bool,
    slots: u32,
    horizon_s: f64,
) -> (Option<f64>, u32, u32) {
    let pl = 4 * MIB;
    let mut h = H::new(pl as u32, 8 * pl, 256 * MIB, SchedConfig::default());
    let s_rate = 100e3;
    h.join(0, None, true);
    h.sample(0, s_rate, ticks::ms(30));
    let (mut m, mut conns) = (1u32, 1u32);
    h.join_from(m, None, true, M_HOST);
    h.sample(m, 8e6, ticks::ms(20));
    h.s.pieces[0].mixed_fails = 2;
    let t0 = h.now;
    let mut c = h.unchoke(0);
    c.extend(h.open(1, 0, Some(400_000)));
    let mut sq: VecDeque<(BlockKey, Tick)> = VecDeque::new();
    let mut busy: Tick = 0;
    let (mut m_choked, mut restarts, mut m_takes) = (true, 0u32, 0u32);
    let end = t0 + (horizon_s * 1e6) as Tick;
    while h.now < end {
        let mut m_asked = false;
        for cmd in std::mem::take(&mut c) {
            match cmd {
                Command::Request { peer, key, .. } => {
                    c.extend(h.ev(Event::Sent { peer, key }));
                    if peer.0 == 0 {
                        sq.push_back((key, h.now + ticks::ms(30)));
                    } else if peer.0 == m && key.piece.0 == 0 {
                        if !m_asked && !m_choked {
                            m_takes += 1;
                        }
                        m_asked = true;
                    }
                }
                Command::Cancel { peer, key } | Command::Retract { peer, key } if peer.0 == 0 => {
                    sq.retain(|x| x.0 != key);
                }
                Command::Reset { piece, .. } if piece.0 == 0 => restarts += 1,
                cmd @ Command::Hash { .. } => c.extend(h.hash_all(&[cmd], true)),
                _ => {}
            }
        }
        if m_asked && !m_choked {
            m_choked = true;
            c.extend(h.ev(Event::Choked(PeerSlot(m))));
            let keys: Vec<BlockKey> = h.s.peers[m as usize]
                .as_ref()
                .map(|p| p.reqs.iter().map(|e| e.key).collect())
                .unwrap_or_default();
            for key in keys {
                c.extend(h.ev(Event::Rejected {
                    peer: PeerSlot(m),
                    key,
                    refused: false,
                }));
            }
        }
        if !c.is_empty() {
            continue;
        }
        let t = h.now + ticks::ms(10);
        h.at(t);
        if reconnect && m_takes >= 2 && m_choked {
            m_takes = 0;
            c.extend(h.ev(Event::PeerLeft(PeerSlot(m))));
            conns += 1;
            m = 1 + (conns - 1) % slots;
            let port = if new_port { 6880 + conns as u16 } else { 6881 };
            c.extend(h.join_from(m, None, true, SocketAddr::new(M_HOST.ip(), port)));
            h.sample(m, 8e6, ticks::ms(20));
        }
        let pc = &h.s.pieces[0];
        let frac = pc.nrecv as f64 / pc.nblocks as f64;
        if m_choked && h.s.parole_owner(0) == Some(PeerSlot(0)) && frac >= 0.8 {
            m_choked = false;
            h.sample(m, 8e6, ticks::ms(20));
            c.extend(h.unchoke(m));
        }
        while let Some(&(key, start)) = sq.front() {
            let done = start.max(busy) + (16384.0 / s_rate * 1e6) as Tick;
            if done > h.now {
                break;
            }
            sq.pop_front();
            busy = done;
            let generation = asked_gen(&h, 0, key);
            c.extend(h.ev(Event::BlockDone {
                peer: PeerSlot(0),
                key,
                generation,
                dup: false,
            }));
        }
        if sq.is_empty() {
            busy = busy.max(h.now);
        }
        c.extend(h.tick());
        if h.s.is_verified(PieceIdx(0)) {
            return (Some((h.now - t0) as f64 / 1e6), restarts, conns);
        }
    }
    (None, restarts, conns)
}

/// A restarter that reconnects buys no fresh takeovers, so the piece verifies
/// as soon as with a restarter that stays: in a fresh slot, its origin lost
/// [`crate::piece::TAKEOVER_LOSSES`] takeovers (`Scheduler::parole_lost`); in
/// its own slot (the engine's lowest free one), from a new port each time,
/// the slot did (`Piece::outpaced`). From new ports over several slots it
/// buys that many per slot, as on 11c9c76, which the peer cap bounds.
#[test]
fn parole_a_reconnecting_restarter_buys_no_fresh_takeovers() {
    let (stays, r0, _) = restarter(false, false, 1, 600.0);
    assert!(
        stays.is_some(),
        "the staying restarter: {stays:?}, {r0} restarts"
    );
    for (new_port, slots) in [(false, 1000), (false, 1), (true, 1)] {
        let (t, r, conns) = restarter(true, new_port, slots, 600.0);
        assert!(
            t.is_some() && t <= stays && r <= r0,
            "the reconnecting restarter, new ports {new_port}, {slots} slots: \
             {t:?} s, {r} restarts, {conns} connections \
             (staying: {stays:?} s, {r0} restarts)"
        );
    }
    let slots = 4;
    let (t, r, conns) = restarter(true, true, slots, 3000.0);
    // Two restarts a lost takeover: one for it, one when it is lost.
    let bound = 2 * u32::from(crate::piece::TAKEOVER_LOSSES) * slots;
    assert!(
        t.is_some() && r <= bound,
        "the restarter from new ports over {slots} slots: {t:?} s, {r} restarts, \
         {conns} connections (staying: {stays:?} s, {r0} restarts)"
    );
}

/// A peer that reuses a slot is not the heir of a takeover (PR #6 review,
/// round 3), but the slot keeps the takeovers it lost (`Piece::outpaced`, as
/// on 11c9c76), so reconnecting into it from a fresh address buys none back
/// (PR #17 review, round 2). Those losses are not the new peer's own: it adds
/// none to its origin when it leaves. The old host's losses stay
/// (`Scheduler::parole_lost`).
#[test]
fn parole_a_peer_in_a_reused_slot_inherits_its_losses_not_its_takeover() {
    let mut h = H::new(256 * KIB as u32, 8 * MIB, 64 * MIB, no_dup());
    for s in 0..2 {
        h.join(s, None, true);
        h.sample(s, 2e6, ticks::ms(30));
    }
    h.s.pieces[0].mixed_fails = 2;
    h.s.pieces[0].heir = Some(PeerSlot(1));
    h.s.pieces[0].outpaced.push((PeerSlot(1), 2));
    h.s.parole_lost.push(Loss {
        piece: 0,
        origin: M_HOST,
        n: 2,
    });
    h.ev(Event::PeerLeft(PeerSlot(1)));
    let t = h.now + ticks::secs(1);
    h.at(t);
    let other = SocketAddr::from(([198, 51, 100, 9], 6881));
    h.join_from(1, None, true, other);
    let pc = &h.s.pieces[0];
    assert_eq!(pc.heir, None, "the new peer in slot 1 inherited the heir");
    assert_eq!(
        pc.outpaced.as_slice(),
        &[(PeerSlot(1), 2)],
        "the slot forgot"
    );
    assert_eq!(lost_by(&h, 0, M_HOST), 2);
    h.ev(Event::PeerLeft(PeerSlot(1)));
    assert_eq!(
        lost_by(&h, 0, other),
        0,
        "the slot's losses went to its origin"
    );
}

/// A taker that leaves loses the piece, which counts against its host
/// (`Scheduler::parole_lost`) and its slot (`Piece::outpaced`), but not
/// against the origin of a peer that reuses the slot.
#[test]
fn parole_a_taker_that_leaves_lost_by_its_host_and_its_slot() {
    let mut h = H::new(256 * KIB as u32, 8 * MIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.join_from(1, None, true, M_HOST);
    for s in 0..2 {
        h.sample(s, 2e6, ticks::ms(30));
    }
    h.s.pieces[0].mixed_fails = 2;
    h.s.pieces[0].heir = Some(PeerSlot(1));
    h.unchoke(0);
    h.unchoke(1);
    h.open(1, 0, None);
    assert_eq!(h.s.parole_owner(0), Some(PeerSlot(1)), "the heir owns");
    h.ev(Event::PeerLeft(PeerSlot(1)));
    h.tick();
    assert_eq!(lost_by(&h, 0, M_HOST), 1, "the taker lost the piece");
    let t = h.now + ticks::secs(1);
    h.at(t);
    let other = SocketAddr::from(([198, 51, 100, 9], 6881));
    h.join_from(1, None, true, other);
    let pc = &h.s.pieces[0];
    assert_eq!(
        pc.outpaced.as_slice(),
        &[(PeerSlot(1), 1)],
        "the slot forgot"
    );
    h.ev(Event::PeerLeft(PeerSlot(1)));
    assert_eq!(
        lost_by(&h, 0, other),
        0,
        "the slot's loss went to its origin"
    );
}

/// A taker whose own generation fails its hash lost the piece too
/// (`Scheduler::parole_lost`): a peer that takes over, spoils and reconnects
/// buys no fresh takeovers either.
#[test]
fn parole_a_taker_whose_generation_fails_lost_the_piece() {
    let mut h = H::new(256 * KIB as u32, 8 * MIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.join_from(1, None, true, M_HOST);
    for s in 0..2 {
        h.sample(s, 2e6, ticks::ms(30));
    }
    h.s.pieces[0].mixed_fails = 2;
    h.s.pieces[0].heir = Some(PeerSlot(1));
    h.unchoke(0);
    h.unchoke(1);
    let mut c = h.open(1, 0, None);
    assert_eq!(h.s.parole_owner(0), Some(PeerSlot(1)), "the heir owns");
    for _ in 0..50 {
        let mut next = Vec::new();
        for cmd in std::mem::take(&mut c) {
            match cmd {
                Command::Request { peer, key, .. } if peer.0 == 1 && key.piece.0 == 0 => {
                    next.extend(h.deliver(1, key));
                }
                cmd @ Command::Hash { .. } => next.extend(h.hash_all(&[cmd], false)),
                _ => {}
            }
        }
        c = next;
        if lost(&h, 0) > 0 {
            break;
        }
    }
    assert_eq!(
        lost_by(&h, 0, M_HOST),
        1,
        "the taker spoiled its generation"
    );
    assert_eq!(
        h.s.pieces[0].outpaced.as_slice(),
        &[(PeerSlot(1), 1)],
        "and lost it by its slot"
    );
}

/// Slot 0: slow honest S (100 KB/s). Attacker M (8 MB/s, sampled) stays choked
/// until S owns half of a 4 MiB parole piece, then unchokes and takes it over
/// (the generation restarts), sends the whole generation spoiled, and leaves
/// before the verdict, so it is no sole sender when the hash fails and its
/// give-up is skipped while the piece hashes (Codex review of PR #14). It
/// connects again in a fresh slot and repeats. Returns (seconds to verify,
/// generations M spoiled).
fn departing_spoiler(horizon_s: f64) -> (Option<f64>, u32) {
    let pl = 4 * MIB;
    let mut h = H::new(pl as u32, 8 * pl, 256 * MIB, SchedConfig::default());
    let (s_rate, m_rate) = (100e3, 8e6);
    h.join(0, None, true);
    h.sample(0, s_rate, ticks::ms(30));
    let mut m = 1u32;
    h.join_from(m, None, true, M_HOST);
    h.sample(m, m_rate, ticks::ms(20));
    h.s.pieces[0].mixed_fails = 2;
    let t0 = h.now;
    let mut c = h.unchoke(0);
    c.extend(h.open(1, 0, Some(400_000)));
    // Per sender: requests in order, and when its link is free.
    let mut q: [VecDeque<(BlockKey, Tick)>; 2] = [VecDeque::new(), VecDeque::new()];
    let mut busy: [Tick; 2] = [0; 2];
    let (mut m_choked, mut m_sent, mut spoiled) = (true, false, 0u32);
    let end = t0 + (horizon_s * 1e6) as Tick;
    while h.now < end {
        for cmd in std::mem::take(&mut c) {
            match cmd {
                Command::Request { peer, key, .. } => {
                    c.extend(h.ev(Event::Sent { peer, key }));
                    if peer.0 == 0 {
                        q[0].push_back((key, h.now + ticks::ms(30)));
                    } else if peer.0 == m && !m_choked {
                        q[1].push_back((key, h.now + ticks::ms(20)));
                    }
                }
                Command::Cancel { peer, key } | Command::Retract { peer, key } => {
                    let i = if peer.0 == 0 { 0 } else { 1 };
                    q[i].retain(|x| x.0 != key);
                }
                cmd @ Command::Hash { piece, to, .. }
                    if piece.0 == 0 && m_sent && u64::from(to) == pl =>
                {
                    // M leaves before the verdict, then connects again.
                    m_sent = false;
                    spoiled += 1;
                    c.extend(h.ev(Event::PeerLeft(PeerSlot(m))));
                    q[1].clear();
                    c.extend(h.hash_all(&[cmd], false));
                    m += 1;
                    m_choked = true;
                    c.extend(h.join_from(m, None, true, M_HOST));
                    h.sample(m, m_rate, ticks::ms(20));
                }
                cmd @ Command::Hash { .. } => c.extend(h.hash_all(&[cmd], true)),
                _ => {}
            }
        }
        if !c.is_empty() {
            continue;
        }
        let t = h.now + ticks::ms(10);
        h.at(t);
        let pc = &h.s.pieces[0];
        let frac = pc.nrecv as f64 / pc.nblocks as f64;
        if m_choked && h.s.parole_owner(0) == Some(PeerSlot(0)) && frac >= 0.5 {
            m_choked = false;
            h.sample(m, m_rate, ticks::ms(20));
            c.extend(h.unchoke(m));
        }
        for (i, rate) in [(0usize, s_rate), (1, m_rate)] {
            let slot = if i == 0 { 0 } else { m };
            while let Some(&(key, start)) = q[i].front() {
                let done = start.max(busy[i]) + (16384.0 / rate * 1e6) as Tick;
                if done > h.now {
                    break;
                }
                q[i].pop_front();
                busy[i] = done;
                if i == 1 && key.piece.0 == 0 {
                    m_sent = true;
                }
                let generation = asked_gen(&h, slot, key);
                c.extend(h.ev(Event::BlockDone {
                    peer: PeerSlot(slot),
                    key,
                    generation,
                    dup: false,
                }));
            }
            if q[i].is_empty() {
                busy[i] = busy[i].max(h.now);
            }
        }
        c.extend(h.tick());
        if h.s.is_verified(PieceIdx(0)) {
            return (Some((h.now - t0) as f64 / 1e6), spoiled);
        }
    }
    (None, spoiled)
}

/// A taker that spoils its generation and leaves before the verdict lost the
/// piece all the same, by the origin in its ownership record
/// (`parole::Owner::origin`), kept after its slot is freed: reconnecting
/// each time buys it no fresh takeovers, and the piece verifies.
#[test]
fn parole_a_taker_that_spoils_and_leaves_before_the_verdict_lost_the_piece() {
    let (t, spoiled) = departing_spoiler(1200.0);
    assert!(
        t.is_some() && spoiled <= crate::piece::TAKEOVER_LOSSES as u32,
        "verified after {t:?} s, {spoiled} generations spoiled"
    );
}

/// Two attacker connections from one host (inbound, so its origin is its
/// IP) relay takeovers of a parole piece that slow honest S (100 KB/s) owns:
/// whichever owns serves at `m_rate`, the other shows 8 MB/s and takes the
/// piece over; the one taken over disconnects and connects again into the
/// slot it left (the engine hands out the lowest free slot), `delay_s` later.
/// No owner ever stops, so no turn ends (review of PR #14, round 2: the bar
/// applied to newcomers only, the reused slot inherited nothing, and the
/// piece restarted forever; 11c9c76 verified in 29-111 s). With
/// `fresh_addr`, every connection comes from a new address in one IPv6 /64,
/// so no two share an origin (round 2 of PR #17's review: only the slot
/// bounds that). With `fresh`, it reconnects into a fresh slot instead (its
/// old one taken), so only its origin bounds it. Returns (seconds to verify,
/// restarts, connections).
fn relay(
    mib: u64,
    m_rate: f64,
    delay_s: f64,
    fresh: bool,
    fresh_addr: bool,
    horizon_s: f64,
) -> (Option<f64>, u32, u32) {
    let at = 0.5;
    let origin = |i: u32| {
        if fresh_addr {
            let v6 = std::net::Ipv6Addr::new(0x2001, 0xdb8, 1, 2, 0, 0, 0, i as u16 + 1);
            SocketAddr::new(v6.into(), 0)
        } else {
            SocketAddr::from(([203, 0, 113, 9], 0))
        }
    };
    let pl = mib * MIB;
    let mut h = H::new(pl as u32, 8 * pl, 256 * MIB, SchedConfig::default());
    let s_rate = 100e3;
    const N: usize = 64;
    h.join(0, None, true);
    h.sample(0, s_rate, ticks::ms(30));
    let mut a = [1u32, 2u32];
    for &s in &a {
        h.join_from(s, None, true, origin(s));
        h.sample(s, 8e6, ticks::ms(20));
    }
    h.s.pieces[0].mixed_fails = 2;
    let t0 = h.now;
    let mut c = h.unchoke(0);
    c.extend(h.open(1, 0, Some(400_000)));
    let mut q: Vec<VecDeque<(BlockKey, Tick)>> = vec![VecDeque::new(); N];
    let mut busy: [Tick; N] = [0; N];
    let mut unchoked = [false; N];
    unchoked[0] = true;
    let mut ready: [Tick; N] = [0; N];
    let (mut restarts, mut conns) = (0u32, 2u32);
    let mut demoted: Option<u32> = None;
    let mut started = false;
    let mut next = 3u32;
    let end = t0 + (horizon_s * 1e6) as Tick;
    while h.now < end {
        for cmd in std::mem::take(&mut c) {
            match cmd {
                Command::Request { peer, key, .. } => {
                    c.extend(h.ev(Event::Sent { peer, key }));
                    q[peer.0 as usize].push_back((key, h.now + ticks::ms(20)));
                }
                Command::Cancel { peer, key } | Command::Retract { peer, key } => {
                    q[peer.0 as usize].retain(|x| x.0 != key);
                }
                Command::Reset { piece, .. } if piece.0 == 0 => restarts += 1,
                cmd @ Command::Hash { .. } => c.extend(h.hash_all(&[cmd], true)),
                _ => {}
            }
        }
        if !c.is_empty() {
            continue;
        }
        let t = h.now + ticks::ms(10);
        h.at(t);
        let pc = &h.s.pieces[0];
        let frac = pc.nrecv as f64 / pc.nblocks as f64;
        let owner = h.s.parole_owner(0);
        if !started && owner == Some(PeerSlot(0)) && frac >= at {
            started = true;
            unchoked[a[0] as usize] = true;
            h.sample(a[0], 8e6, ticks::ms(20));
            c.extend(h.unchoke(a[0]));
        }
        if let Some(o) = owner
            && o.0 != 0
            && demoted != Some(o.0)
        {
            let prev = demoted;
            demoted = Some(o.0);
            h.sample(o.0, m_rate, ticks::ms(20));
            let oi = if a[0] == o.0 { 1 } else { 0 };
            let other = a[oi];
            if prev == Some(other) && (conns as usize) < N - 8 {
                c.extend(h.ev(Event::PeerLeft(PeerSlot(other))));
                q[other as usize].clear();
                unchoked[other as usize] = false;
                let t = h.now + ticks::ms(10);
                h.at(t);
                let ns = if fresh {
                    let x = next;
                    next += 1;
                    x
                } else {
                    other
                };
                a[oi] = ns;
                conns += 1;
                c.extend(h.join_from(ns, None, true, origin(conns)));
                ready[ns as usize] = h.now + (delay_s * 1e6) as Tick;
            } else {
                ready[other as usize] = h.now;
            }
        }
        for &o in &a {
            let o = o as usize;
            if !unchoked[o] && ready[o] != 0 && h.now >= ready[o] && started {
                unchoked[o] = true;
                h.sample(o as u32, 8e6, ticks::ms(20));
                c.extend(h.unchoke(o as u32));
            }
        }
        let mut live: Vec<usize> = vec![0, a[0] as usize, a[1] as usize];
        live.dedup();
        for s in live {
            if !unchoked[s] {
                continue;
            }
            let rate = if s == 0 { s_rate } else { m_rate };
            while let Some(&(key, start)) = q[s].front() {
                let done = start.max(busy[s]) + (16384.0 / rate * 1e6) as Tick;
                if done > h.now {
                    break;
                }
                q[s].pop_front();
                busy[s] = done;
                let generation = asked_gen(&h, s as u32, key);
                c.extend(h.ev(Event::BlockDone {
                    peer: PeerSlot(s as u32),
                    key,
                    generation,
                    dup: false,
                }));
            }
            if q[s].is_empty() {
                busy[s] = busy[s].max(h.now);
            }
        }
        c.extend(h.tick());
        if h.s.is_verified(PieceIdx(0)) {
            return (Some((h.now - t0) as f64 / 1e6), restarts, conns);
        }
    }
    (None, restarts, conns)
}

/// A relay of takeovers between connections that reconnect into their own
/// slots is bounded by the slots (`Piece::outpaced`, which a peer in the slot
/// inherits, as on 11c9c76), from one host or from a new address each time.
/// Into fresh slots from one host, it is bounded by its origin, which bars
/// every taker, newcomer or not: no turn ever ends.
#[test]
fn parole_a_relay_of_takeovers_that_reconnects_into_its_slots_is_bounded() {
    for (fresh, fresh_addr) in [(false, false), (false, true), (true, false)] {
        for (mib, delay) in [(4u64, 2.0), (16, 5.0)] {
            let (t, r, conns) = relay(mib, 1e6, delay, fresh, fresh_addr, 600.0);
            assert!(
                t.is_some() && r <= 2 * u32::from(crate::piece::TAKEOVER_LOSSES) + 2,
                "{mib} MiB, reconnect after {delay} s, fresh slot {fresh}, new \
                 address {fresh_addr}: verified after {t:?} s, {r} restarts, \
                 {conns} connections"
            );
        }
    }
}

/// A taker that is choked or taken over and stays connected loses the piece
/// by its slot alone (`Piece::outpaced`), so its rechokes bar no other peer
/// behind its IP (review of PR #14, round 2: a NAT neighbour was barred).
/// Once it disconnects, its losses go to its origin too; its slot keeps them.
#[test]
fn parole_a_taker_that_stays_loses_by_its_slot_until_it_leaves() {
    let mut h = H::new(256 * KIB as u32, 8 * MIB, 64 * MIB, no_dup());
    h.join(0, None, true);
    h.join_from(1, None, true, M_HOST);
    for s in 0..2 {
        h.sample(s, 2e6, ticks::ms(30));
    }
    h.s.pieces[0].mixed_fails = 2;
    h.s.pieces[0].heir = Some(PeerSlot(1));
    h.unchoke(0);
    h.unchoke(1);
    h.open(1, 0, None);
    assert_eq!(h.s.parole_owner(0), Some(PeerSlot(1)), "the heir owns");
    h.ev(Event::Choked(PeerSlot(1)));
    h.tick();
    assert_eq!(lost(&h, 0), 0, "a choke counted against the host");
    assert_eq!(h.s.pieces[0].outpaced.as_slice(), &[(PeerSlot(1), 1)]);
    h.ev(Event::PeerLeft(PeerSlot(1)));
    assert_eq!(lost_by(&h, 0, M_HOST), 1, "its loss went to the host");
    assert_eq!(h.s.pieces[0].outpaced.as_slice(), &[(PeerSlot(1), 1)]);
}

/// The head rescue leaves parole pieces to parole: a slow owner's unsent or
/// on-wire blocks are neither moved nor raced (parole's own takeover may still
/// hand the generation on), and nothing more counts against the owner: the run
/// is command for command, counter for counter the run without the rescue.
#[test]
fn parole_rescue_does_not_touch_parole_pieces() {
    let run = |on_wire: bool, rescue: u32| {
        let cfg = SchedConfig {
            head_rescue_pieces: rescue,
            ..SchedConfig::default()
        };
        let mut h = H::new(256 * KIB as u32, 512 * MIB, 64 * MIB, cfg);
        for s in 0..3 {
            h.join(s, None, true);
        }
        h.sample(0, 5e6, ticks::ms(30));
        h.sample(1, 5e6, ticks::ms(30));
        h.sample(2, 0.2e6, ticks::ms(30));
        // The head pieces failed with mixed holders: one peer each from now on.
        for pc in &mut h.s.pieces[..8] {
            pc.mixed_fails = 2;
        }
        h.unchoke(2);
        let mut cmds = h.open(1, 0, None);
        let head: Vec<BlockKey> = super::requests_to(&cmds, 2)
            .into_iter()
            .filter(|k| k.piece.0 == 0)
            .collect();
        assert!(!head.is_empty());
        assert_eq!(h.s.parole_owner(0), Some(PeerSlot(2)));
        if on_wire {
            for &key in &head {
                cmds.extend(h.ev(Event::Sent {
                    peer: PeerSlot(2),
                    key,
                }));
            }
        }
        cmds.extend(h.unchoke(0));
        cmds.extend(h.unchoke(1));
        cmds.extend(h.ev(Event::ReaderWaiting {
            id: seedpipe_types::ReaderId(1),
            piece: PieceIdx(0),
        }));
        for k in 1..6 {
            h.at(h.now + ticks::ms(100 * k));
            h.s.eta_refresh_at = 0;
            cmds.extend(h.tick());
        }
        let st = h.s.stats().clone();
        assert_eq!((st.rescue_retracts, st.rescue_dups), (0, 0));
        let slow = h.s.peers[2].as_ref().unwrap();
        (cmds, st, slow.timeouts_no_data, slow.strikes_sole)
    };
    for on_wire in [false, true] {
        assert_eq!(run(on_wire, 2), run(on_wire, 0), "on the wire: {on_wire}");
    }
}

/// A slow parole owner is never slow-replaceable: dropping it would throw its
/// generation away (and its turn). The same peer without parole is.
#[test]
fn parole_owner_not_slow_replaceable() {
    let slow = |parole: bool| {
        let cfg = SchedConfig {
            turnover_min_peers: 4,
            ..SchedConfig::default()
        };
        let mut h = H::new(256 * KIB as u32, 512 * MIB, 64 * MIB, cfg);
        for s in 0..4 {
            h.join(s, None, true);
        }
        h.at(h.now + ticks::secs(20));
        h.sample(0, 5e6, ticks::ms(30));
        h.sample(1, 5e6, ticks::ms(30));
        h.sample(3, 5e6, ticks::ms(30));
        h.sample(2, 0.2e6, ticks::ms(30));
        if parole {
            for pc in &mut h.s.pieces[..8] {
                pc.mixed_fails = 2;
            }
        }
        h.unchoke(2);
        h.open(1, 0, None);
        assert_eq!(h.s.parole_owner(0).is_some(), parole);
        h.unchoke(0);
        h.unchoke(1);
        h.unchoke(3);
        h.ev(Event::ReaderWaiting {
            id: seedpipe_types::ReaderId(1),
            piece: PieceIdx(0),
        });
        for (s, rate) in [(0, 5e6), (1, 5e6), (3, 5e6), (2, 0.2e6)] {
            h.s.peers[s].as_mut().unwrap().force_sat(rate, 5);
        }
        let now = h.now;
        (h.s.slow_set(now).to_vec(), h.s.replaceable(now))
    };
    assert_eq!(slow(false), (vec![2], 1));
    assert_eq!(slow(true), (vec![], 0));
}

/// Reader 1 opens near the end of piece 10, so nearly all of that is due at
/// once. Reader 2 opens later but waits first, for piece 2, whose last `fails`
/// generations failed. The peer allowed to send piece 2 is asked for nothing
/// else until all of it was asked for: reader 2 has waited longest, and it can
/// use none of the piece before it is whole.
#[test]
fn the_longest_waiting_reader_gets_its_whole_piece_before_nearer_blocks() {
    for fails in [0, 2] {
        let mut h = H::new(4 * MIB as u32, 64 * MIB, 64 * MIB, no_dup());
        for (s, rate) in [(0, 8e6), (1, 4e6)] {
            h.join(s, None, true);
            h.sample(s, rate, ticks::ms(20));
            h.unchoke(s);
        }
        h.s.pieces[2].mixed_fails = fails;
        let wait = |h: &mut H, id, piece| {
            h.ev(Event::ReaderWaiting {
                id: ReaderId(id),
                piece: PieceIdx(piece),
            })
        };
        let mut c = h.open(1, 44 * MIB - 1, None);
        c.extend(h.open(2, 8 * MIB, None));
        c.extend(wait(&mut h, 2, 2));
        h.at(T0 + ticks::ms(1));
        c.extend(wait(&mut h, 1, 10));
        let mut q: VecDeque<BlockKey> = requests_to(&c, 0).into();
        let open = |h: &H| {
            let pc = &h.s.pieces[2];
            pc.nblocks - pc.nrecv - pc.nreq
        };
        while open(&h) > 0 {
            let k = q.pop_front().expect("peer 0 is kept busy");
            let asked = requests_to(&h.deliver(0, k), 0);
            let left = open(&h);
            assert!(
                left == 0 || asked.iter().all(|k| k.piece.0 == 2),
                "asked peer 0 for {asked:?} with {left} blocks of piece 2 open"
            );
            q.extend(asked);
        }
        assert_eq!(h.s.parole_owner(2), (fails == 2).then_some(PeerSlot(0)));
    }
}
