//! Peer scores for making room: when the engine drops peers (its target shrank,
//! or a fresh connection waits for a slot), the ones worth least go first.
//! Useless peers ([`crate::peer::Peer::useless`]) rank below every useful one;
//! within each group, a peer that holds the next piece a Paused reader lacks
//! ranks above one that does not (so a paused player keeps the peers that can
//! serve its resume), then the peer that has shown the lowest rate goes first,
//! a seeder's rate counting `seed_bonus` times.
//!
//! Turnover toward fast seeders: while a stream is throughput-bound
//! ([`crate::reader::Reader::throughput_bound`]), a peer past probation whose
//! saturated rate ([`crate::peer::Peer::sat_rate`]) is far below the best
//! peers' (`slow_set`) counts as replaceable too, so the engine dials past its
//! cap for a better one. So does a peer the fill gives no work (the slow
//! rule passes it over, so it never shows a saturated rate) whose best shown
//! rate is as far below: it holds a slot and delivers nothing. At most one
//! such peer is dropped per `turnover_every` ([`DropReason::Slow`]), the
//! slowest first, one with no request live per `turnover_idle_every`; less often once
//! enough fast peers are connected and drops stop finding more. Parole owners
//! and the only holder of a piece a reader still needs are never slow.

use seedpipe_types::{BitSet, PeerSlot, Tick};
use smallvec::SmallVec;

use crate::Scheduler;
use crate::api::{Command, DropReason};
use crate::peer::Peer;
use crate::reader::{RState, Reader};

/// The reference rate of the slow verdict is the `REF_RANK`-th best.
const REF_RANK: usize = 3;
/// Most doublings of the slow-drop gap once turnover has settled (32x).
const MAX_BACKOFF: u32 = 5;
/// Slow drops that find no fast peer before turnover settles anyway.
const EXPLORE_DROPS: u32 = 60;

/// What a peer is worth on the drop ranking: useless, the one slow peer that
/// may go now, or useful. Ascending = dropped first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    Useless,
    Slow,
    Useful,
}

impl Scheduler {
    /// Connected peers a fresh connection would likely beat: connected for
    /// `replace_after` and choking us all that time, snubbed, or holding nothing
    /// we lack; plus up to `turnover_dials` slow peers while a stream needs
    /// throughput (`slow_set`). None while we lack nothing (no peer could do
    /// better). Not paced: several replacement dials may be in flight.
    pub fn replaceable(&self, now: Tick) -> usize {
        if !self.lacking() {
            return 0;
        }
        let now = now.max(self.now);
        let useless = self
            .peers
            .iter()
            .flatten()
            .filter(|p| p.useless(&self.cfg, now, self.peer_has_wanted_piece(p)))
            .count();
        let slow = self.slow_set(now).len();
        useless + slow.min(self.cfg.turnover_dials as usize)
    }

    /// Disconnect up to `n` of the lowest-scoring peers (only useless or slow
    /// ones if `only_useless`) with [`DropReason::Replaced`], or
    /// [`DropReason::Slow`] for the one slow peer that may go now (at most one
    /// per `turnover_every`). Their requests are reopened for the others.
    /// Returns how many were dropped.
    pub fn drop_worst_peers(
        &mut self,
        n: usize,
        only_useless: bool,
        now: Tick,
        out: &mut Vec<Command>,
    ) -> usize {
        if n == 0 || (only_useless && !self.lacking()) {
            return 0;
        }
        let now = now.max(self.now);
        let next = self.paused_next();
        let slow = self.slow_to_drop(now);
        // (tier, holds a paused reader's next piece, score, blocks delivered,
        // slot): ascending = worst first.
        let mut ranked: Vec<(Tier, bool, f64, u64, usize)> = self
            .peers
            .iter()
            .enumerate()
            .filter_map(|(s, p)| {
                let p = p.as_ref()?;
                let tier = if p.useless(&self.cfg, now, self.peer_has_wanted_piece(p)) {
                    Tier::Useless
                } else if slow == Some(s) {
                    Tier::Slow
                } else {
                    Tier::Useful
                };
                let serves = next.iter().any(|&piece| p.holds(piece));
                (!only_useless || tier != Tier::Useful)
                    .then(|| (tier, serves, self.drop_score(p, now), p.blocks_recv, s))
            })
            .collect();
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(a.1.cmp(&b.1))
                .then(a.2.total_cmp(&b.2))
                .then(a.3.cmp(&b.3))
                .then(a.4.cmp(&b.4))
        });
        let mut dropped = 0;
        for &(tier, .., s) in ranked.iter().take(n) {
            let Some(slot) = self.peers[s].as_ref().map(|p| p.slot) else {
                continue;
            };
            let why = if tier == Tier::Slow {
                self.note_slow_drop(now);
                DropReason::Slow
            } else {
                DropReason::Replaced
            };
            out.push(Command::Disconnect { peer: slot, why });
            self.remove_peer(s);
            dropped += 1;
        }
        dropped
    }

    /// Whether a connected peer holds every piece, and whether it is fast: it
    /// has shown at least half the reference rate (`rate_ref`) and the slow
    /// floor, or `turnover_fast_enough`. What the engine tells its peer book
    /// when the connection ends, so the next dials go to such peers first.
    pub fn peer_quality(&self, peer: PeerSlot, now: Tick) -> Option<(bool, bool)> {
        let p = self.peers.get(peer.0 as usize)?.as_ref()?;
        let now = now.max(self.now);
        let rate = self.shown_rate(p, now);
        let (_, top) = self.rate_ref(now);
        let fast = p.sampled()
            && (rate >= self.cfg.turnover_fast_enough as f64
                || (rate >= 0.5 * top && rate >= self.cfg.turnover_slow_floor as f64));
        Some((p.seed(), fast))
    }

    /// Peers that are slow under demand, slowest (by `drop_score`) first: past
    /// `turnover_probation`, unchoked, useful, with a saturated rate (or,
    /// never fed long enough to show one, a best shown rate: `unfed_slow`)
    /// below min(`turnover_fast_enough`, max(`turnover_slow_frac` × the
    /// reference rate, min(`turnover_slow_floor`, half the reference rate))),
    /// and not exempt (`turnover_exempt`); at most `turnover_max_share` of the
    /// connected peers. Empty unless turnover is on, the engine's download
    /// limit is not what holds us back (`set_link_bound`), something is
    /// lacking, a reader is throughput-bound and not comfortably ahead
    /// (`well_ahead`), and at least `turnover_min_peers`
    /// sampled peers unchoke us. Computed on demand, never by the fill.
    pub(crate) fn slow_set(&self, now: Tick) -> SmallVec<[usize; 16]> {
        let cfg = &self.cfg;
        let mut out = SmallVec::new();
        if (cfg.turnover_slow_frac <= 0.0 && cfg.turnover_slow_floor == 0)
            || self.link_bound
            || !self.lacking()
            || !self
                .readers
                .iter()
                .any(|r| r.throughput_bound(now) && !self.well_ahead(r))
        {
            return out;
        }
        let (n, top) = self.rate_ref(now);
        if n < (cfg.turnover_min_peers as usize).max(1) {
            return out;
        }
        // The floor holds only below half the reference: when every peer is
        // about as slow (our own link or download limit is the bottleneck),
        // nobody is.
        let floor = (cfg.turnover_slow_floor as f64).min(0.5 * top);
        let thr = (cfg.turnover_slow_frac * top)
            .max(floor)
            .min(cfg.turnover_fast_enough as f64);
        let mut cands: SmallVec<[(f64, usize); 16]> = self
            .peers
            .iter()
            .enumerate()
            .filter_map(|(s, p)| {
                let p = p.as_ref()?;
                let slow = !p.choked
                    && now.saturating_sub(p.joined_at) >= cfg.turnover_probation
                    && match p.sat_rate(cfg) {
                        Some(r) => r < thr,
                        None => self.unfed_slow(p, thr, now),
                    }
                    && !p.useless(cfg, now, self.peer_has_wanted_piece(p));
                slow.then(|| (self.drop_score(p, now), s))
            })
            .collect();
        if cands.is_empty() {
            return out;
        }
        let exempt = self.turnover_exempt();
        cands.retain(|c| !exempt(c.1));
        cands.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let connected = self.peers.iter().flatten().count();
        let most = (cfg.turnover_max_share * connected as f64).ceil() as usize;
        out.extend(cands.into_iter().take(most).map(|c| c.1));
        out
    }

    /// Whether the download is comfortably ahead of reader `r`: the verified
    /// pieces in a row from its position cover `turnover_ahead_secs` of its
    /// consumption, or half its readahead extent if that is less (a small
    /// cache holds no more). A flat-out download reads everything as it
    /// arrives and is never ahead.
    fn well_ahead(&self, r: &Reader) -> bool {
        let secs = self.cfg.turnover_ahead_secs;
        if secs <= 0.0 {
            return false;
        }
        let want = ((secs * r.deadline_rate(&self.cfg)) as u64).min(r.readahead / 2);
        let pl = self.lay.piece_len;
        let span = self.lay.pieces_in(r.pos, r.span.end);
        let mut have = 0u64;
        for p in span.start as usize..span.end as usize {
            if have >= want {
                return true;
            }
            if !self.pver.get(p) {
                return false;
            }
            // The piece the reader is in counts from its position.
            have += pl
                - if p == span.start as usize {
                    r.pos % pl
                } else {
                    0
                };
        }
        // Verified to the end of the file: nothing more to fetch for it.
        true
    }

    /// A peer never kept at depth long enough to show a saturated rate, whose
    /// best shown rate is below the slow threshold `thr`: the fill passes it
    /// over (the slow rule) while a reader is throughput-bound, so it holds a
    /// slot for nothing. Not an unsampled peer: it has shown nothing yet (the
    /// fill holds it back only past its probe, `unproven_ratio`). Its shown rate does not age while it
    /// idles, so a peer that showed more and then ran out of work (a full
    /// cache) is not slow. Off when `turnover_idle_every` is not below
    /// `turnover_every`.
    fn unfed_slow(&self, p: &Peer, thr: f64, now: Tick) -> bool {
        self.cfg.turnover_idle_every < self.cfg.turnover_every
            && p.sampled()
            && self.shown_rate(p, now) < thr
    }

    /// The slow peer that may be dropped now, if any: the slowest once
    /// `turnover_every` has passed since the last slow drop, else the slowest
    /// idle one (no request live: the fill gives it nothing, so its drop
    /// takes nothing from the stream) once `turnover_idle_every` has; both
    /// gaps times 2^`slow_backoff`.
    fn slow_to_drop(&self, now: Tick) -> Option<usize> {
        let shift = self.slow_backoff(now);
        let due = |every: Tick| {
            self.last_slow_drop
                .is_none_or(|t| now >= t.saturating_add(every << shift))
        };
        if due(self.cfg.turnover_every) {
            self.slow_set(now).first().copied()
        } else if due(self.cfg.turnover_idle_every) {
            self.slow_set(now)
                .into_iter()
                .find(|&s| self.peers[s].as_ref().is_some_and(|p| p.live == 0))
        } else {
            None
        }
    }

    /// Peers turnover keeps whatever their rate, as a test on slots: a parole
    /// piece's owner, and the only unchoked, unsnubbed holder of a piece an
    /// active reader still needs (missing, from its position to the end of its
    /// file, or in its index ranges). Dropped, such a peer would be demoted for
    /// minutes, and the reader would stall when it gets there.
    fn turnover_exempt(&self) -> impl Fn(usize) -> bool + '_ {
        let owners: SmallVec<[usize; 8]> = self
            .partials
            .iter()
            .filter_map(|&p| self.parole_owner(p as usize))
            .map(|slot| slot.0 as usize)
            .collect();
        let sole = self.sole_held();
        move |s| {
            owners.contains(&s)
                || self.peers[s].as_ref().is_some_and(|p| {
                    let w = p.has.words();
                    sole.iter().enumerate().any(|(i, &m)| {
                        m & if p.have_all {
                            !0
                        } else {
                            w.get(i).copied().unwrap_or(0)
                        } != 0
                    })
                })
        }
    }

    /// Pieces that active readers still need and exactly one unchoked,
    /// unsnubbed peer holds, as bit words over pieces.
    fn sole_held(&self) -> Vec<u64> {
        let mut want = BitSet::new(self.lay.num_pieces);
        for r in self.readers.iter().filter(|r| r.active()) {
            let span = self.lay.pieces_in(r.pos, r.span.end);
            want.set_range(span.start as usize..span.end as usize, true);
            for ix in &r.index {
                want.set_range(ix.start as usize..ix.end as usize, true);
            }
        }
        let n = want.words().len();
        let (mut once, mut twice) = (vec![0u64; n], vec![0u64; n]);
        for p in self
            .peers
            .iter()
            .flatten()
            .filter(|p| !p.choked && !p.snubbed)
        {
            let w = p.has.words();
            for i in 0..n {
                let b = if p.have_all {
                    !0
                } else {
                    w.get(i).copied().unwrap_or(0)
                };
                twice[i] |= once[i] & b;
                once[i] |= b;
            }
        }
        let (want, ver) = (want.words(), self.pver.words());
        for i in 0..n {
            once[i] &= !twice[i] & want[i] & !ver[i];
        }
        once
    }

    /// The reference rate of the slow verdict: the third-best shown rate
    /// (`shown_rate`) over sampled, unchoked peers (the slowest of them when
    /// fewer), and how many such peers there are.
    fn rate_ref(&self, now: Tick) -> (usize, f64) {
        let mut rates: SmallVec<[f64; 64]> = self
            .peers
            .iter()
            .flatten()
            .filter(|p| p.sampled() && !p.choked)
            .map(|p| self.shown_rate(p, now))
            .collect();
        let n = rates.len();
        if n == 0 {
            return (0, 0.0);
        }
        let k = (REF_RANK - 1).min(n - 1);
        let (_, top, _) = rates.select_nth_unstable_by(k, |a, b| b.total_cmp(a));
        (n, *top)
    }

    /// The best rate a peer has shown: its planning rate, or its saturated
    /// rate if higher.
    fn shown_rate(&self, p: &Peer, now: Tick) -> f64 {
        p.cap_rate(now).max(p.sat_rate(&self.cfg).unwrap_or(0.0))
    }

    /// Drop ranking score: the shown rate, `seed_bonus` times for a seeder.
    fn drop_score(&self, p: &Peer, now: Tick) -> f64 {
        let rate = self.shown_rate(p, now);
        if p.seed() {
            rate * self.cfg.seed_bonus
        } else {
            rate
        }
    }

    /// Doublings of the slow-drop gap. Slow drops that find no new fast peer
    /// (`fast_count` unchanged since the last one) stop paying: once at least
    /// `REF_RANK` peers are fast enough (the reference rate is), each such
    /// drop doubles the gap, up to `MAX_BACKOFF` times; with fewer, turnover
    /// first explores `EXPLORE_DROPS` of them at full pace (a uniformly slow
    /// swarm then settles too). A change in the fast set resets it.
    pub(crate) fn slow_backoff(&self, now: Tick) -> u32 {
        let fast = self.fast_count(now);
        if fast != self.fast_at_drop {
            return 0;
        }
        let free = if fast >= REF_RANK { 0 } else { EXPLORE_DROPS };
        self.slow_unproductive.saturating_sub(free).min(MAX_BACKOFF)
    }

    /// Bookkeeping of a slow drop: pacing and settling.
    fn note_slow_drop(&mut self, now: Tick) {
        let fast = self.fast_count(now);
        self.slow_unproductive = if fast == self.fast_at_drop {
            self.slow_unproductive.saturating_add(1)
        } else {
            0
        };
        self.fast_at_drop = fast;
        self.last_slow_drop = Some(now);
        self.stats.slow_drops += 1;
    }

    /// Sampled, unchoked peers that have shown `turnover_fast_enough`.
    fn fast_count(&self, now: Tick) -> usize {
        let fast = self.cfg.turnover_fast_enough as f64;
        self.peers
            .iter()
            .flatten()
            .filter(|p| p.sampled() && !p.choked && self.shown_rate(p, now) >= fast)
            .count()
    }

    /// The first piece each Paused reader lacks from its position to the end of
    /// its file: what it asks for first when it resumes.
    fn paused_next(&self) -> SmallVec<[usize; 2]> {
        self.readers
            .iter()
            .filter(|r| r.st == RState::Paused)
            .filter_map(|r| {
                let span = self.lay.pieces_in(r.pos, r.span.end);
                (span.start as usize..span.end as usize).find(|&p| !self.pver.get(p))
            })
            .collect()
    }

    /// Some piece is not verified in memory.
    fn lacking(&self) -> bool {
        self.pver.count_ones() < self.lay.num_pieces
    }
}
