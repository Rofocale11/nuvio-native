//! Perform a pick from the player's Streams (`…` → Streams → addon → stream).
//!
//! the shim write is HTTP and MUST NOT run on the frame thread. The Detail
//! picker already sends `NuvioReq::Select` as a typed effect; the player's `…` menu used to call
//! `client.nuvio_select()` inline in `apply_more_action`, blocking up to 25 s (`net::API`) with
//! the HUD frozen. The call now runs on an application worker and its answer returns through a
//! small mailbox that the frame pump drains, where the fresh resolve is still performed.
//!
//! Kept in a fork-owned file so `app/playback.rs` carries only one marked arm and an upstream
//! merge never has to reconcile this logic.
//!
//! The one-pick slot (`PENDING`) is generation-stamped and freed by its own
//! worker right after it pushes the result; the drain never clears it (a
//! newer pick may already hold the slot by the time an older result drains).
//! A worker that dies before pushing is freed by the drain's stale release
//! after 30 s, so no failure path can wedge every later pick.

use plx_base::eventlog::log;
use std::sync::Mutex;

struct PickResult {
    ok: bool,
    rk: String,
    index: usize,
}

static RESULTS: Mutex<Vec<PickResult>> = Mutex::new(Vec::new());
static PENDING: Mutex<PendingPick> = Mutex::new(PendingPick { generation: 0, started_us: None });

/// How long a pick may sit unanswered before `drain_pick_results` declares
/// its worker dead and frees the slot anyway (microseconds on
/// `plx_base::clock::vclock_us`, the differenced-stamp clock for off-step
/// code — the wall gate forbids the std spellings under `app/`). The select
/// write itself is bounded well under this; 30 s is the wedge backstop, not
/// the expected path.
const STALE_PICK_US: u64 = 30_000_000;

/// The one in-flight pick slot. `generation` is bumped by every claim, so a
/// completion can free only its OWN pick: a worker whose pick was declared
/// stale and superseded finishes late, and its release must not free the
/// newer pick that now holds the slot. All transitions happen under this
/// mutex, which is what makes claim / release / stale-release atomic
/// against each other (the frame thread claims and stale-releases; the
/// worker releases).
struct PendingPick {
    generation: u64,
    started_us: Option<u64>,
}

impl PendingPick {
    /// Take the slot, returning this pick's generation. `None` while a pick
    /// is already in flight.
    fn claim(&mut self, now_us: u64) -> Option<u64> {
        if self.started_us.is_some() {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        self.started_us = Some(now_us);
        Some(self.generation)
    }

    /// Free the slot iff it still holds `generation`'s pick. A late worker
    /// finishing a superseded pick releases nothing.
    fn release(&mut self, generation: u64) {
        if self.started_us.is_some() && self.generation == generation {
            self.started_us = None;
        }
    }

    /// Free the slot iff its pick has been unanswered for `STALE_PICK_US`.
    /// Returns true when a stale pick was actually freed.
    fn release_stale(&mut self, now_us: u64) -> bool {
        match self.started_us {
            Some(started) if pending_is_stale(started, now_us) => {
                self.started_us = None;
                true
            }
            _ => false,
        }
    }

    #[cfg(test)]
    fn is_pending(&self) -> bool {
        self.started_us.is_some()
    }
}

fn pending_is_stale(started_us: u64, now_us: u64) -> bool {
    now_us.saturating_sub(started_us) >= STALE_PICK_US
}

fn claim_pending(now_us: u64) -> Option<u64> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).claim(now_us)
}

fn release_pending(generation: u64) {
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).release(generation);
}

fn release_stale_pending(now_us: u64) -> bool {
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).release_stale(now_us)
}

/// Push one answered pick. A poisoned lock is recovered (`into_inner`), not
/// skipped: the old `if let Ok` dropped the result on the floor while the
/// drain still waited for a result that would never be seen.
fn push_into(results: &Mutex<Vec<PickResult>>, result: PickResult) {
    results.lock().unwrap_or_else(|e| e.into_inner()).push(result);
}

fn push_result(result: PickResult) {
    push_into(&RESULTS, result);
}

/// Commit `index` on the playing item's shim, then restart its playback at the same position.
/// The HTTP half leaves this function on a worker; the reload happens in `drain_pick_results`.
pub(crate) fn apply_stream_pick(
    ps: &mut plx_media::route::PlaybackSession,
    _pa: &mut plx_media::player::adapter::PlayerAdapter,
    _bridge: &mut super::bridge::Bridge,
    _present: &mut plx_machine::present::Present,
    index: usize,
) {
    let sid = plx_media::route::cur_sid(ps);
    let rk = plx_media::route::cur_rk(ps);
    let Some(client) = plx_plex::plex::client_for(sid) else {
        log("nuvio: stream pick refused — no server for the playing item");
        return;
    };
    if !client.is_nuvio() {
        return;
    }
    let Some(generation) = claim_pending(plx_base::clock::vclock_us()) else {
        log("nuvio: stream pick refused — a pick is already in flight");
        return;
    };
    let k = rk.clone();
    plx_base::eventlog::log("nuvio: stream pick on worker");
    let queued = plx_base::task::spawn("nuvio-stream-pick", move || {
        let ok = client.nuvio_select(&k, index);
        // Push first, then free the slot (generation-gated): the result is
        // visible to the drain before any newer pick can be claimed, and
        // this worker can never free a newer pick's slot. If `nuvio_select`
        // panics instead, neither runs and the drain's stale release frees
        // the slot after the window — see `drain_pick_results`.
        push_result(PickResult { ok, rk: k, index });
        release_pending(generation);
        plx_machine::present::wake_from_worker();
    });
    if queued.is_none() {
        release_pending(generation);
        log("nuvio: stream pick refused — no worker thread available");
    }
}

/// Frame pump: apply a worker's answered pick. No IO here — only a mutex drain and the same
/// route reload the old inline path performed. A result for an item that is no longer playing is
/// dropped, so leaving the player mid-request cannot start playback again.
pub(crate) fn drain_pick_results(
    ps: &mut plx_media::route::PlaybackSession,
    pa: &mut plx_media::player::adapter::PlayerAdapter,
    bridge: &mut super::bridge::Bridge,
    present: &mut plx_machine::present::Present,
) {
    let results: Vec<PickResult> = {
        let mut results = RESULTS.lock().unwrap_or_else(|e| e.into_inner());
        results.drain(..).collect()
    };
    if results.is_empty() {
        // No answer yet. A worker that died before pushing (a panic in the
        // select, say) frees nothing on its own, so a pick older than the
        // stale window is released here: without this the slot stayed taken
        // forever and every later pick was refused. A fresh pick is left
        // alone, and a released stale worker that finishes late pushes its
        // result anyway — its generation-gated release then frees nothing,
        // and the drain below applies the (already-written) select only if
        // its item is still playing.
        if release_stale_pending(plx_base::clock::vclock_us()) {
            log("nuvio: stream pick abandoned — no worker answer within 30s; the slot is free again");
        }
        return;
    }
    // The worker released the slot right after pushing its result
    // (generation-gated), so the drain must NOT clear it here: between the
    // push and this drain a newer pick may already hold the slot — picks
    // are claimed on this same thread in `clock_and_press`, after this
    // frame's drain, so a blind clear here would free that newer pick
    // while its worker is still running.
    let playing = plx_media::route::cur_rk(ps);
    for result in results {
        if result.rk != playing {
            log(&format!("nuvio: stream pick {} for {} ignored — item no longer playing",
                result.index, result.rk));
            continue;
        }
        if !result.ok {
            log(&format!("nuvio: stream pick {} for {} refused by the shim",
                result.index, result.rk));
            continue;
        }
        // The old fork's `SetStream` did exactly this: the shim has already rewritten the item's
        // `Media[]` so the chosen stream is first, and a real stop + fresh resolve is what makes
        // the NEW file play. A routing policy (quality ladder) would be the wrong tool here —
        // there is no cap to move, the stream IS the quality.
        if super::playback::retry_failed_playback(
            ps,
            pa,
            bridge.metadata_mut(),
            plx_media::player::RetryOverrides { direct_play: None, version: None, origin: plx_media::player::report::AttemptOrigin::QualityChange },
        ) {
            present.note_in_scope(
                plx_machine::present::Scope::Page,
                plx_machine::present::PresentEvent::Damage(plx_machine::present::Provenance::Input),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// The stale backstop, on a local slot (the logic the statics delegate
    /// to): a fresh pick survives a drain, a pick past the window is freed
    /// even with no result ever arriving, and a superseded worker finishing
    /// late cannot free the newer pick that holds the slot.
    #[test]
    fn stale_pending_release_frees_the_slot_only_after_the_window() {
        let mut pending = PendingPick { generation: 0, started_us: None };
        let started = 1_000_000_000;
        let first = pending.claim(started).expect("first pick claims the slot");
        assert!(pending.is_pending());
        assert_eq!(pending.claim(started), None, "a second pick is refused while one is in flight");
        assert!(!pending.release_stale(started + STALE_PICK_US - 1), "a fresh pick is left alone");
        assert!(pending.is_pending());
        assert!(pending.release_stale(started + STALE_PICK_US), "an unanswered pick past the window is freed");
        assert!(!pending.is_pending());

        // The freed pick's worker finishes late, after a newer pick claimed
        // the slot: its generation-gated release frees nothing.
        let second = pending.claim(started + STALE_PICK_US).expect("the freed slot claims again");
        assert_ne!(first, second);
        pending.release(first);
        assert!(pending.is_pending(), "a late completion must not free the newer pick");
        assert_eq!(pending.claim(started + STALE_PICK_US), None);
        pending.release(second);
        assert!(!pending.is_pending(), "the owning worker frees its own pick");
    }

    #[test]
    fn the_one_pick_slot_is_global_and_generation_gated() {
        let _g = plx_base::testlock::serial();
        let _ = release_stale_pending(u64::MAX);
        let first = claim_pending(1_000).expect("slot is free");
        assert_eq!(claim_pending(1_001), None, "a second pick is refused while one is in flight");
        release_pending(first.wrapping_add(1));
        assert_eq!(claim_pending(1_002), None, "a late worker cannot free a newer pick's slot");
        assert!(!release_stale_pending(1_000 + STALE_PICK_US - 1));
        assert!(release_stale_pending(1_000 + STALE_PICK_US), "the stale backstop frees the slot");
        let second = claim_pending(2_000).expect("the freed slot claims again");
        release_pending(second);
        assert!(claim_pending(2_001).is_some());
        let _ = release_stale_pending(u64::MAX);
    }

    #[test]
    fn results_wait_for_the_drain_and_keep_their_item_and_index() {
        let _g = plx_base::testlock::serial();
        RESULTS.lock().unwrap_or_else(|e| e.into_inner()).clear();
        push_result(PickResult { ok: true, rk: "rk-9".into(), index: 4 });
        push_result(PickResult { ok: false, rk: "rk-9".into(), index: 5 });
        {
            let mut results = RESULTS.lock().unwrap_or_else(|e| e.into_inner());
            let drained: Vec<_> = results.drain(..).collect();
            assert_eq!(drained.len(), 2);
            assert!(drained[0].ok && drained[0].rk == "rk-9" && drained[0].index == 4);
            assert!(!drained[1].ok && drained[1].index == 5);
        }
    }

    /// The push half of the wedge: a worker panicking while holding the
    /// results lock poisons it, and the next push must recover the lock and
    /// land its result instead of dropping it (the old `if let Ok`).
    #[test]
    fn push_into_recovers_a_poisoned_results_lock() {
        let results = Arc::new(Mutex::new(Vec::new()));
        let held = Arc::clone(&results);
        let crashed = std::thread::spawn(move || {
            let _guard = held.lock().unwrap();
            panic!("poison the results lock");
        })
        .join();
        assert!(crashed.is_err());
        push_into(&results, PickResult { ok: true, rk: "rk-1".into(), index: 3 });
        let results = results.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(results.len(), 1, "the answered pick landed despite the poison");
        assert!(results[0].ok);
        assert_eq!(results[0].rk, "rk-1");
        assert_eq!(results[0].index, 3);
    }
}
