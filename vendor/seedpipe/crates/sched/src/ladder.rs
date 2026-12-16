//! Stream watchdog ladder (§10), per waiting reader:
//!
//! | waiting | action |
//! |---|---|
//! | > 1 s | widen duplication to all holders of the piece, depth boost for them |
//! | > 3 s | `Discover(Poke::Stall)`, Interested to choked holders |
//! | > 10 s | `Escalate` level 3 (warning log, stall metric) |
//! | > stall_timeout without progress, or > stall_hard_limit | `Fail{StallTimeout}`; the reader is dropped |
//!
//! Progress is a block accepted for the waited piece or the reader's critical
//! range: it restarts the `stall_timeout` clock, so a piece that is still arriving
//! is not failed. `stall_hard_limit` still ends a wait that crawls.

use seedpipe_types::{PeerSlot, SlabBudget, Tick};
use smallvec::SmallVec;

use crate::Scheduler;
use crate::api::{Command, Poke, StallCause, StreamError};

impl Scheduler {
    pub(crate) fn reader_timers(
        &mut self,
        now: Tick,
        _budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        self.expire_lingering(now, out);
        // A seek window ran out: narrow the widened critical range back to
        // `critical_bytes`, as the rescue policy already has. A read-ahead
        // gate's hold ran out: open the readahead.
        let (link, link_max) = (self.dl_peak.1, self.link_max);
        if self.readers.iter().any(|r| {
            (r.seek_wide && !r.after_seek(now, &self.cfg))
                || (r.gated && r.gate_end(now, &self.cfg, link, link_max) == u64::MAX)
        }) {
            self.replan(now, out);
        }
        let mut failed: SmallVec<[usize; 4]> = SmallVec::new();
        let mut boost = false;
        for ri in 0..self.readers.len() {
            let Some((piece, _)) = self.readers[ri].waiting else {
                continue;
            };
            while now >= self.readers[ri].next_ladder_due(&self.cfg) {
                self.readers[ri].ladder += 1;
                let level = self.readers[ri].ladder;
                let reader = self.readers[ri].id;
                let p = piece.usize();
                match level {
                    1 => {
                        out.push(Command::Escalate { reader, level });
                        boost = true;
                    }
                    2 => {
                        out.push(Command::Escalate { reader, level });
                        out.push(Command::Discover(Poke::Stall));
                        for pr in self.peers.iter_mut().flatten() {
                            if pr.choked && pr.holds(p) {
                                pr.interested = true;
                                out.push(Command::Interest {
                                    peer: pr.slot,
                                    on: true,
                                });
                            }
                        }
                    }
                    3 => out.push(Command::Escalate { reader, level }),
                    _ => {
                        let peers = self.peers.iter().flatten().count() as u32;
                        let holders =
                            self.peers.iter().flatten().filter(|pr| pr.holds(p)).count() as u32;
                        let cause = if now < self.readers[ri].stalled_at(&self.cfg) {
                            StallCause::HardLimit
                        } else if holders == 0 {
                            StallCause::NoHolder
                        } else {
                            StallCause::NoProgress
                        };
                        out.push(Command::Fail {
                            reader,
                            err: StreamError::StallTimeout {
                                holders,
                                peers,
                                cause,
                            },
                        });
                        failed.push(ri);
                        break;
                    }
                }
            }
        }
        if !failed.is_empty() {
            for &ri in failed.iter().rev() {
                self.readers.remove(ri);
            }
            self.clear_boosts();
            self.replan(now, out);
            self.sweep_unwanted(now, out);
        } else if boost {
            self.clear_boosts();
            self.dirty_all = true;
        }
    }

    /// Number of connected peers holding a piece (for diagnostics).
    #[allow(dead_code)]
    pub(crate) fn holders(&self, p: usize) -> SmallVec<[PeerSlot; 8]> {
        self.peers
            .iter()
            .flatten()
            .filter(|pr| pr.holds(p))
            .map(|pr| pr.slot)
            .collect()
    }
}
