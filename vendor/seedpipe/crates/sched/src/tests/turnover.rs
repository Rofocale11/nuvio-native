//! Turnover toward fast seeders: which peers are slow under demand
//! (`Scheduler::slow_set`), how they count as replaceable and how their drops
//! are paced and ranked (docs/DESIGN.md §8).

use seedpipe_types::{PeerSlot, PieceIdx, ReaderId, ticks};

use super::{H, KIB, MIB, T0};
use crate::{Command, DropReason, Event, SchedConfig};

/// A peer of a test swarm: its rate (bytes/s) and the pieces it holds (`None`:
/// every piece).
type Spec<'a> = (f64, Option<&'a [u32]>);

/// 256 KiB pieces, 512 MiB. The peers join at T0 and, 20 s later (past
/// probation), are sampled at their rates and unchoked.
fn swarm(cfg: SchedConfig, peers: &[Spec]) -> H {
    let mut h = H::new(256 * KIB as u32, 512 * MIB, 64 * MIB, cfg);
    for (s, &(_, has)) in peers.iter().enumerate() {
        h.join(s as u32, has, true);
    }
    h.at(T0 + ticks::secs(20));
    for (s, &(rate, _)) in peers.iter().enumerate() {
        h.sample(s as u32, rate, ticks::ms(30));
        h.unchoke(s as u32);
    }
    h
}

/// Every peer of `peers` still connected kept at depth for 5 s at its rate.
fn saturate(h: &mut H, peers: &[Spec]) {
    for (s, &(rate, _)) in peers.iter().enumerate() {
        if h.s.peers[s].is_some() {
            h.sample(s as u32, rate, ticks::ms(30));
            h.s.peers[s].as_mut().unwrap().force_sat(rate, 5);
        }
    }
}

/// Reader 1 opens at the start of the file and waits for its first piece:
/// throughput-bound.
fn starving_reader(h: &mut H) {
    h.open(1, 0, None);
    h.ev(Event::ReaderWaiting {
        id: ReaderId(1),
        piece: PieceIdx(0),
    });
}

fn slow_set(h: &H) -> Vec<usize> {
    h.s.slow_set(h.now).to_vec()
}

fn all(rate: f64) -> Spec<'static> {
    (rate, None)
}

#[test]
fn slow_peer_is_replaceable_only_while_throughput_bound() {
    let mut peers = vec![all(5e6); 4];
    peers.extend([all(0.25e6); 6]);
    let mut h = swarm(SchedConfig::default(), &peers);
    saturate(&mut h, &peers);
    assert_eq!(h.s.replaceable(h.now), 0, "no reader");
    h.open(1, 0, None);
    saturate(&mut h, &peers);
    assert_eq!(h.s.replaceable(h.now), 0, "the reader keeps up");
    h.ev(Event::ReaderWaiting {
        id: ReaderId(1),
        piece: PieceIdx(0),
    });
    saturate(&mut h, &peers);
    // Six are slow (thr = 0.25 x 5 MB/s); at most a quarter of 10 count.
    let slow = slow_set(&h);
    assert_eq!(slow.len(), 3);
    assert!(slow.iter().all(|&s| s >= 4), "{slow:?}");
    assert_eq!(h.s.replaceable(h.now), 3);
    // With fewer replacement dials, fewer count.
    h.s.cfg.turnover_dials = 2;
    assert_eq!(h.s.replaceable(h.now), 2);
    h.s.cfg.turnover_dials = 4;
    // A paused player needs no throughput.
    h.ev(Event::ReaderPaused(ReaderId(1)));
    assert_eq!(h.s.replaceable(h.now), 0, "paused reader");
    // Turnover off: frac and floor at 0.
    let off = SchedConfig {
        turnover_slow_frac: 0.0,
        turnover_slow_floor: 0,
        ..SchedConfig::default()
    };
    let mut h = swarm(off, &peers);
    starving_reader(&mut h);
    saturate(&mut h, &peers);
    assert_eq!(h.s.replaceable(h.now), 0, "turnover off");
}

#[test]
fn unfed_peer_is_judged_by_its_shown_rate() {
    let cfg = SchedConfig {
        turnover_max_share: 1.0,
        ..SchedConfig::default()
    };
    let mut peers = vec![all(5e6); 8];
    peers.extend([all(0.25e6), all(0.01e6)]);
    let unfed = |h: &mut H, s: usize| {
        let p = h.s.peers[s].as_mut().unwrap();
        p.force_sat(0.0, 0);
        assert_eq!(p.sat_rate(&h.s.cfg), None);
    };
    let mut h = swarm(cfg.clone(), &peers);
    starving_reader(&mut h);
    saturate(&mut h, &peers);
    // Peer 9 was never kept at depth (the slow rule passes it over), so it
    // shows no saturated rate: the best rate it has shown decides.
    unfed(&mut h, 9);
    assert_eq!(slow_set(&h), [9, 8]);
    // One that has shown a good rate and then ran out of work is not slow.
    h.sample(9, 5e6, ticks::ms(30));
    unfed(&mut h, 9);
    assert_eq!(slow_set(&h), [8]);
    // A newcomer in probation is not judged, fed or not.
    h.join(10, None, true);
    h.sample(10, 0.01e6, ticks::ms(30));
    h.unchoke(10);
    h.join(11, None, true);
    h.sample(11, 0.01e6, ticks::ms(30));
    h.unchoke(11);
    h.s.peers[10].as_mut().unwrap().force_sat(0.01e6, 5);
    assert_eq!(slow_set(&h), [8]);
    // Nor is a peer that has delivered nothing yet (unsampled): the fill
    // never holds one back.
    h.join(12, None, true);
    h.unchoke(12);
    h.at(h.now + h.s.cfg.turnover_probation);
    saturate(&mut h, &peers);
    h.sample(9, 5e6, ticks::ms(30));
    unfed(&mut h, 9);
    h.sample(10, 0.01e6, ticks::ms(30));
    h.s.peers[10].as_mut().unwrap().force_sat(0.01e6, 5);
    h.sample(11, 0.01e6, ticks::ms(30));
    unfed(&mut h, 11);
    assert!(!h.s.peers[12].as_ref().unwrap().sampled());
    assert_eq!(slow_set(&h), [10, 11, 8]);
    // Legacy (the idle pace not below the normal one): only a saturated rate
    // is judged.
    h.s.cfg.turnover_idle_every = h.s.cfg.turnover_every;
    assert_eq!(slow_set(&h), [10, 8]);
}

/// A reader that has enough verified ahead of it needs no better peers, even
/// while it reads as fast as the download allows.
#[test]
fn nobody_is_slow_for_a_reader_well_ahead() {
    let mut peers = vec![all(5e6); 4];
    peers.extend([all(0.25e6); 6]);
    let mut h = swarm(SchedConfig::default(), &peers);
    starving_reader(&mut h);
    saturate(&mut h, &peers);
    assert_eq!(slow_set(&h).len(), 3);
    let r = &h.s.readers[0];
    let want =
        ((h.s.cfg.turnover_ahead_secs * r.deadline_rate(&h.s.cfg)) as u64).min(r.readahead / 2);
    let pieces = want.div_ceil(256 * KIB) as usize;
    assert!(pieces >= 2, "{pieces}");
    for p in 0..pieces - 1 {
        h.s.pver.set(p, true);
    }
    assert_eq!(slow_set(&h).len(), 3, "one piece short");
    h.s.pver.set(pieces - 1, true);
    assert!(slow_set(&h).is_empty());
    assert_eq!(h.s.replaceable(h.now), 0);
    // A hole right ahead of the reader: it is not ahead at all.
    h.s.pver.set(0, false);
    assert_eq!(slow_set(&h).len(), 3);
    h.s.pver.set(0, true);
    // Off: any throughput-bound reader counts.
    h.s.cfg.turnover_ahead_secs = 0.0;
    assert_eq!(slow_set(&h).len(), 3);
}

/// A slow peer with no request live goes at the idle pace; one that carries
/// requests waits for the normal one.
#[test]
fn idle_slow_peers_go_at_the_idle_pace() {
    // Peers 6 and 7 hold only two pieces far past the reader's window: wanted,
    // but nothing is asked of them yet.
    let far = [1500u32, 1501];
    let mut peers = vec![all(5e6); 6];
    peers.extend([(0.05e6, Some(far.as_slice())); 2]);
    peers.push(all(0.25e6));
    let cfg = SchedConfig {
        turnover_min_peers: 4,
        turnover_max_share: 1.0,
        ..SchedConfig::default()
    };
    let mut h = swarm(cfg, &peers);
    starving_reader(&mut h);
    saturate(&mut h, &peers);
    for p in &h.s.peers[6..8] {
        assert_eq!(p.as_ref().unwrap().live, 0);
    }
    assert!(h.s.peers[8].as_ref().unwrap().live > 0);
    assert_eq!(slow_set(&h), [6, 7, 8]);
    let drop = |h: &mut H| {
        let mut out = Vec::new();
        let now = h.now;
        h.s.drop_worst_peers(4, true, now, &mut out);
        h.tick();
        out.iter()
            .filter_map(|c| match c {
                Command::Disconnect { peer, why } => Some((peer.0, *why)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let (every, idle) = (h.s.cfg.turnover_every, h.s.cfg.turnover_idle_every);
    assert!(idle < every);
    assert_eq!(drop(&mut h), [(6, DropReason::Slow)]);
    h.at(h.now + idle - ticks::ms(1));
    saturate(&mut h, &peers);
    assert!(drop(&mut h).is_empty(), "paced");
    h.at(h.now + ticks::ms(1));
    saturate(&mut h, &peers);
    assert_eq!(drop(&mut h), [(7, DropReason::Slow)]);
    // Peer 8 carries requests: the normal pace (doubled once, as the last
    // drop brought no new fast peer).
    assert_eq!(h.s.slow_backoff(h.now), 1);
    h.at(h.now + 2 * every - ticks::ms(1));
    saturate(&mut h, &peers);
    assert_eq!(slow_set(&h), [8]);
    assert!(drop(&mut h).is_empty(), "paced");
    h.at(h.now + ticks::ms(1));
    saturate(&mut h, &peers);
    assert_eq!(drop(&mut h), [(8, DropReason::Slow)]);
    assert_eq!(h.s.stats().slow_drops, 3);
}

#[test]
fn uniformly_moderate_swarm_is_not_churned() {
    let peers = [all(1e6); 10];
    let mut h = swarm(SchedConfig::default(), &peers);
    starving_reader(&mut h);
    saturate(&mut h, &peers);
    assert!(slow_set(&h).is_empty());
    assert_eq!(h.s.replaceable(h.now), 0);
    // Below the absolute floor, but all alike (our link or download limit is
    // the bottleneck): nobody is slow.
    let peers = [all(0.1e6); 10];
    let mut h = swarm(SchedConfig::default(), &peers);
    starving_reader(&mut h);
    saturate(&mut h, &peers);
    assert!(slow_set(&h).is_empty());
    // Below the floor and half as fast as the best: slow, a quarter at a time.
    let mut peers = vec![all(0.2e6); 4];
    peers.extend([all(0.08e6); 6]);
    let mut h = swarm(SchedConfig::default(), &peers);
    starving_reader(&mut h);
    saturate(&mut h, &peers);
    let slow = slow_set(&h);
    assert_eq!(slow.len(), 3);
    assert!(slow.iter().all(|&s| s >= 4), "{slow:?}");
    // The engine's download limit binds: replacing peers cannot help.
    h.s.set_link_bound(true);
    assert!(slow_set(&h).is_empty());
    assert_eq!(h.s.replaceable(h.now), 0);
    // Too few sampled peers to judge anyone.
    let peers = [all(0.1e6); 6];
    let mut h = swarm(SchedConfig::default(), &peers);
    starving_reader(&mut h);
    saturate(&mut h, &peers);
    assert!(slow_set(&h).is_empty());
}

#[test]
fn exempt_sole_holder_of_the_next_piece() {
    let cfg = SchedConfig {
        turnover_max_share: 1.0,
        ..SchedConfig::default()
    };
    let rest: Vec<u32> = (1..2048).collect();
    // The fast peers lack piece 0, the reader's next; peer 8 alone holds it.
    let mut peers = vec![(5e6, Some(rest.as_slice())); 8];
    peers.extend([all(0.05e6), (0.05e6, Some(rest.as_slice()))]);
    let mut h = swarm(cfg, &peers);
    starving_reader(&mut h);
    saturate(&mut h, &peers);
    assert_eq!(slow_set(&h), [9], "the sole holder of piece 0 stays");
    // Once the piece is verified, nothing protects it (a seeder, it ranks
    // above the leecher).
    h.s.pver.set(0, true);
    assert_eq!(slow_set(&h), [9, 8]);
    // The sole holder of a piece far ahead in the file (past the critical and
    // urgent ranges) stays too: the reader would stall there.
    let far: Vec<u32> = (0..2048).filter(|&p| p != 1500).collect();
    let mut peers = vec![(5e6, Some(far.as_slice())); 8];
    peers.extend([all(0.05e6), (0.05e6, Some(far.as_slice()))]);
    let mut h = swarm(
        SchedConfig {
            turnover_max_share: 1.0,
            ..SchedConfig::default()
        },
        &peers,
    );
    starving_reader(&mut h);
    saturate(&mut h, &peers);
    assert!(!h.s.readers[0].ranges[1].contains(&1500));
    assert_eq!(slow_set(&h), [9], "the sole holder of piece 1500 stays");
}

#[test]
fn slow_drops_are_paced_and_seeders_rank_higher() {
    let leech: Vec<u32> = (0..2047).collect();
    let mut peers = vec![all(5e6); 6];
    // 6: a slow leecher, 7: a seeder just as slow.
    peers.extend([(0.25e6, Some(leech.as_slice())), all(0.25e6)]);
    let cfg = SchedConfig {
        turnover_min_peers: 4,
        ..SchedConfig::default()
    };
    let mut h = swarm(cfg, &peers);
    starving_reader(&mut h);
    saturate(&mut h, &peers);
    assert_eq!(slow_set(&h), [6, 7], "the seeder ranks higher");
    let drop = |h: &mut H| {
        let mut out = Vec::new();
        let now = h.now;
        let n = h.s.drop_worst_peers(4, true, now, &mut out);
        h.tick();
        let gone: Vec<(u32, DropReason)> = out
            .iter()
            .filter_map(|c| match c {
                Command::Disconnect { peer, why } => Some((peer.0, *why)),
                _ => None,
            })
            .collect();
        assert_eq!(n, gone.len());
        gone
    };
    assert_eq!(drop(&mut h), [(6, DropReason::Slow)], "one per call");
    assert_eq!(h.s.stats().slow_drops, 1);
    // Within turnover_every, only useless peers go; replaceable still counts
    // the slow one, so its replacement may be dialled meanwhile.
    h.at(h.now + h.s.cfg.turnover_every - ticks::ms(1));
    saturate(&mut h, &peers);
    assert_eq!(h.s.replaceable(h.now), 1);
    assert!(drop(&mut h).is_empty(), "paced");
    h.at(h.now + ticks::ms(1));
    saturate(&mut h, &peers);
    assert_eq!(drop(&mut h), [(7, DropReason::Slow)]);
    assert_eq!(h.s.stats().slow_drops, 2);
    assert!(h.s.peer_info(PeerSlot(7)).is_none());
}

#[test]
fn peer_quality_names_seeders_and_fast_peers() {
    let leech: Vec<u32> = (0..2047).collect();
    let mut peers = vec![all(5e6); 3];
    peers.extend([(4e6, Some(leech.as_slice())), all(0.25e6)]);
    let h = swarm(SchedConfig::default(), &peers);
    let q = |s: u32| h.s.peer_quality(PeerSlot(s), h.now).unwrap();
    assert_eq!(q(0), (true, true));
    assert_eq!(q(3), (false, true), "a fast leecher");
    assert_eq!(q(4), (true, false), "a slow seeder");
    assert_eq!(h.s.peer_quality(PeerSlot(9), h.now), None);
}

/// Once enough peers are fast, drops that find no new fast peer space out
/// (doubling up to 32x); a new fast peer brings the normal pace back. Without
/// fast peers, turnover settles after exploring `EXPLORE_DROPS` peers.
#[test]
fn slow_drops_settle_once_the_fast_set_stops_growing() {
    let mut peers = vec![all(5e6); 4];
    peers.extend([all(0.25e6); 12]);
    let step = ticks::ms(50);
    let cfg = SchedConfig {
        turnover_max_share: 1.0,
        turnover_every: 4 * step,
        // Nothing ever arrives here: no peer may turn snubbed.
        snub_after: ticks::secs(3600),
        snub_timeouts: u32::MAX,
        ..SchedConfig::default()
    };
    let mut h = swarm(cfg, &peers);
    starving_reader(&mut h);
    // Steps after the start at which each slow drop went.
    let mut drops = Vec::new();
    for i in 0..400 {
        h.at(h.now + step);
        saturate(&mut h, &peers);
        if drops.len() == 6 && h.s.peer_info(PeerSlot(16)).is_none() {
            // A fifth fast peer joins (past probation, it is judged at once).
            h.join(16, None, true);
            h.unchoke(16);
            peers.push(all(5e6));
        }
        let mut out = Vec::new();
        let now = h.now;
        h.s.drop_worst_peers(1, true, now, &mut out);
        if out.iter().any(|c| {
            matches!(
                c,
                Command::Disconnect {
                    why: DropReason::Slow,
                    ..
                }
            )
        }) {
            drops.push(i);
        }
        h.tick();
    }
    let gaps: Vec<u64> = drops.windows(2).map(|w| (w[1] - w[0]) / 4).collect();
    // Settled from the second drop on: the gap doubles. The newcomer resets
    // it, and it doubles again.
    assert_eq!(
        gaps.get(..8),
        Some(&[1, 2, 4, 8, 16, 1, 1, 2][..]),
        "{drops:?}"
    );
}
