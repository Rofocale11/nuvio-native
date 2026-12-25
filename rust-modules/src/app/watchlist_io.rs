//! **The Watchlist's I/O seam, answered by the shim's My List** (Fork Nuvio).
//!
//! Upstream's Watchlist page is built over the plex.tv Watchlist
//! (`discover.provider.plex.tv/library/sections/watchlist/all`). This fork has no plex.tv
//! credential: its list is the Nuvio account's saved library, fetched through `sync_pull_library`
//! and exposed by the in-process PMS shim. This module is the whole translation, in the shim's
//! terms:
//!
//! * **Identity.** A My List title's portable catalog id is the shim's numeric `ratingKey`,
//!   encoded as `NVIO` + the key in the same 12 bytes a discover id uses
//!   (`docs/nuvio/ID-MANAGEMENT.md`). Home, Detail and the Watchlist all derive the same value,
//!   so one membership answer serves all three.
//! * **Rows.** `page` reads the account's saved library through the shim and states each title as
//!   a `WatchItem`. The page's row state is "matched on the shim": `find` answers every title as
//!   held by it, so a tile is playable and opens the shim-backed Detail rather than a discover
//!   catalog page. `find` also lends each held copy its entry's UltraBlur corners (the derivation
//!   the shim stamps on the title's row), which key the page ground while its tile is focused.
//! * **Writes.** `write` maps the 12-byte id back to the key and calls the shim's own save/remove,
//!   the same path `/library/metadata/{rk}` takes.
//!
//! This adapts the old fork's `MyListIo` to this tree's Sans-IO job design: the store captures a
//! [`Snapshot`] of roster/reachability facts and hands it to the worker, and the profile identity
//! arrives as a `WatchlistInput` instead of being captured by the IO. Nothing here reaches
//! plex.tv. A signed-out account has no list, exactly as the page's "unavailable" read-out says.
use std::collections::HashMap;
use std::sync::Arc;

use plx_data::stores::watchlist_job::Snapshot;
use plx_data::watchlist::ledger::Intent;
use plx_data::watchlist::model::Reach;
use plx_data::watchlist::{WatchlistAuth, WatchlistIo};
use plx_plex::plex::watchlist::{WatchItem, WatchKind, WatchPage, WatchlistError};
use plx_plex::plex::{GuidKind, GuidLookupError, GuidMatch, ServerId};

use super::nuvio;

/// The shim, when this boot has one. Host tests construct stores with no shim; they then behave as
/// a signed-out account (the read-out, not a panic).
fn shim() -> Option<Arc<plx_pmsshim::shim_pms::Shim>> {
    nuvio::handle().map(|h| h.shim.clone())
}

/// Canonical 12-byte catalog id for a Watchlist subject: a shim ratingKey that names
/// a title opened in both its catalog and synthetic forms maps to the one key the
/// Watchlist row and every Detail disc agree on. Discover ids and host tests with no
/// shim pass through unchanged.
pub(crate) fn canonical_hex(hex: [u8; 12]) -> [u8; 12] {
    let Some(key) = plx_plex::plex::rating_key_of_hex(&hex) else { return hex };
    let Some(shim) = shim() else { return hex };
    plx_plex::plex::hex_of_rating_key(shim.watchlist_rating_key(key))
}

fn shim_server() -> Option<ServerId> {
    plx_plex::plex::id_of_machine(plx_pmsshim::MACHINE_ID)
}

fn kind_of(entry: &plx_pmsshim::shim_pms::MyListEntry) -> WatchKind {
    if entry.type_ == "series" {
        WatchKind::Show
    } else {
        WatchKind::Movie
    }
}

fn guid_of(hex: &[u8; 12], kind: WatchKind) -> String {
    let tail = plx_data::watchlist::encode_hex(hex);
    match kind {
        WatchKind::Show => format!("plex://show/{tail}"),
        _ => format!("plex://movie/{tail}"),
    }
}

fn item_of(entry: &plx_pmsshim::shim_pms::MyListEntry) -> WatchItem {
    let hex = plx_plex::plex::hex_of_rating_key(entry.rating_key);
    let kind = kind_of(entry);
    WatchItem {
        hex: plx_data::watchlist::encode_hex(&hex),
        guid: guid_of(&hex, kind),
        kind: Some(kind),
        title: Some(entry.title.clone()),
        title_sort: Some(entry.title.clone()),
        year: entry.year,
        added_at: None,
        originally_available: entry.release.clone(),
        rating: entry.rating,
        summary: None,
        thumb: Some(entry.thumb.clone()),
    }
}

/// Each entry's UltraBlur corners, keyed by its ratingKey: the same derivation the shim
/// stamps on the title's row (`plx_pmsshim::shim_pms::blur_corners` over the entry's poster
/// proxy URL, which is the `poster_url` the row's own envelope seeds from). This is what the
/// Watchlist page's ground keys on while a tile is focused; without it every match answered
/// `blur: None` and the page stayed on the flat surface.
fn entry_blur(entries: &[plx_pmsshim::shim_pms::MyListEntry]) -> HashMap<i64, [[f32; 3]; 4]> {
    entries
        .iter()
        .map(|e| (e.rating_key, plx_pmsshim::shim_pms::blur_corners(&e.thumb)))
        .collect()
}

fn error_of(e: plx_stremio::model::Error) -> WatchlistError {
    match e {
        plx_stremio::model::Error::Status(401) => WatchlistError::Unauthorized,
        plx_stremio::model::Error::Status(404) => WatchlistError::NotFound,
        plx_stremio::model::Error::Status(code) => WatchlistError::Other(code),
        _ => WatchlistError::Transport,
    }
}

/// The production seam for this fork: `WatchlistIo`'s storage and `find` are the shim's, not a
/// plex.tv account's. The captured snapshot still answers the reachability/generation questions.
pub(crate) struct MyListIo {
    input: Snapshot,
}

impl MyListIo {
    pub(crate) fn new(input: Snapshot) -> Self {
        Self { input }
    }
}

impl Reach for MyListIo {
    fn reachable(&self, server: ServerId) -> bool {
        shim_server() == Some(server) && shim().is_some()
    }
    fn roster(&self) -> Vec<ServerId> {
        shim_server().into_iter().collect()
    }
    fn copy_rank(&self, server: ServerId) -> u8 {
        if shim_server() == Some(server) {
            0
        } else {
            2
        }
    }
}

impl WatchlistIo for MyListIo {
    fn page(
        &self,
        _: &WatchlistAuth,
        start: u32,
        size: u32,
        _: Option<&str>,
    ) -> Result<WatchPage, WatchlistError> {
        let shim = shim().ok_or(WatchlistError::Unauthorized)?;
        if !shim.account.signed_in() {
            return Err(WatchlistError::Unauthorized);
        }
        // The account cache is refreshed on page 0 only, as a real provider's first page is.
        let entries = shim.my_list_entries(start == 0).map_err(error_of)?;
        let total = u32::try_from(entries.len()).unwrap_or(u32::MAX);
        let items: Vec<WatchItem> = entries
            .iter()
            .skip(start as usize)
            .take(size as usize)
            .map(item_of)
            .collect();
        Ok(WatchPage {
            start,
            total: Some(total),
            raw: u32::try_from(items.len()).unwrap_or(0),
            items,
            etag: None,
        })
    }

    fn released(&self, _: &WatchlistAuth) -> Result<Vec<WatchItem>, WatchlistError> {
        let shim = shim().ok_or(WatchlistError::Unauthorized)?;
        if !shim.account.signed_in() {
            return Err(WatchlistError::Unauthorized);
        }
        let entries = shim.my_list_entries(false).map_err(error_of)?;
        let today = self.today();
        Ok(entries
            .iter()
            .filter(|e| match (&e.release, &today) {
                (None, _) => true,
                (Some(_), None) => true,
                (Some(release), Some(today)) => release.as_str() <= today.as_str(),
            })
            .map(|e| {
                let hex = plx_plex::plex::hex_of_rating_key(e.rating_key);
                let kind = kind_of(e);
                WatchItem {
                    hex: plx_data::watchlist::encode_hex(&hex),
                    guid: guid_of(&hex, kind),
                    kind: Some(kind),
                    ..WatchItem::default()
                }
            })
            .collect())
    }

    fn write(&self, _: &WatchlistAuth, hex: &str, intent: Intent) -> Result<(), WatchlistError> {
        let shim = shim().ok_or(WatchlistError::Unauthorized)?;
        let bytes = plx_data::watchlist::decode_hex(hex).ok_or(WatchlistError::BadRequest)?;
        let key = plx_plex::plex::rating_key_of_hex(&bytes).ok_or(WatchlistError::BadRequest)?;
        shim.set_my_list_saved(key, matches!(intent, Intent::Add))
            .map_err(error_of)
    }

    fn find(
        &self,
        server: ServerId,
        _: GuidKind,
        guids: &[String],
    ) -> Result<Vec<GuidMatch>, GuidLookupError> {
        if shim_server() != Some(server) {
            return Ok(Vec::new());
        }
        // The held copy's ground colours (see `entry_blur`): read from the account cache the
        // way `page` reads it, so a title the list does not currently hold lends no colours
        // and its tile keeps the flat ground, exactly as an upstream row with no envelope.
        let blur_by_key = shim()
            .and_then(|s| s.my_list_entries(false).ok())
            .map(|entries| entry_blur(&entries))
            .unwrap_or_default();
        let mut found = Vec::new();
        for guid in guids {
            let tail = guid
                .strip_prefix("plex://movie/")
                .or_else(|| guid.strip_prefix("plex://show/"));
            let Some(hex) = tail.and_then(plx_data::watchlist::decode_hex) else {
                continue;
            };
            let Some(key) = plx_plex::plex::rating_key_of_hex(&hex) else {
                continue;
            };
            found.push(GuidMatch {
                guid: guid.clone(),
                rating_key: key.to_string(),
                library_section_id: None,
                blur: blur_by_key.get(&key).copied(),
                facts: Default::default(),
            });
        }
        Ok(found)
    }

    fn roster_gen(&self) -> u32 {
        self.input.roster_gen
    }
    fn facts_gen(&self) -> u32 {
        self.input.facts_gen
    }
    fn today(&self) -> Option<String> {
        self.input.today.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shim_key_is_the_watchlist_identity() {
        let key = 10_069i64;
        let hex = plx_plex::plex::hex_of_rating_key(key);
        assert_eq!(plx_plex::plex::rating_key_of_hex(&hex), Some(key));
        assert_eq!(
            guid_of(&hex, WatchKind::Movie),
            "plex://movie/4e56494f0000000000002755"
        );
        assert_eq!(
            guid_of(&hex, WatchKind::Show),
            "plex://show/4e56494f0000000000002755"
        );
        let back = plx_data::watchlist::decode_hex(&guid_of(&hex, WatchKind::Movie)[13..])
            .expect("decodes");
        assert_eq!(back, hex);
    }

    /// The match lends the held copy its UltraBlur corners from the entry's poster — the
    /// colours its shim row stamps — so the Watchlist ground can key on the focused tile.
    #[test]
    fn entry_blur_keys_each_titles_corners_by_its_rating_key() {
        let entry = plx_pmsshim::shim_pms::MyListEntry {
            rating_key: 10_069,
            type_: "movie".into(),
            id: "tmdb:603".into(),
            title: "T".into(),
            year: None,
            release: None,
            rating: None,
            thumb: "https://addon/poster.jpg".into(),
        };
        let blur = entry_blur(std::slice::from_ref(&entry));
        assert_eq!(
            blur.get(&10_069).copied(),
            Some(plx_pmsshim::shim_pms::blur_corners("https://addon/poster.jpg")),
        );
        assert_eq!(blur.get(&42), None, "a title the list does not hold lends no colours");
    }

    #[test]
    fn an_empty_guid_or_foreign_hex_finds_nothing() {
        assert_eq!(plx_plex::plex::rating_key_of_hex(&[0u8; 12]), None);
        assert_eq!(plx_data::watchlist::decode_hex("not-a-catalog-id"), None);
    }

    #[test]
    fn kind_maps_series_to_show() {
        let entry = plx_pmsshim::shim_pms::MyListEntry {
            rating_key: 1,
            type_: "series".into(),
            id: "tt1".into(),
            title: "T".into(),
            year: None,
            release: None,
            rating: None,
            thumb: String::new(),
        };
        assert_eq!(kind_of(&entry), WatchKind::Show);
        assert_eq!(item_of(&entry).kind, Some(WatchKind::Show));
        assert!(item_of(&entry).guid.starts_with("plex://show/"));
    }
}

#[cfg(test)]
mod io_contract_tests {
    use super::*;
    use plx_data::stores::watchlist_job::SnapshotData;

    fn io() -> MyListIo {
        MyListIo::new(SnapshotData::default().into())
    }

    fn auth() -> WatchlistAuth {
        WatchlistAuth {
            client_id: "cid".into(),
            credential: "cred".into(),
            user: Default::default(),
            generation: 1,
        }
    }

    #[test]
    fn without_a_shim_every_list_operation_is_unauthorized() {
        if shim().is_some() {
            return; // another test in this process booted a shim
        }
        let io = io();
        let auth = auth();
        assert!(matches!(io.page(&auth, 0, 10, None), Err(WatchlistError::Unauthorized)));
        assert!(matches!(io.released(&auth), Err(WatchlistError::Unauthorized)));
        let hex = plx_data::watchlist::encode_hex(&plx_plex::plex::hex_of_rating_key(42));
        assert!(matches!(io.write(&auth, &hex, Intent::Add), Err(WatchlistError::Unauthorized)));
        assert!(io.find(ServerId::default(), GuidKind::Movie, &["plex://movie/x".into()]).unwrap().is_empty());
    }

    #[test]
    fn error_codes_map_to_the_watchlist_error_vocabulary() {
        assert!(matches!(error_of(plx_stremio::model::Error::Status(401)), WatchlistError::Unauthorized));
        assert!(matches!(error_of(plx_stremio::model::Error::Status(404)), WatchlistError::NotFound));
        assert!(matches!(error_of(plx_stremio::model::Error::Status(503)), WatchlistError::Other(503)));
        assert!(matches!(error_of(plx_stremio::model::Error::Network), WatchlistError::Transport));
        assert!(matches!(error_of(plx_stremio::model::Error::Parse("x".into())), WatchlistError::Transport));
    }

    #[test]
    fn reachability_names_only_the_shim_server() {
        if shim().is_some() {
            return;
        }
        let io = io();
        let foreign = ServerId::default();
        assert!(!io.reachable(foreign));
        assert!(io.roster().is_empty());
        assert_eq!(io.copy_rank(foreign), 2);
        assert_eq!(io.roster_gen(), 0);
        assert_eq!(io.facts_gen(), 0);
        assert_eq!(io.today(), None);
    }

    #[test]
    fn canonical_hex_passes_through_without_a_shim() {
        if shim().is_some() {
            return;
        }
        let hex = plx_plex::plex::hex_of_rating_key(1234);
        assert_eq!(canonical_hex(hex), hex);
    }
}
