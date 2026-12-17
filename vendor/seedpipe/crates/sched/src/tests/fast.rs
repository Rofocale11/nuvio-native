//! The fast-seeder fill: the bandwidth-relative slow rule, its peak-hold
//! deadlines, and the head rescue (docs/DESIGN.md §8).

use seedpipe_types::{BLOCK_LEN, BlockKey, PeerSlot, PieceIdx, ReaderId, Tick, ticks};

use super::{H, KIB, MIB, requests, requests_to};
use crate::{Command, Event, SchedConfig};

const PL: u64 = 256 * KIB;

/// The fast-seeder behaviours and the bulk readahead share off: the 0.7.0 rule.
fn legacy() -> SchedConfig {
    let d = SchedConfig::default();
    SchedConfig {
        slow_ratio: f64::INFINITY,
        head_rescue_pieces: 0,
        bulk_readahead_share: d.readahead_share,
        ..d
    }
}

/// The slow rule at whole-piece cost (`slow_share_bytes` 0).
fn whole_piece() -> SchedConfig {
    SchedConfig {
        slow_share_bytes: 0,
        ..SchedConfig::default()
    }
}

/// 256 KiB pieces; peers `0..rates.len()` hold everything, sampled at `rates`
/// (bytes/s) and 30 ms, unchoked, with fresh snapshots.
fn swarm(cfg: SchedConfig, rates: &[f64]) -> H {
    let mut h = H::new(PL as u32, 512 * MIB, 64 * MIB, cfg);
    for (s, &r) in rates.iter().enumerate() {
        h.join(s as u32, None, true);
        h.sample(s as u32, r, ticks::ms(30));
        h.unchoke(s as u32);
    }
    h.tick();
    h
}

/// The 0.7.0 slow rule, as it was: skip `s` if it misses `dl` while another
/// holder meets it, or another is 4x sooner and a second sooner.
fn rule_0_7(h: &H, s: usize, p: usize, dl: f64, whole: bool) -> bool {
    let me = h.s.peers[s].as_ref().unwrap();
    let Some(mine) = h.s.slow_eta(me, p, whole) else {
        return false;
    };
    mine > dl
        && h.s.peers.iter().enumerate().any(|(i, q)| {
            q.as_ref().is_some_and(|q| {
                i != s
                    && !q.choked
                    && !q.snubbed
                    && q.holds(p)
                    && h.s
                        .slow_eta(q, p, whole)
                        .is_some_and(|e| e <= dl || (e * 4.0 <= mine && mine - e >= 1.0))
            })
        })
}

/// Advance to `t` with fresh snapshots and a pass of the head rescue.
fn tick_at(h: &mut H, t: Tick) -> Vec<Command> {
    h.at(t);
    h.s.eta_refresh_at = 0;
    h.tick()
}

#[test]
fn rel_slow_peer_kept_off_head_piece_when_2x_faster_holder_exists() {
    let h = swarm(SchedConfig::default(), &[5e6, 5e6, 0.4e6]);
    assert!(h.s.rel_slow(h.s.peers[2].as_ref().unwrap()));
    // The whole piece takes the slow peer ~0.7 s: in time for 1 s, but without
    // the 2x slack; the fast peers take ~0.1 s.
    assert!(
        !rule_0_7(&h, 2, 40, 1.0, true),
        "0.7.0 let it take the piece"
    );
    assert!(h.s.slow_skip(2, 40, 1.0, true));
    // The fast peers are never held back.
    assert!(!h.s.slow_skip(0, 40, 1.0, true));
    assert!(!h.s.slow_skip(0, 40, 0.05, true));
}

#[test]
fn rel_slow_peer_gets_far_readahead_with_2x_slack() {
    let mut h = swarm(SchedConfig::default(), &[5e6, 5e6, 0.4e6]);
    // With 2x slack (1.4 s due for ~0.7 s of work) the piece is the slow peer's.
    assert!(!h.s.slow_skip(2, 40, 1.6, true));
    // In a real fill it gets readahead, all of it due with the slack to spare.
    let cmds = h.open(1, 0, None);
    let mine = requests_to(&cmds, 2);
    assert!(!mine.is_empty(), "the slow peer got no readahead at all");
    let me = h.s.peers[2].as_ref().unwrap();
    let r = &h.s.readers[0];
    for k in mine {
        let p = k.piece.usize();
        let dl = r.slow_dl_secs(p as u64 * PL, &h.s.cfg);
        let eta = h.s.slow_eta(me, p, true).unwrap();
        assert!(
            dl >= 2.0 * eta,
            "slow peer got piece {p} due in {dl:.2} s for {eta:.2} s of work"
        );
    }
}

/// A peer with no rate yet (`unproven_ratio`): past its probe it is judged
/// as a slow peer giving `top_rate` / 8, so it leaves a piece due soon to the
/// fast peers and takes one due late. No rule while no peer has shown a rate,
/// or with the switch off.
#[test]
fn a_peer_with_no_rate_yet_is_kept_off_pieces_due_soon() {
    let mut h = swarm(SchedConfig::default(), &[5e6, 5e6]);
    h.join(2, None, true);
    h.unchoke(2);
    let t = h.now + ticks::ms(200);
    tick_at(&mut h, t);
    assert!(h.s.peers[2].as_ref().unwrap().eta_snap.is_none());
    assert_eq!(h.s.unproven_rate(), Some(h.s.top_rate / 8.0));
    assert!(h.s.top_rate > 4e6);
    // Its probe is never held back.
    assert!(!h.s.slow_skip(2, 40, 0.5, true));
    assert!(!h.s.slow_skip(2, 40, 0.0, false));
    // Holding the probe, it is a slow peer: a 256 KiB piece is 0.42 s of its
    // assumed rate, the fast peers have room and take 0.1 s.
    let probe = h.s.cfg.unknown_peer_critical;
    let me = h.s.peers[2].as_mut().unwrap();
    (me.live, me.live_bytes) = (probe, probe as u64 * BLOCK_LEN as u64);
    assert!(h.s.slow_skip(2, 40, 0.5, true));
    assert!(h.s.slow_skip(2, 40, 0.0, false));
    assert!(!h.s.slow_skip(2, 40, 60.0, true), "a piece due late is its");
    // What it already holds counts ahead of the piece.
    h.s.peers[2].as_mut().unwrap().live_bytes = 4 * MIB;
    assert!(h.s.slow_skip(2, 40, 10.0, true));
    h.s.peers[2].as_mut().unwrap().live_bytes = probe as u64 * BLOCK_LEN as u64;
    // The sampled peers are judged as before.
    assert!(!h.s.slow_skip(0, 40, 0.05, true));
    h.s.cfg.unproven_ratio = 0.0;
    assert!(!h.s.slow_skip(2, 40, 0.5, true), "off: never held back");

    // A cold start: nobody has shown a rate, so nobody is held back.
    let mut h = H::new(PL as u32, 512 * MIB, 64 * MIB, SchedConfig::default());
    for s in 0..3 {
        h.join(s, None, true);
        h.unchoke(s);
    }
    h.tick();
    assert_eq!(h.s.unproven_rate(), None);
    h.s.peers[1].as_mut().unwrap().live = 8;
    assert!(!h.s.slow_skip(1, 0, 0.0, false));
    assert!(!h.s.slow_skip(1, 3, 0.1, true));
}

#[test]
fn equal_rate_peers_never_skip_each_other() {
    let h = swarm(SchedConfig::default(), &[1e6; 10]);
    for s in 0..10 {
        assert!(!h.s.rel_slow(h.s.peers[s].as_ref().unwrap()));
        for dl in [0.001, 0.05, 0.3, 1.0, 10.0] {
            for whole in [false, true] {
                assert!(
                    !h.s.slow_skip(s, 7, dl, whole),
                    "peer {s} skipped at {dl} s"
                );
            }
        }
    }
    // A uniformly slow swarm is used just the same.
    let h = swarm(SchedConfig::default(), &[0.1e6; 6]);
    assert!(!h.s.slow_skip(3, 7, 0.5, true));
}

/// The class fill charges a peer with at most `slow_share_bytes` of a large
/// piece (or its depth, if more), not the whole piece: at 4 MiB pieces a
/// 0.4 MB/s peer would need 10 s for a piece alone, and was kept out of a
/// fast stream's whole readahead though it never fetches a piece alone.
/// Pieces up to that size are charged whole, as before.
#[test]
fn slow_rule_charges_a_share_of_a_large_piece() {
    let build = |pl: u64, cfg: SchedConfig| {
        let mut h = H::new(pl as u32, 64 * pl, 256 * MIB, cfg);
        for (s, r) in [5e6, 5e6, 0.4e6].into_iter().enumerate() {
            h.join(s as u32, None, true);
            h.sample(s as u32, r, ticks::ms(30));
            h.unchoke(s as u32);
        }
        h.tick();
        h
    };
    let h = build(4 * MIB, SchedConfig::default());
    let me = h.s.peers[2].as_ref().unwrap();
    assert!(h.s.rel_slow(me));
    assert!((1..64).contains(&me.snap_depth), "{}", me.snap_depth);
    let whole = h.s.slow_eta(me, 20, true).unwrap();
    assert!(whole > 10.0, "{whole}");
    // 1 MiB takes it ~2.7 s: with the 2x slack a piece due in 6 s is its to
    // share, one due in 4 s is not.
    assert!(!h.s.slow_skip(2, 20, 6.0, true));
    assert!(h.s.slow_skip(2, 20, 4.0, true));
    assert!(!h.s.slow_skip(0, 20, 0.1, true));
    // The whole piece (the share off) needs 21 s of slack.
    let old = build(4 * MIB, whole_piece());
    assert!(old.s.slow_skip(2, 20, 6.0, true));
    assert!(old.s.slow_skip(2, 20, 20.0, true));
    assert!(!old.s.slow_skip(2, 20, 22.0, true));
    // A critical block is judged by itself either way.
    for dl in [0.05, 0.2, 1.0] {
        assert_eq!(
            h.s.slow_skip(2, 20, dl, false),
            old.s.slow_skip(2, 20, dl, false)
        );
    }
    // A fast peer's depth is more than 1 MiB: charged with what one fill
    // hands it.
    let mut h = build(4 * MIB, SchedConfig::default());
    h.s.peers[2].as_mut().unwrap().snap_depth = 128;
    assert!(h.s.slow_skip(2, 20, 6.0, true));
    assert!(!h.s.slow_skip(2, 20, 11.0, true));
    // The relative rule off (0.7.0) keeps the whole piece.
    let h = build(4 * MIB, legacy());
    assert!(h.s.slow_skip(2, 20, 6.0, true));
    // Pieces of 1 MiB or less: the whole piece, with or without the share.
    for pl in [PL, MIB] {
        let (new, old) = (build(pl, SchedConfig::default()), build(pl, whole_piece()));
        for dl in [0.1, 0.5, 1.0, 2.0, 4.0, 8.0] {
            assert_eq!(
                new.s.slow_skip(2, 20, dl, true),
                old.s.slow_skip(2, 20, dl, true),
                "{pl} {dl}"
            );
        }
    }
}

/// A faster holder that is busy (its pipe full at the snapshot) would only queue
/// the piece: when every fast peer is saturated the swarm needs the slow ones,
/// so they are not held back for it.
#[test]
fn busy_faster_peers_do_not_hold_back_slow_ones() {
    let mut h = swarm(SchedConfig::default(), &[5e6, 5e6, 0.4e6]);
    assert!(h.s.slow_skip(2, 40, 1.0, true));
    for p in h.s.peers.iter_mut().take(2).flatten() {
        p.snap_room = false;
    }
    assert!(h.s.rel_slow(h.s.peers[2].as_ref().unwrap()));
    assert!(!h.s.slow_skip(2, 40, 1.0, true));
    // The 0.7.0 arms still apply: a fast peer meets a deadline it misses.
    assert!(h.s.slow_skip(2, 40, 0.3, true));
}

/// A window-limited peer (its pipe at the protocol ceiling) cannot take more
/// than it has: slow peers do not give way to it.
#[test]
fn window_limited_fast_peer_does_not_hold_back_slow_ones() {
    let mut h = H::simple(PL as u32, 512 * MIB, 64 * MIB);
    for (s, (rate, lat)) in [(25e6, 210), (25e6, 210), (0.4e6, 30)]
        .into_iter()
        .enumerate()
    {
        h.join(s as u32, None, true);
        h.sample(s as u32, rate, ticks::ms(lat));
        h.unchoke(s as u32);
    }
    h.tick();
    assert!(h.s.peers[0].as_ref().unwrap().snap_capped);
    assert!(h.s.rel_slow(h.s.peers[2].as_ref().unwrap()));
    assert!(!h.s.slow_skip(2, 40, 1.0, true));
}

/// A stall drags the advance rate down; the slow rule's deadlines keep the
/// download rate the reader had (peak-hold), and drop it once it is no longer
/// download-bound.
#[test]
fn stall_does_not_loosen_slow_dl_for_bulk_reader() {
    let mut h = swarm(SchedConfig::default(), &[5e6, 5e6, 0.4e6]);
    h.open(1, 0, None);
    let off = 20 * MIB;
    let now = h.now;
    h.s.rate_dl.force(20e6, now);
    h.s.readers[0].bulk = true;
    tick_at(&mut h, now + ticks::ms(100));
    let held = h.s.readers[0].plan_rate;
    assert!(held >= 19e6, "plan rate {held}");
    // Nothing arrives for 1 s.
    let now = h.now;
    h.s.rate_dl.force(0.0, now);
    h.s.readers[0].bulk = true;
    tick_at(&mut h, now + ticks::secs(1));
    let r = &h.s.readers[0];
    assert!(
        r.plan_rate >= 0.9 * held,
        "plan rate fell to {}",
        r.plan_rate
    );
    let slow = r.slow_dl_secs(off, &h.s.cfg);
    let loose = r.deadline_secs(off, &h.s.cfg);
    assert!(
        slow <= off as f64 / (0.9 * held),
        "slow-rule deadline {slow:.2} s"
    );
    assert!(loose >= 1.5 * slow, "deadline {loose:.2} s");
    h.s.check_invariants(&h.b).unwrap();
    // No longer download-bound: the hold goes.
    h.s.readers[0].bulk = false;
    let now = h.now;
    tick_at(&mut h, now + ticks::ms(100));
    assert_eq!(h.s.readers[0].plan_rate, 0.0);
}

/// With `slow_ratio` infinite nothing is rel-slow, slow-rule deadlines are the
/// player's, and the rule is the 0.7.0 one for every peer, piece and deadline.
#[test]
fn slow_ratio_infinity_restores_0_7_rule() {
    let rates = [25e6, 7e6, 5e6, 2e6, 0.7e6, 0.4e6, 0.2e6, 8e3];
    let mut h = swarm(legacy(), &rates);
    h.open(1, 0, None);
    let now = h.now;
    h.s.rate_dl.force(30e6, now);
    h.s.readers[0].bulk = true;
    tick_at(&mut h, now + ticks::ms(100));
    let r = &h.s.readers[0];
    assert!(r.plan_rate > 0.0);
    for off in [0, MIB, 40 * MIB] {
        assert_eq!(
            r.slow_dl_secs(off, &h.s.cfg),
            r.deadline_secs(off, &h.s.cfg)
        );
    }
    for s in 0..rates.len() {
        assert!(!h.s.rel_slow(h.s.peers[s].as_ref().unwrap()));
        for p in [3, 60, 300] {
            for dl in [0.001, 0.01, 0.1, 0.5, 1.0, 2.0, 15.0, 60.0] {
                for whole in [false, true] {
                    assert_eq!(
                        h.s.slow_skip(s, p, dl, whole),
                        rule_0_7(&h, s, p, dl, whole),
                        "peer {s} piece {p} due {dl} whole {whole}"
                    );
                }
            }
        }
    }
    // The rescue never runs.
    h.ev(Event::ReaderWaiting {
        id: ReaderId(1),
        piece: PieceIdx(0),
    });
    for _ in 0..20 {
        let t = h.now + ticks::ms(50);
        tick_at(&mut h, t);
    }
    let st = h.s.stats();
    assert_eq!((st.rescue_dups, st.rescue_retracts), (0, 0));
    assert!(!h.s.rescue_pending);
}

/// Slow peer 2 alone gets the head (the fast ones are choked), then the fast
/// ones unchoke and the reader waits on piece 0.
fn head_on_slow_peer(cfg: SchedConfig) -> (H, Vec<BlockKey>) {
    head_on_slow_peer_at(cfg, 0)
}

/// `head_on_slow_peer` with the reader opened at `pos` in piece 0.
fn head_on_slow_peer_at(cfg: SchedConfig, pos: u64) -> (H, Vec<BlockKey>) {
    let mut h = H::new(PL as u32, 512 * MIB, 64 * MIB, cfg);
    for s in 0..3 {
        h.join(s, None, true);
    }
    h.sample(0, 5e6, ticks::ms(30));
    h.sample(1, 5e6, ticks::ms(30));
    h.sample(2, 0.2e6, ticks::ms(30));
    h.unchoke(2);
    let head: Vec<BlockKey> = requests_to(&h.open(1, pos, None), 2)
        .into_iter()
        .filter(|k| k.piece.0 == 0)
        .collect();
    assert!(head.len() >= 4, "slow peer got {head:?}");
    h.unchoke(0);
    h.unchoke(1);
    h.ev(Event::ReaderWaiting {
        id: ReaderId(1),
        piece: PieceIdx(0),
    });
    (h, head)
}

fn sent(h: &mut H, slot: u32, keys: &[BlockKey]) {
    for &key in keys {
        h.ev(Event::Sent {
            peer: PeerSlot(slot),
            key,
        });
    }
}

#[test]
fn unsent_head_block_on_slow_peer_is_retracted_and_moved() {
    let (mut h, head) = head_on_slow_peer(SchedConfig::default());
    let dups = h.s.stats().duplicates;
    let tokens = h.s.bucket.tokens;
    let now = h.now;
    let cmds = tick_at(&mut h, now + ticks::ms(100));
    let retracted: Vec<BlockKey> = cmds
        .iter()
        .filter_map(|c| match c {
            Command::Retract { peer, key } if peer.0 == 2 => Some(*key),
            _ => None,
        })
        .collect();
    assert!(!retracted.is_empty(), "nothing moved off the slow peer");
    let moved: Vec<BlockKey> = requests(&cmds)
        .into_iter()
        .filter(|r| r.0 != 2)
        .map(|r| r.1)
        .collect();
    for k in &retracted {
        assert!(head.contains(k));
        assert!(moved.contains(k), "{k} retracted but not reissued");
        let slab = h.s.lay.gslab(*k);
        assert!(h.s.slab_res.get(slab), "{k} lost its slab");
    }
    let st = h.s.stats();
    assert_eq!(st.rescue_retracts, retracted.len() as u64);
    assert_eq!(st.duplicates, dups, "a move is not a duplicate");
    assert!(h.s.bucket.tokens >= tokens, "a move costs no tokens");
}

#[test]
fn on_wire_head_block_gets_copy_before_ladder_1() {
    let (mut h, head) = head_on_slow_peer(SchedConfig::default());
    sent(&mut h, 2, &head);
    let now = h.now;
    let cmds = tick_at(&mut h, now + ticks::ms(100));
    assert_eq!(h.s.readers[0].ladder, 0);
    let pc = &h.s.pieces[0];
    assert!(pc.nblocks - pc.nrecv >= 12, "the piece is far from endgame");
    let copies: Vec<BlockKey> = requests(&cmds)
        .into_iter()
        .filter(|r| r.0 != 2 && head.contains(&r.1))
        .map(|r| r.1)
        .collect();
    assert!(!copies.is_empty(), "no head block raced");
    // Raced, not taken: the slow peer keeps its request.
    assert!(
        !cmds
            .iter()
            .any(|c| matches!(c, Command::Retract { .. } | Command::Cancel { .. }))
    );
    let st = h.s.stats();
    assert_eq!(st.rescue_dups, copies.len() as u64);
    assert!(st.duplicates >= st.rescue_dups);
}

#[test]
fn rescue_copy_never_goes_to_another_slow_peer() {
    let mut h = H::simple(PL as u32, 512 * MIB, 64 * MIB);
    // The fast peers lack piece 0; peer 3 has it, but is barely faster than 2.
    let not_head: Vec<u32> = (1..2048).collect();
    h.join(0, Some(&not_head), true);
    h.join(1, Some(&not_head), true);
    h.join(2, None, true);
    h.join(3, None, true);
    for (s, r) in [(0, 5e6), (1, 5e6), (2, 0.2e6), (3, 0.3e6)] {
        h.sample(s, r, ticks::ms(30));
    }
    h.unchoke(2);
    let head: Vec<BlockKey> = requests_to(&h.open(1, 0, None), 2)
        .into_iter()
        .filter(|k| k.piece.0 == 0)
        .collect();
    sent(&mut h, 2, &head);
    for s in [0, 1, 3] {
        h.unchoke(s);
    }
    h.ev(Event::ReaderWaiting {
        id: ReaderId(1),
        piece: PieceIdx(0),
    });
    let mut cmds = Vec::new();
    for k in 1..5 {
        let t = h.now + ticks::ms(100 * k);
        cmds.extend(tick_at(&mut h, t));
    }
    let on3 = requests_to(&cmds, 3);
    assert!(
        head.iter().all(|k| !on3.contains(k)),
        "a head block was copied to another slow peer"
    );
    assert_eq!(h.s.stats().rescue_dups, 0);
}

/// The rescue moves only blocks the slow peer would deliver late: at a 32 KiB/s
/// player's deadlines the slow peer (0.2 MB/s, ~80 ms a block) is in time for
/// every head block but the one at the reader's position.
#[test]
fn rescue_leaves_head_blocks_the_slow_peer_delivers_in_time() {
    let cfg = SchedConfig {
        min_rate: 32 * 1024,
        ..SchedConfig::default()
    };
    let (mut h, head) = head_on_slow_peer(cfg);
    sent(&mut h, 2, &head);
    let r = &mut h.s.readers[0];
    (r.rate, r.adv_rate, r.bulk) = (32.0 * 1024.0, 0.0, false);
    for k in 1..4 {
        let t = h.now + ticks::ms(100 * k);
        tick_at(&mut h, t);
    }
    let st = h.s.stats();
    assert!(st.rescue_dups + st.rescue_retracts <= 1, "{st:?}");
    // At the default deadlines every head block on the slow peer is late.
    let (mut h, head) = head_on_slow_peer(SchedConfig::default());
    sent(&mut h, 2, &head);
    let now = h.now;
    tick_at(&mut h, now + ticks::ms(100));
    assert!(h.s.stats().rescue_dups > 1);
}

#[test]
fn rescue_never_counts_as_timeout_or_snub() {
    let (mut h, head) = head_on_slow_peer(SchedConfig::default());
    sent(&mut h, 2, &head[..head.len() / 2]);
    for k in 1..4 {
        let t = h.now + ticks::ms(100 * k);
        tick_at(&mut h, t);
    }
    let st = h.s.stats();
    assert!(st.rescue_dups + st.rescue_retracts > 0, "no rescue");
    assert_eq!((st.timeouts, st.parole_given_up), (0, 0));
    let slow = h.s.peers[2].as_ref().unwrap();
    assert_eq!(slow.timeouts_no_data, 0);
    assert!(!slow.snubbed);
    assert_eq!(slow.strikes_sole, 0);
}

#[test]
fn dup_floor_applies_while_rescue_pending() {
    let mut h = swarm(SchedConfig::default(), &[5e6, 5e6]);
    let now = h.now;
    h.s.bucket.tokens = 0.0;
    h.s.refill_bucket(now);
    // Nothing downloaded: no budget without the floor.
    h.s.refill_bucket(now + ticks::secs(1));
    assert!(h.s.bucket.tokens < 1.0);
    h.s.rescue_pending = true;
    h.s.refill_bucket(now + ticks::secs(2));
    let want = h.s.cfg.min_rate as f64 * h.s.cfg.dup_budget_fraction;
    assert!(
        h.s.bucket.tokens >= 0.99 * want,
        "{} tokens after 1 s, want {want}",
        h.s.bucket.tokens
    );
}

/// After a seek into the middle of the piece the reader waits on, the blocks
/// before its position are needed as soon as any (the piece cannot verify
/// without them): they are rescued too.
#[test]
fn rescue_covers_blocks_before_a_mid_piece_seek() {
    let pos = PL / 2;
    let (mut h, head) = head_on_slow_peer_at(SchedConfig::default(), pos);
    let before: Vec<BlockKey> = head
        .iter()
        .copied()
        .filter(|&k| h.s.lay.offset(h.s.lay.gblock(k)) < pos)
        .collect();
    assert!(
        !before.is_empty(),
        "the slow peer got no block before {pos}"
    );
    sent(&mut h, 2, &head);
    let now = h.now;
    let cmds = tick_at(&mut h, now + ticks::ms(100));
    let raced: Vec<BlockKey> = requests(&cmds)
        .into_iter()
        .filter(|r| r.0 != 2)
        .map(|r| r.1)
        .collect();
    assert!(
        before.iter().any(|k| raced.contains(k)),
        "no block before the seek point raced: {raced:?}"
    );
}

/// A paused player is not rescued for, keeps no peak-hold deadlines, and
/// leaves no duplicate floor behind.
#[test]
fn paused_reader_ends_the_rescue_and_its_floor() {
    let (mut h, head) = head_on_slow_peer(SchedConfig::default());
    sent(&mut h, 2, &head);
    h.s.readers[0].bulk = true;
    let now = h.now;
    tick_at(&mut h, now + ticks::ms(100));
    assert!(h.s.rescue_pending, "the rescue ran");
    let dups = h.s.stats().rescue_dups;
    h.ev(Event::ReaderPaused(ReaderId(1)));
    assert!(h.s.readers[0].bulk, "a pause keeps the bulk flag");
    for k in 1..4 {
        let t = h.now + ticks::ms(100 * k);
        tick_at(&mut h, t);
    }
    assert!(!h.s.rescue_pending, "the floor outlived the rescue");
    assert_eq!(h.s.stats().rescue_dups, dups, "rescued for a paused player");
    assert_eq!(h.s.readers[0].plan_rate, 0.0);
}
