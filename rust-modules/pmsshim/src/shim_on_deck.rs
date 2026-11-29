//! Which episode a show's `OnDeck` row names.
//!
//! A real PMS answers `GET /library/metadata/{show}?includeOnDeck=1` with the one episode it
//! considers next. The shim has no server scan, but it has the durable watch table and the addon's
//! episode list — both already read on the detail path. This module is the pure choice between
//! them; it starts no work and performs no IO, so the detail read stays on its latency budget.

use crate::shim_store::{Watch, WatchState};
use plx_stremio::model::Video;

/// One episode in the show's stable (season, episode) order, with the ratingKey the shim issued
/// for it. The caller builds this from `episodes_of` and `Shim::episode_key`.
pub struct Candidate<'a> {
    pub season: u32,
    pub episode: u32,
    pub rating_key: i64,
    pub video: &'a Video,
}

/// The next episode to publish, or `None` when the show has not been started here.
///
/// A saved resume point wins: it is the episode the viewer actually left, and it is what Continue
/// Watching already draws. Otherwise take the first unwatched episode after the last watched one,
/// so finishing episode 2 selects 3 rather than going back to 1. A show with no watch record has no
/// on-deck answer; the client's own "start at the first episode" fallback is the right one there.
pub fn pick<'a>(candidates: &[Candidate<'a>], watch: &WatchState) -> Option<(u32, u32, &'a Video)> {
    if candidates.is_empty() {
        return None;
    }
    for (key, _, _) in watch.in_progress() {
        if let Some(c) = candidates.iter().find(|c| c.rating_key == key) {
            return Some((c.season, c.episode, c.video));
        }
    }
    let watched = |w: Watch| w.view_count > 0;
    let last_watched = candidates
        .iter()
        .rposition(|c| watched(watch.get(c.rating_key)))?;
    candidates
        .iter()
        .skip(last_watched + 1)
        .find(|c| !watched(watch.get(c.rating_key)))
        .or_else(|| candidates.iter().find(|c| !watched(watch.get(c.rating_key))))
        .map(|c| (c.season, c.episode, c.video))
}
