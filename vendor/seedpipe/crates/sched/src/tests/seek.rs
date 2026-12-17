//! The seek switches (docs/DESIGN.md §8 "Seeks on slow swarms"): re-armed
//! lateness checks, the seek rescue and critical span, the carried urgent
//! rate, closed ranges, and the slow rule counting a peer's own new work.

use seedpipe_types::{BlockKey, FileIdx, PeerSlot, PieceIdx, ReaderId, Tick, ticks};

use super::{H, KIB, MIB, requests, requests_to};
use crate::{BurstDemand, Command, Event, MediaHints, NEVER, SchedConfig};

const PL: u64 = 256 * KIB;

/// Peers `0..rates.len()` hold everything, sampled at `rates` (bytes/s) and
/// 30 ms, unchoked, with the seek switches of `cfg`.
fn swarm(cfg: SchedConfig, piece_len: u64, rates: &[f64]) -> H {
    let mut h = H::seek(piece_len as u32, 512 * MIB, 64 * MIB, cfg);
    for (s, &r) in rates.iter().enumerate() {
        h.join(s as u32, None, true);
        h.sample(s as u32, r, ticks::ms(30));
        h.unchoke(s as u32);
    }
    h.tick();
    h
}

fn open_range(h: &mut H, id: u64, pos: u64, end: Option<u64>) -> Vec<Command> {
    h.ev(Event::ReaderOpen {
        id: ReaderId(id),
        file: FileIdx(0),
        pos,
        end,
        hints: MediaHints::default(),
    })
}

/// Advance to `t` with fresh snapshots.
fn tick_at(h: &mut H, t: Tick) -> Vec<Command> {
    h.at(t);
    h.s.eta_refresh_at = 0;
    h.tick()
}

/// The last piece a reader wants in its critical, urgent or readahead range.
fn wanted_end(h: &H, id: u64) -> u32 {
    let i = h.s.reader_info(ReaderId(id)).unwrap();
    i.critical.end.max(i.urgent.end).max(i.readahead.end)
}

#[test]
fn closed_range_wants_nothing_past_its_end() {
    let pos = 100 * PL + 64 * KIB;
    let end = pos + 4 * MIB;
    let last = (end - 1) / PL + 1;
    let mut h = swarm(SchedConfig::default(), PL, &[5e6; 4]);
    // Another stream of the file plays far ahead: the closed range is a seek.
    h.open(9, 1500 * PL, None);
    let cmds = open_range(&mut h, 1, pos, Some(end));
    assert_eq!(wanted_end(&h, 1), last as u32);
    let i = h.s.reader_info(ReaderId(1)).unwrap();
    assert_eq!(
        i.urgent.end.max(i.critical.end),
        last as u32,
        "the whole range is due soon"
    );
    // Requests past the end are only the file's pinned head and tail.
    for (_, k, _) in requests(&cmds) {
        let p = k.piece.0 as u64;
        assert!(!(2..1500).contains(&p) || (100..last).contains(&p), "{k}");
    }
    h.s.check_invariants(&h.b).unwrap();

    // Off: the end is ignored and readahead runs on.
    let mut h = swarm(SchedConfig::default().without_seek_fixes(), PL, &[5e6; 4]);
    h.open(9, 1500 * PL, None);
    open_range(&mut h, 1, pos, Some(end));
    assert!(wanted_end(&h, 1) > last as u32 + 16);
}

#[test]
fn seek_reader_takes_the_urgent_rate_its_predecessor_measured() {
    let urgent_len = |carry: bool| {
        let cfg = SchedConfig {
            seek_rate_carry: carry,
            seek_critical_bytes: 0,
            seek_ra_gate: 0,
            ..SchedConfig::default()
        };
        let mut h = swarm(cfg, PL, &[5e6; 4]);
        h.open(1, 0, None);
        h.s.readers[0].adv_rate = 4e6;
        h.s.readers[0].adv_own = 4e6;
        h.ev(Event::ReaderClosed(ReaderId(1)));
        h.open(2, 200 * MIB, None);
        let r = h.s.readers.iter().find(|r| r.id == ReaderId(2)).unwrap();
        assert!(r.seek_at.is_some());
        let i = h.s.reader_info(ReaderId(2)).unwrap();
        (i.urgent.end - i.critical.start) as u64 * PL
    };
    // 1 MiB/s floor x 3 s without, 4 MB/s x 3 s with.
    let (off, on) = (urgent_len(false), urgent_len(true));
    assert!(off <= 4 * MIB, "{off}");
    assert!(on >= 11 * MIB, "{on}");
}

#[test]
fn seek_critical_range_covers_the_first_bytes_then_shrinks() {
    let mut h = swarm(SchedConfig::default(), PL, &[5e6; 4]);
    h.open(1, 100 * PL, None);
    let i = h.s.reader_info(ReaderId(1)).unwrap();
    assert_eq!(i.critical, 100..116, "4 MiB critical after the seek");
    // Past `seek_rescue` a move replans with the normal 1 MiB.
    let t = h.now + ticks::secs(4);
    h.at(t);
    h.moved(1, 101 * PL);
    let i = h.s.reader_info(ReaderId(1)).unwrap();
    assert_eq!(i.critical, 101..105);
    // Off: 1 MiB from the start.
    let mut h = swarm(SchedConfig::default().without_seek_fixes(), PL, &[5e6; 4]);
    h.open(1, 100 * PL, None);
    assert_eq!(h.s.reader_info(ReaderId(1)).unwrap().critical, 100..104);
}

/// A slow peer is about to get piece `40` due in `dl` s: with its own new work
/// counted, three pieces given since the snapshot make it skip.
#[test]
fn slow_rule_counts_work_given_since_the_snapshot() {
    for own in [1.5, 0.0] {
        let cfg = SchedConfig {
            slow_eta_own: own,
            ..SchedConfig::default()
        };
        let mut h = swarm(cfg, PL, &[5e6, 5e6, 0.4e6]);
        assert!(!h.s.slow_skip(2, 40, 1.6, true), "in time with 2x slack");
        h.s.peers[2].as_mut().unwrap().live_bytes += 3 * PL;
        assert_eq!(h.s.slow_skip(2, 40, 1.6, true), own > 0.0, "own {own}");
        // Peers about as fast as the best are judged by the snapshot alone.
        h.s.peers[1].as_mut().unwrap().live_bytes += 40 * PL;
        assert!(!h.s.slow_skip(1, 40, 1.6, true));
    }
}

/// In one fill a rel-slow peer only gets pieces it finishes, after the work it
/// was given before them, with the 2x slack. Without the switch each piece is
/// judged alone: the peer stacks pieces it finishes only later.
#[test]
fn one_fill_does_not_stack_pieces_on_a_slow_peer() {
    let stacked = |own: f64| {
        let cfg = SchedConfig {
            slow_eta_own: own,
            ..SchedConfig::default().without_seek_fixes()
        };
        let mut h = swarm(cfg, PL, &[5e6, 5e6]);
        // Slow and far: a deep pipe (about 2.5 pieces).
        h.join(2, None, true);
        h.sample(2, 1e6, ticks::ms(400));
        h.unchoke(2);
        h.tick();
        let me = h.s.peers[2].as_ref().unwrap();
        let (snap, rate) = (me.eta_snap.unwrap(), me.snap_rate);
        assert!(h.s.rel_slow(me));
        let cmds = h.open(1, 0, None);
        h.s.check_invariants(&h.b).unwrap();
        let r = &h.s.readers[0];
        let crit = r.ranges[crate::reader::CRIT].clone();
        // Each piece's first block: the work given before it, then the piece.
        let mut before = 0u64;
        let mut late = 0;
        let mut seen = Vec::new();
        for k in requests_to(&cmds, 2) {
            let p = k.piece.0;
            if !crit.contains(&p) && !seen.contains(&p) {
                seen.push(p);
                let whole = ticks::as_secs_f64(snap) + (before + PL - 16 * KIB) as f64 / rate;
                if r.slow_dl_secs(p as u64 * PL, &h.s.cfg) < 2.0 * whole {
                    late += 1;
                }
            }
            before += 16 * KIB;
        }
        assert!(seen.len() >= 2, "{seen:?}");
        late
    };
    assert_eq!(stacked(1.5), 0);
    assert!(
        stacked(0.0) > 0,
        "before the seek fixes, each piece was judged alone"
    );
}

/// A readahead request (no lateness check) whose piece the reader approaches
/// gets one; when it fires, the block is copied to another holder.
#[test]
fn readahead_request_entering_the_urgent_span_is_rearmed() {
    for rearm in [true, false] {
        let cfg = SchedConfig {
            urgent_rearm: rearm,
            seek_rescue: 0,
            seek_critical_bytes: 0,
            seek_rate_carry: false,
            ..SchedConfig::default()
        };
        let mut h = swarm(cfg, PL, &[5e6; 8]);
        h.open(1, 0, Some(1_000_000));
        let urg_end = h.s.reader_info(ReaderId(1)).unwrap().urgent.end;
        // A readahead request a few pieces past the urgent span.
        let find = |h: &H| {
            h.s.peers.iter().flatten().find_map(|p| {
                p.reqs
                    .iter()
                    .find(|e| e.key.piece.0 == urg_end + 2 && e.key.block == 0)
                    .map(|e| (p.slot.0, e.key, e.dup_at))
            })
        };
        let (slot, key, dup_at) = find(&h).expect("readahead request");
        assert_eq!(dup_at, NEVER);
        // The reader moves on: the piece is urgent now.
        h.moved(1, 6 * PL);
        assert!(
            h.s.reader_info(ReaderId(1))
                .unwrap()
                .urgent
                .contains(&(urg_end + 2))
        );
        let (_, _, dup_at) = find(&h).unwrap();
        if !rearm {
            assert_eq!(dup_at, NEVER);
            continue;
        }
        assert!(dup_at < NEVER && dup_at > h.now, "{dup_at}");
        // Due no later than the block's deadline (with the floor).
        let r = &h.s.readers[0];
        let dl = r.deadline_secs((urg_end as u64 + 2) * PL, &h.s.cfg);
        let floor = h.s.cfg.dup_late_floor;
        assert!(dup_at <= h.now + ticks::from_secs_f64(dl).max(floor) + 1);
        let cmds = tick_at(&mut h, dup_at);
        let copies: Vec<u32> = requests(&cmds)
            .into_iter()
            .filter(|r| r.1 == key)
            .map(|r| r.0)
            .collect();
        assert!(
            copies.iter().any(|&s| s != slot),
            "no copy on another holder: {copies:?}"
        );
        h.s.check_invariants(&h.b).unwrap();
    }
}

/// Right after a seek the rescue guards the whole urgent span: unsent blocks
/// of later pieces on a rel-slow peer move to a fast holder, without the
/// reader waiting and with the head rescue proper off.
#[test]
fn seek_rescue_moves_urgent_blocks_off_a_slow_peer() {
    let moved = |seek_rescue: Tick| {
        // 32 KiB pieces (2 blocks), 16 KiB critical: the slow peer's blocks
        // spread over several urgent pieces.
        let cfg = SchedConfig {
            seek_rescue,
            head_rescue_pieces: 0,
            seek_critical_bytes: 0,
            critical_bytes: 16 * KIB,
            ..SchedConfig::default()
        };
        let pl = 32 * KIB;
        let mut h = H::seek(pl as u32, 512 * MIB, 64 * MIB, cfg);
        for s in 0..3 {
            h.join(s, None, true);
        }
        h.sample(0, 5e6, ticks::ms(30));
        h.sample(1, 5e6, ticks::ms(30));
        // Slow and far: a deep queue that drains late.
        h.sample(2, 0.3e6, ticks::ms(300));
        h.unchoke(2);
        let mine: Vec<BlockKey> = requests_to(&h.open(1, 0, None), 2);
        assert!(mine.iter().any(|k| k.piece.0 >= 3), "{mine:?}");
        h.unchoke(0);
        h.unchoke(1);
        let now = h.now;
        let cmds = tick_at(&mut h, now + ticks::ms(100));
        h.s.check_invariants(&h.b).unwrap();
        cmds.iter()
            .filter(|c| {
                matches!(c, Command::Retract { peer, key }
                    if *peer == PeerSlot(2) && key.piece >= PieceIdx(2))
            })
            .count()
    };
    assert!(moved(ticks::secs(3)) > 0, "nothing moved off the slow peer");
    assert_eq!(moved(0), 0);
}

fn prebuffer(h: &mut H, id: u64, pos: u64) -> Vec<Command> {
    h.ev(Event::PrebufferOpen {
        id: ReaderId(id),
        file: FileIdx(0),
        pos,
        hints: MediaHints::default(),
    })
}

/// Re-aiming a prebuffer is not a seek: no 4 MiB critical span, no rescue.
#[test]
fn prebuffer_move_gets_no_seek_window() {
    let mut h = swarm(SchedConfig::default(), PL, &[5e6; 4]);
    prebuffer(&mut h, 1, 100 * PL);
    assert_eq!(h.s.reader_info(ReaderId(1)).unwrap().critical, 100..104);
    let t = h.now + ticks::secs(5);
    h.at(t);
    h.moved(1, 300 * PL);
    assert_eq!(h.s.reader_info(ReaderId(1)).unwrap().critical, 300..304);
    assert_eq!(h.s.rescue_readers().count(), 0);
}

/// A player that opens inside a prebuffer's window starts playback: it gets
/// the seek window a fresh open gets.
#[test]
fn player_taking_over_a_prebuffer_gets_the_seek_window() {
    let mut h = swarm(SchedConfig::default(), PL, &[5e6; 4]);
    prebuffer(&mut h, 1, 100 * PL);
    h.open(2, 100 * PL, None);
    let i = h.s.reader_info(ReaderId(2)).unwrap();
    assert_eq!(i.critical, 100..116);
    assert_eq!(h.s.rescue_readers().count(), 1);
}

/// The widened critical range ends with the seek window even when the reader
/// never moves (a timer replans it).
#[test]
fn seek_critical_range_ends_with_the_window_without_a_move() {
    let mut h = swarm(SchedConfig::default(), PL, &[5e6; 4]);
    h.open(1, 100 * PL, None);
    assert_eq!(h.s.reader_info(ReaderId(1)).unwrap().critical, 100..116);
    let t0 = h.now;
    let end = t0 + ticks::secs(3);
    assert!(h.s.next_wakeup().is_some_and(|w| w <= end));
    for k in 1..=40 {
        tick_at(&mut h, t0 + k * ticks::ms(100));
        let crit = h.s.reader_info(ReaderId(1)).unwrap().critical;
        let after = h.s.readers[0].after_seek(h.now, &h.s.cfg);
        assert_eq!(crit.end > 104, after, "at {k}: {crit:?} after_seek {after}");
    }
    assert_eq!(h.s.reader_info(ReaderId(1)).unwrap().critical, 100..104);
    h.s.check_invariants(&h.b).unwrap();
}

/// A client reading the file in back-to-back closed chunks: the first chunk
/// is the file's first request (nothing to seek away from) and the next ones
/// carry the stream on, so their ends are ignored and readahead runs past
/// them. A closed range far away is a seek and keeps its end.
#[test]
fn chained_closed_chunks_keep_readahead() {
    const CHUNK: u64 = 2 * MIB;
    let mut h = swarm(SchedConfig::default(), PL, &[5e6; 4]);
    let a = 100 * PL;
    open_range(&mut h, 1, a, Some(a + CHUNK));
    assert!(wanted_end(&h, 1) as u64 > (a + CHUNK) / PL + 4);
    h.moved(1, a + CHUNK);
    h.ev(Event::ReaderClosed(ReaderId(1)));
    open_range(&mut h, 2, a + CHUNK, Some(a + 2 * CHUNK));
    assert!(
        wanted_end(&h, 2) as u64 > (a + 2 * CHUNK) / PL + 4,
        "{}",
        wanted_end(&h, 2)
    );
    h.moved(2, a + 2 * CHUNK);
    h.ev(Event::ReaderClosed(ReaderId(2)));
    open_range(&mut h, 3, a + 2 * CHUNK, Some(a + 3 * CHUNK));
    assert!(wanted_end(&h, 3) as u64 > (a + 3 * CHUNK) / PL + 4);
    // A seek elsewhere: a fresh closed range, its end holds.
    h.ev(Event::ReaderClosed(ReaderId(3)));
    let b = 1000 * PL;
    open_range(&mut h, 4, b, Some(b + CHUNK));
    assert_eq!(wanted_end(&h, 4) as u64, (b + CHUNK) / PL);
    h.s.check_invariants(&h.b).unwrap();
}

/// A closed probe inside a prebuffer's window keeps the prebuffer's plan.
#[test]
fn closed_probe_inside_a_prebuffer_keeps_its_plan() {
    let mut h = swarm(SchedConfig::default(), PL, &[5e6; 4]);
    prebuffer(&mut h, 1, 0);
    let before = wanted_end(&h, 1);
    assert!(before > 16);
    h.ev(Event::ReaderClosed(ReaderId(1)));
    open_range(&mut h, 2, 0, Some(2));
    assert_eq!(wanted_end(&h, 2), before);
}

/// A closed range read to its end (on a piece boundary) wants nothing more.
#[test]
fn closed_range_read_to_its_end_wants_nothing() {
    let mut h = swarm(SchedConfig::default(), PL, &[5e6; 4]);
    h.open(9, 1500 * PL, None);
    let pos = 100 * PL;
    let end = pos + 4 * MIB;
    open_range(&mut h, 1, pos, Some(end));
    assert_eq!(wanted_end(&h, 1), 116);
    h.moved(1, end);
    let i = h.s.reader_info(ReaderId(1)).unwrap();
    assert!(
        i.critical.is_empty() && i.urgent.is_empty() && i.readahead.is_empty(),
        "{i:?}"
    );
    h.s.check_invariants(&h.b).unwrap();
}

/// The TV profile's read-ahead gate (`seek_ra_gate` 4 MiB, fixed size).
fn gate_cfg() -> SchedConfig {
    SchedConfig::tv()
}

fn reader(h: &H, id: u64) -> &crate::reader::Reader {
    h.s.readers
        .iter()
        .find(|r| r.id == ReaderId(id) && r.st == crate::reader::RState::Open)
        .unwrap()
}

/// Read-ahead gate (`seek_ra_gate`): an open-range seek wants nothing past
/// the gate until the reader has read through it (ramping with what it read,
/// faster once the gate is read) or `seek_ra_hold` passes.
#[test]
fn open_seek_gates_readahead_until_the_head_is_read() {
    let mut h = swarm(gate_cfg(), PL, &[5e6; 4]);
    // The file's first request: not a seek, full readahead.
    h.open(9, 0, None);
    assert!(wanted_end(&h, 9) > 40, "first open ungated");
    assert_eq!(h.s.stats().gated_seeks, 0);
    h.ev(Event::ReaderClosed(ReaderId(9)));
    // An open-range seek: 4 MiB = 16 pieces past the seek point.
    open_range(&mut h, 1, 1000 * PL, None);
    assert_eq!(wanted_end(&h, 1), 1016);
    assert!(reader(&h, 1).gated);
    assert_eq!(h.s.stats().gated_seeks, 1);
    // 1 MiB read: the gate opens by 1.25 MiB more (`seek_ra_ramp`).
    let t = h.now + ticks::ms(200);
    h.at(t);
    h.moved(1, 1004 * PL);
    assert_eq!(wanted_end(&h, 1), 1021);
    // The gate read: 4 MiB x 1.25 = 20 pieces past it.
    let t = h.now + ticks::ms(200);
    h.at(t);
    h.moved(1, 1016 * PL);
    assert_eq!(wanted_end(&h, 1), 1036);
    // One more MiB past the gate opens 3 MiB (`seek_ra_ramp_after`).
    let t = h.now + ticks::ms(200);
    h.at(t);
    h.moved(1, 1020 * PL);
    assert_eq!(wanted_end(&h, 1), 1048);
    assert_eq!(h.s.stats().gated_seeks, 1, "one gate per seek");
    // The hold ends: the readahead opens.
    let t = h.now + ticks::secs(3);
    h.at(t);
    h.moved(1, 1021 * PL);
    assert!(wanted_end(&h, 1) > 1080);
    assert!(!reader(&h, 1).gated);
    h.s.check_invariants(&h.b).unwrap();

    // A seek move of an open-ended reader is gated as well.
    let t = h.now + ticks::ms(200);
    h.at(t);
    h.moved(1, 1500 * PL);
    assert_eq!(wanted_end(&h, 1), 1516);
    assert_eq!(h.s.stats().gated_seeks, 2);

    // Without a move the hold ends the gate (a timer replans).
    let mut h = swarm(gate_cfg(), PL, &[5e6; 4]);
    h.open(9, 0, None);
    open_range(&mut h, 1, 1000 * PL, None);
    assert_eq!(wanted_end(&h, 1), 1016);
    assert!(
        h.s.next_wakeup()
            .is_some_and(|w| w <= h.now + ticks::secs(3))
    );
    let t = h.now + ticks::secs(3);
    tick_at(&mut h, t);
    assert!(wanted_end(&h, 1) > 1040);

    // Off (the desktop default, and `without_seek_gate`): no gate.
    for cfg in [SchedConfig::default(), gate_cfg().without_seek_gate()] {
        let mut h = swarm(cfg, PL, &[5e6; 4]);
        h.open(9, 0, None);
        open_range(&mut h, 1, 1000 * PL, None);
        assert!(wanted_end(&h, 1) > 1040);
        assert_eq!(h.s.stats().gated_seeks, 0);
    }
}

/// Playback start is never gated: a file's first open, a player opening
/// while only a prebuffer of the file exists, a player taking over a
/// prebuffer, and the prebuffer itself, even when re-aimed.
#[test]
fn first_open_and_prebuffer_are_never_gated() {
    let mut h = swarm(gate_cfg(), PL, &[5e6; 4]);
    open_range(&mut h, 1, 1000 * PL, None);
    assert!(reader(&h, 1).first_open && !reader(&h, 1).gated);
    assert!(wanted_end(&h, 1) > 1040);

    // A prebuffer elsewhere, then the player opens somewhere else again.
    let mut h = swarm(gate_cfg(), PL, &[5e6; 4]);
    prebuffer(&mut h, 2, 100 * PL);
    assert!(!reader(&h, 2).gated);
    open_range(&mut h, 1, 1000 * PL, None);
    assert!(reader(&h, 1).first_open && !reader(&h, 1).gated);
    assert!(wanted_end(&h, 1) > 1040);
    // Re-aiming the prebuffer is no seek.
    let t = h.now + ticks::secs(1);
    h.at(t);
    h.moved(2, 3000 * PL);
    assert!(!reader(&h, 2).gate && !reader(&h, 2).gated);

    // A player taking over a prebuffer.
    let mut h = swarm(gate_cfg(), PL, &[5e6; 4]);
    prebuffer(&mut h, 2, 100 * PL);
    open_range(&mut h, 1, 100 * PL, None);
    assert!(!reader(&h, 1).gate);
    assert!(wanted_end(&h, 1) > 140);
    assert_eq!(h.s.stats().gated_seeks, 0);
}

/// A closed range already wants nothing past its end: no gate, the whole
/// range is wanted.
#[test]
fn closed_range_seek_is_not_gated() {
    let mut h = swarm(gate_cfg(), PL, &[5e6; 4]);
    h.open(9, 0, None);
    let pos = 1000 * PL;
    open_range(&mut h, 1, pos, Some(pos + 12 * MIB));
    assert!(!reader(&h, 1).gate && !reader(&h, 1).gated);
    assert_eq!(wanted_end(&h, 1), 1048);
    assert_eq!(h.s.stats().gated_seeks, 0);
}

/// A client reading the file in back-to-back closed chunks: the first chunk
/// is a first open, the next ones carry it on, and a chunk somewhere new is a
/// closed range; none is gated, so every chunk keeps its readahead.
#[test]
fn chunked_continuation_inherits_no_gate() {
    let mut h = swarm(gate_cfg(), PL, &[5e6; 4]);
    open_range(&mut h, 1, 0, Some(2 * MIB));
    assert!(!reader(&h, 1).gate);
    let t = h.now + ticks::ms(500);
    h.at(t);
    h.moved(1, 2 * MIB);
    h.ev(Event::ReaderClosed(ReaderId(1)));
    open_range(&mut h, 2, 2 * MIB, Some(4 * MIB));
    let r = reader(&h, 2);
    assert!(r.first_open && !r.gate && !r.gated);
    assert!(
        wanted_end(&h, 2) > 40,
        "the continuation keeps its readahead"
    );
    // The same client seeks: a closed chunk elsewhere, then its next chunk.
    h.ev(Event::ReaderClosed(ReaderId(2)));
    open_range(&mut h, 3, 1000 * PL, Some(1000 * PL + 2 * MIB));
    assert!(!reader(&h, 3).gate);
    let t = h.now + ticks::ms(500);
    h.at(t);
    h.moved(3, 1000 * PL + 2 * MIB);
    h.ev(Event::ReaderClosed(ReaderId(3)));
    open_range(&mut h, 4, 1000 * PL + 2 * MIB, Some(1000 * PL + 4 * MIB));
    assert!(!reader(&h, 4).gate && !reader(&h, 4).gated);
    assert_eq!(h.s.stats().gated_seeks, 0);
    h.s.check_invariants(&h.b).unwrap();
}

/// `seek_ra_gate_secs` sizes the gate from the link's peak rate: 0.25 s of
/// 40 MB/s is 10 MB (39 pieces of 256 KiB), more than the fixed 4 MiB.
#[test]
fn gate_scales_with_link_rate() {
    let cfg = SchedConfig {
        seek_ra_gate_secs: 0.25,
        seek_ra_gate_max_rate: 0.0,
        ..gate_cfg()
    };
    let mut h = swarm(cfg.clone(), PL, &[5e6; 4]);
    h.open(9, 0, None);
    let now = h.now;
    h.s.dl_peak = (now, 40e6);
    open_range(&mut h, 1, 1000 * PL, None);
    assert_eq!(wanted_end(&h, 1), 1039);
    // A slow link keeps the fixed size.
    let mut h = swarm(cfg, PL, &[5e6; 4]);
    h.open(9, 0, None);
    let now = h.now;
    h.s.dl_peak = (now, 4e6);
    open_range(&mut h, 1, 1000 * PL, None);
    assert_eq!(wanted_end(&h, 1), 1016);
    // The peak-hold follows the download rate and halves every 30 s.
    let now = h.now;
    h.s.dl_peak = (now, 40e6);
    tick_at(&mut h, now + ticks::secs(30));
    let peak = h.s.dl_peak.1;
    assert!((19e6..=21e6).contains(&peak), "{peak}");
}

/// Burst demand (`burst_min_run`): a download-bound reader in a seek storm
/// (it seeked after a run under 5 s that read under 16 MiB) asks for no
/// memory for 5 s; a file's first open, and a seek that ends a longer run,
/// ask at once.
#[test]
fn burst_demand_ignores_recent_seekers_but_not_first_opens() {
    let cfg = SchedConfig {
        burst_need_room: 0,
        ..SchedConfig::default()
    };
    let bound = |h: &mut H, id: u64| {
        for r in &mut h.s.readers {
            r.bulk = r.id == ReaderId(id) && r.st == crate::reader::RState::Open;
        }
        h.s.burst_demand().bound()
    };
    let mut h = swarm(cfg.clone(), PL, &[5e6; 4]);
    h.open(1, 0, None);
    assert!(bound(&mut h, 1), "first open asks at once");
    // A seek 1 s in (a short run): held.
    let t = h.now + ticks::secs(1);
    tick_at(&mut h, t);
    h.moved(1, 1000 * PL);
    assert!(!bound(&mut h, 1), "a seek storm does not ask");
    // Another reader of the file seeks elsewhere 1 s later: held too.
    let t = h.now + ticks::secs(1);
    tick_at(&mut h, t);
    h.open(2, 1500 * PL, None);
    assert!(!bound(&mut h, 2));
    let t = h.now + ticks::secs(5);
    tick_at(&mut h, t);
    assert!(bound(&mut h, 2), "5 s on it does");
    // Reader 2 seeks after its 5 s run: no storm, it asks at once.
    h.moved(2, 300 * PL);
    assert!(bound(&mut h, 2), "a seek after a long run asks at once");
    // A short run that read 16 MiB is no storm either.
    let t = h.now + ticks::secs(1);
    tick_at(&mut h, t);
    h.moved(2, 1200 * PL);
    assert!(!bound(&mut h, 2));
    let t = h.now + ticks::ms(500);
    tick_at(&mut h, t);
    h.moved(2, 1200 * PL + 16 * MIB);
    let t = h.now + ticks::ms(500);
    tick_at(&mut h, t);
    h.moved(2, 200 * PL);
    assert!(bound(&mut h, 2), "a 16 MiB run asks at once");
    // Off: every download-bound reader asks.
    let mut h = swarm(cfg.without_burst_gate(), PL, &[5e6; 4]);
    h.open(1, 0, None);
    h.moved(1, 1000 * PL);
    h.open(2, 1500 * PL, None);
    assert!(bound(&mut h, 1) && bound(&mut h, 2));
}

/// Burst demand (`burst_need_room`): only while some unchoked, sampled peer
/// with room below its fill depth at a snapshot within the last second could
/// be given work by a longer readahead (`burst_room_ahead`).
#[test]
fn burst_demand_needs_an_idle_peer() {
    let bound = |h: &mut H| {
        for r in &mut h.s.readers {
            r.bulk = r.st == crate::reader::RState::Open;
        }
        h.s.burst_demand().bound()
    };
    // Four seeders kept at depth: the swarm sets the rate.
    let mut h = swarm(SchedConfig::default(), PL, &[5e6; 4]);
    h.open(1, 0, None);
    let t = h.now + ticks::ms(1100);
    tick_at(&mut h, t);
    assert!(!bound(&mut h), "every peer at depth");
    // A fifth peer holds only pieces past the readahead: nothing to do now,
    // work for a longer readahead.
    let ra_end = h.s.readers[0].ranges[crate::reader::RA].end;
    let ahead: Vec<u32> = (ra_end..ra_end + 8).collect();
    h.join(4, Some(&ahead), true);
    h.sample(4, 5e6, ticks::ms(30));
    h.unchoke(4);
    let t = h.now + ticks::ms(100);
    tick_at(&mut h, t);
    assert!(h.now - h.s.room_at <= ticks::secs(1));
    assert!(bound(&mut h));
    // Every peer choked: nobody can take more work, whatever the cache.
    for s in 0..5 {
        h.ev(Event::Choked(PeerSlot(s)));
    }
    let t = h.now + ticks::ms(1100);
    tick_at(&mut h, t);
    assert!(!bound(&mut h));
    // Off: the demand stands.
    let mut h = swarm(SchedConfig::default().without_burst_gate(), PL, &[5e6; 4]);
    h.open(1, 0, None);
    for s in 0..4 {
        h.ev(Event::Choked(PeerSlot(s)));
    }
    let t = h.now + ticks::secs(2);
    tick_at(&mut h, t);
    assert!(bound(&mut h));
}

/// Burst demand from a player-paced reader (`burst_paced_secs`): a player
/// whose window the cap clamps names the cap at which its readahead would
/// cover 20 s of playback, the same whatever the cap in effect; it may grow
/// only while the download is at least 1.5x what it consumes, and asks
/// nothing with the switch off.
#[test]
fn burst_demand_names_the_cap_a_paced_player_needs() {
    let cfg = SchedConfig {
        burst_need_room: 0,
        ..SchedConfig::default()
    };
    let play = 3.0 * MIB as f64;
    let demand = |h: &mut H, dl: f64, cap: u64| {
        let now = h.now;
        h.s.rate_dl.force(dl, now);
        h.ev(Event::CapChanged { bytes: cap });
        assert!(!h.s.readers[0].bulk);
        h.s.burst_demand()
    };
    let mut h = swarm(cfg.clone(), PL, &[5e6; 4]);
    h.open(1, 0, Some(3 * MIB));
    let d = demand(&mut h, 10.0 * play, 64 * MIB);
    assert!(!d.bound() && d.paced_grow);
    // 60 MiB of playback plus the critical reservations and pins (a few
    // MiB), over the 0.8 share.
    let need = d.paced_cap as f64 / MIB as f64;
    assert!((76.0..80.0).contains(&need), "{need}");
    assert!(h.s.readers[0].readahead < 60 * MIB, "clamped at 64 MiB");
    // Not cap-dependent: the same at 128 MiB, where the window fits.
    assert_eq!(
        demand(&mut h, 10.0 * play, 128 * MIB).paced_cap,
        d.paced_cap
    );
    assert_eq!(h.s.readers[0].readahead, 60 * MIB);
    // Supply barely above playback: held, not grown.
    let d = demand(&mut h, 1.2 * play, 64 * MIB);
    assert!(d.paced_cap > 64 * MIB && !d.paced_grow);
    // Off.
    let mut h = swarm(
        SchedConfig {
            burst_paced_secs: 0,
            ..cfg
        },
        PL,
        &[5e6; 4],
    );
    h.open(1, 0, Some(3 * MIB));
    assert_eq!(demand(&mut h, 10.0 * play, 64 * MIB), BurstDemand::NONE);
}

/// Review regression: a peer with room that holds nothing past the reader's
/// readahead (a leecher whose part of the file the reader has passed) never
/// gets work from more cache, so it must not hold the
/// `burst_need_room` gate open. One that holds pieces just past the
/// readahead does.
#[test]
fn burst_room_ignores_a_peer_with_nothing_ahead() {
    let bound = |h: &mut H| {
        for r in &mut h.s.readers {
            r.bulk = r.st == crate::reader::RState::Open;
        }
        h.s.burst_demand().bound()
    };
    let behind: Vec<u32> = (100..108).collect();
    let run = |cfg: SchedConfig, has: &[u32]| {
        let mut h = swarm(cfg, PL, &[5e6; 4]);
        h.open(1, 1000 * PL, None);
        let t = h.now + ticks::ms(1100);
        tick_at(&mut h, t);
        h.join(4, Some(has), true);
        h.sample(4, 5e6, ticks::ms(30));
        h.unchoke(4);
        let mut out = Vec::new();
        for k in 1..=3 {
            let t = h.now + ticks::ms(400 * k);
            tick_at(&mut h, t);
            out.push(bound(&mut h));
        }
        assert!(h.s.peers[4].as_ref().unwrap().snap_room);
        h.s.check_invariants(&h.b).unwrap();
        (out, h.s.readers[0].ranges[crate::reader::RA].end)
    };
    let (got, _) = run(SchedConfig::default(), &behind);
    assert_eq!(
        got, [false; 3],
        "a peer with nothing ahead is no idle capacity"
    );
    let (got, _) = run(
        SchedConfig {
            burst_room_ahead: false,
            ..SchedConfig::default()
        },
        &behind,
    );
    assert_eq!(
        got, [true; 3],
        "off: any peer with room counts, as in the first version of the burst gates"
    );
    // A peer holding the pieces just past the readahead is idle capacity.
    let (_, ra_end) = run(SchedConfig::default(), &behind);
    let ahead: Vec<u32> = (ra_end..ra_end + 8).collect();
    let (got, _) = run(SchedConfig::default(), &ahead);
    assert_eq!(got, [true; 3]);
}

/// The TV gate with the burst's need-room gate off and no link-rate limit:
/// the review regressions below test the seek classification alone.
fn class_cfg() -> SchedConfig {
    SchedConfig {
        burst_need_room: 0,
        seek_ra_gate_max_rate: 0.0,
        ..gate_cfg()
    }
}

/// Whether reader `id` alone, made download-bound, asks the burst for memory.
fn burst_bound(h: &mut H, id: u64) -> bool {
    for r in &mut h.s.readers {
        r.bulk = r.id == ReaderId(id) && r.st == crate::reader::RState::Open;
    }
    h.s.burst_demand().bound()
}

/// Review regression: a player taking over a prebuffer that was re-aimed
/// (the TV app posts the prebuffer again at the resume point) starts
/// playback just as one taking over a prebuffer that never moved: a first
/// open, ungated, asking the burst at once.
#[test]
fn player_taking_over_a_reaimed_prebuffer_is_a_first_open() {
    for reaim in [false, true] {
        let mut h = swarm(class_cfg(), PL, &[5e6; 4]);
        prebuffer(&mut h, 2, if reaim { 0 } else { 1000 * PL });
        if reaim {
            let t = h.now + ticks::secs(1);
            h.at(t);
            h.moved(2, 1000 * PL);
        }
        let t = h.now + ticks::secs(1);
        h.at(t);
        open_range(&mut h, 1, 1000 * PL, None);
        let r = reader(&h, 1);
        assert!(r.first_open, "reaim {reaim}");
        assert!(r.seeked_at.is_none() && !r.gate, "reaim {reaim}");
        assert!(burst_bound(&mut h, 1), "reaim {reaim}: asks at once");
        assert_eq!(h.s.stats().gated_seeks, 0);
    }
    // A player that already plays the file: its takeover of a prebuffer
    // elsewhere is a seek (no first open), held from the burst.
    let mut h = swarm(class_cfg(), PL, &[5e6; 4]);
    h.open(9, 0, None);
    prebuffer(&mut h, 2, 1000 * PL);
    open_range(&mut h, 1, 1000 * PL, None);
    assert!(!reader(&h, 1).first_open && reader(&h, 1).seeked_at.is_some());
    assert!(!burst_bound(&mut h, 1));
}

/// Review regression: a download-bound reader whose throttled move jumps
/// past its readahead over verified pieces only drained what completed: it
/// keeps its first open, gets no gate and still asks the burst. A move over
/// a piece we do not have is a seek.
#[test]
fn drain_over_verified_pieces_is_not_a_seek() {
    let run = |cfg: SchedConfig| {
        let h = H::seek(PL as u32, 512 * MIB, 64 * MIB, cfg);
        let mut sim = super::Sim::new(h);
        for s in 0..4 {
            sim.add_peer(s, super::Link::new(ticks::ms(20), 2e6));
            sim.h.sample(s, 2e6, ticks::ms(20));
        }
        let c = sim.h.open(1, 0, None);
        sim.absorb(&c);
        let t = sim.h.now + ticks::secs(2);
        sim.run_until(t);
        let held = (0..).take_while(|&p| sim.h.s.pver.get(p)).count() as u64;
        assert!(held >= 4, "{held} pieces verified");
        // Its readahead shrank (cache pressure): the jump passes it.
        sim.h.s.readers[0].readahead = PL;
        let c = sim.h.moved(1, held * PL);
        sim.absorb(&c);
        let r = reader(&sim.h, 1);
        let drained = (r.first_open, r.gate, r.seeked_at.is_none());
        let bound = burst_bound(&mut sim.h, 1);
        // Then a real seek, past pieces we do not have.
        let c = sim.h.moved(1, 1000 * PL);
        sim.absorb(&c);
        let r = reader(&sim.h, 1);
        let seek = (r.first_open, r.gate, r.seeked_at.is_none());
        sim.h.s.check_invariants(&sim.h.b).unwrap();
        (drained, bound, seek)
    };
    let (drained, bound, seek) = run(class_cfg());
    assert_eq!(drained, (true, false, true));
    assert!(bound, "a drain keeps the burst");
    assert_eq!(seek, (false, true, false));
    // Off: the drain is a seek, as in the first version of the burst gates.
    let (drained, bound, _) = run(SchedConfig {
        drain_is_playback: false,
        ..class_cfg()
    });
    assert_eq!(drained, (false, true, false));
    assert!(!bound);
}

/// Review regression: players probe the container first (`bytes=0-`, then
/// the index near the end, then back near the start). The reopen near the
/// start is playback start, not a seek: no gate, the burst at once. A reopen
/// further in is a seek.
#[test]
fn reopen_after_a_container_probe_is_playback_start() {
    let eof = 512 * MIB - 2 * MIB;
    let probe = |cfg: SchedConfig, back: u64| {
        let mut h = swarm(cfg, PL, &[5e6; 4]);
        h.open(1, 0, None);
        assert!(reader(&h, 1).first_open);
        // It reads the header: the reopen near the start is behind it.
        let t = h.now + ticks::ms(300);
        h.at(t);
        h.moved(1, 4 * MIB);
        assert!(reader(&h, 1).first_open);
        h.ev(Event::ReaderClosed(ReaderId(1)));
        open_range(&mut h, 2, eof, None);
        assert!(
            !reader(&h, 2).first_open && reader(&h, 2).gate,
            "the index probe is a seek"
        );
        let t = h.now + ticks::ms(300);
        h.at(t);
        h.ev(Event::ReaderClosed(ReaderId(2)));
        open_range(&mut h, 3, back, None);
        let r = reader(&h, 3);
        let got = (r.first_open, r.gate, r.seeked_at.is_none());
        (got, burst_bound(&mut h, 3))
    };
    let start = (true, false, true);
    assert_eq!(probe(class_cfg(), 64 * KIB), (start, true));
    assert_eq!(probe(class_cfg(), 8 * MIB), (start, true));
    // 200 MiB in (past the first reader's readahead too) is a seek.
    assert_eq!(probe(class_cfg(), 200 * MIB), ((false, true, false), false));
    // Off: the reopen is a seek, as in the first version of the burst gates.
    let off = SchedConfig {
        start_probe_bytes: 0,
        ..class_cfg()
    };
    assert_eq!(probe(off, 64 * KIB), ((false, true, false), false));
}

/// Review regression: the TV gate pays where readahead and the head share a
/// link the swarm fills; once the torrent has downloaded faster than
/// `seek_ra_gate_max_rate` (the link outruns the swarm) it only puts
/// duplicates on the head, so it stays open.
#[test]
fn gate_stays_open_on_a_fast_link() {
    let gated = |peak: f64| {
        let mut h = swarm(gate_cfg(), PL, &[5e6; 4]);
        h.open(9, 0, None);
        h.s.link_max = peak;
        open_range(&mut h, 1, 1000 * PL, None);
        (wanted_end(&h, 1), h.s.stats().gated_seeks)
    };
    assert_eq!(gated(8e6), (1016, 1), "a 2.4 GHz Wi-Fi rate: gated");
    let (end, n) = gated(40e6);
    assert!(end > 1040 && n == 0, "{end} {n}");
    // Off: gated whatever the link.
    let mut h = swarm(
        SchedConfig {
            seek_ra_gate_max_rate: 0.0,
            ..gate_cfg()
        },
        PL,
        &[5e6; 4],
    );
    h.open(9, 0, None);
    h.s.link_max = 40e6;
    open_range(&mut h, 1, 1000 * PL, None);
    assert_eq!(wanted_end(&h, 1), 1016);
}

/// A prebuffer asked for more than its share holds it as far as the cap
/// allows, and asks outright for the cap that would hold all of it
/// (`asked_cap`), so the cache burst grows for the seconds the viewer chose.
/// With no target it asks nothing.
#[test]
fn burst_demand_names_the_cap_a_prebuffer_needs() {
    use crate::MediaHints;
    use seedpipe_types::FileIdx;
    let cfg = SchedConfig {
        burst_need_room: 0,
        ..SchedConfig::default()
    };
    let mut h = swarm(cfg, PL, &[5e6; 4]);
    h.ev(Event::PrebufferOpen {
        id: ReaderId(1),
        file: FileIdx(0),
        pos: 0,
        hints: MediaHints {
            bytes_per_sec: Some(8_000_000),
            ..MediaHints::default()
        },
    });
    let demand = |h: &mut H, dl: f64, cap: u64| {
        let now = h.now;
        h.s.rate_dl.force(dl, now);
        h.ev(Event::CapChanged { bytes: cap });
        h.s.burst_demand()
    };
    // No target: as before, nothing asked.
    assert_eq!(demand(&mut h, 4e6, 64 * MIB), BurstDemand::NONE);
    // 10 s at 8 MB/s: 80 MB, more than 64 MiB's share.
    h.ev(Event::PrebufferTarget {
        id: ReaderId(1),
        bytes: 80_000_000,
    });
    let d = demand(&mut h, 4e6, 64 * MIB);
    let need = d.asked_cap as f64 / MIB as f64;
    assert!((95.0..110.0).contains(&need), "{need}");
    // Asked outright, apart from what players ask: no growth gate applies.
    assert_eq!((d.paced_cap, d.paced_grow), (0, false));
    let held = h.s.readers[0].readahead;
    assert!(held < 80_000_000 && held > 40 * MIB, "{held}");
    // With the cap it named, it holds all of it.
    demand(&mut h, 4e6, d.asked_cap);
    assert!(h.s.readers[0].readahead >= 80_000_000);
}
