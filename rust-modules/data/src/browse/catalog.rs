//! The addon-catalog side of the Library's browse state. the shim exposes its
//! addon catalogs as `Meta.Type` rows carrying `catalogKey`; the Movies/TV Shows header offers
//! them as a Catalogs dropdown instead of upstream's hardcoded LibraryType menu. The state the
//! store needs still lives in [`super::SecState`] (one table, one store), but the catalog's parse,
//! validation, landing and wire filter live here so an upstream merge has one `mod` seam to
//! reconcile instead of a scattering of blocks through the upstream state machine.

use super::*;

/// One catalog the shim advertises as a browsable "Type" entry for a section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogEntry {
    pub key: String,
    pub title: String,
    /// The server marked this catalog as the one the current listing came from.
    pub active: bool,
}

/// A shim catalog row is any `Meta.Type` carrying a non-empty `catalogKey`; ordinary PMS rows
/// omit it and keep the upstream LibraryType menu. The server's `active` flag names the catalog
/// the listing came from; the caller falls back to the first on landing.
pub(super) fn from_meta(meta: &plx_plex::plex::Meta) -> Option<Vec<CatalogEntry>> {
    let catalogs: Vec<CatalogEntry> = meta.types.iter()
        .filter(|kind| !kind.catalog_key.is_empty())
        .map(|kind| {
            let key = kind.catalog_key.clone();
            CatalogEntry {
                title: if kind.title.is_empty() { key.clone() } else { kind.title.clone() },
                key,
                active: kind.active != 0,
            }
        })
        .collect();
    (!catalogs.is_empty()).then_some(catalogs)
}

impl SecState {
    /// A named catalog is a wire filter of both the listing and its directories, so it must ride
    /// every request this state builds.
    pub(super) fn catalog_filter(&self, filters: &mut Vec<(String, String)>) {
        if let Some(catalog) = &self.catalog {
            filters.push(("catalog".into(), catalog.clone()));
        }
    }

    /// A shim section's catalogs replace the upstream LibraryType menu. Keep a choice the server
    /// still advertises; otherwise seat the active one (or the first). `None` (no meta rode
    /// this page) changes nothing; `Some` empty is the server answering with NO catalogues —
    /// every catalog addon off — and clears the list and the choice with it, instead of
    /// keeping the vanished addons' rows until a restart.
    pub(super) fn land_catalogs(&mut self, catalogs: Option<Vec<CatalogEntry>>) {
        let Some(catalogs) = catalogs else { return };
        if catalogs.is_empty() {
            if !self.catalogs.is_empty() || self.catalog.is_some() {
                self.catalogs = Arc::new(Vec::new());
                self.catalog = None;
            }
            return;
        }
        self.catalogs = Arc::new(catalogs);
        self.library_type = LibraryType::Primary;
        if self.catalog.as_ref().is_none_or(|key| !self.catalogs.iter().any(|c| &c.key == key)) {
            self.catalog = self.catalogs.iter()
                .find(|c| c.active)
                .or_else(|| self.catalogs.first())
                .map(|c| c.key.clone());
        }
    }
}

impl BrowseState {
    /// The Catalogs dropdown picks a catalog the server advertised (or `None` to return to its
    /// default). The choice re-queries the listing but keeps its primary metadata type, so
    /// Unwatched, genre and sort still apply: the catalog replaces the upstream LibraryType menu,
    /// not the grid. An un-advertised key is refused without disturbing state.
    pub(super) fn set_catalog(&mut self, key: Option<String>) -> bool {
        let current = self.cur();
        let Some(state) = self.states.get_mut(current) else { return false };
        if state.catalog == key {
            return true;
        }
        if let Some(wanted) = &key {
            if !state.catalogs.iter().any(|catalog| &catalog.key == wanted) {
                return false;
            }
        }
        if state.library_type == LibraryType::Collections {
            state.loaned = None;
        }
        state.catalog = key;
        state.library_type = LibraryType::Primary;
        state.forget_letters();
        state.sorts = Arc::default();
        state.sort_idx = 0;
        state.sort_desc = false;
        state.genre = None;
        state.genres = Arc::default();
        state.genres_done = false;
        state.sort_resolved = true;
        state.genre_resolved = true;
        self.requery();
        true
    }

    /// The installed addon set changed under the catalog-carrying sections
    /// (`BrowseRosterInput::addon_gen` moved between roster syncs; the Settings >
    /// Addons toggle is the press that moves it). The advertised catalogs ride ONLY
    /// the `includeMeta=1` fetch, which a landed sort menu suppresses — so without
    /// this the Movies/TV Catalogs dropdown (and the sort menu) kept listing a
    /// disabled addon's catalogues until a restart asked fresh. Forget each such
    /// section's sort menu (and with it the sort index and the genre filter/list,
    /// which belonged to the old catalogue's menus; the remembered sort/genre
    /// re-restore on the re-discovery fetch, as after a catalog pick) so its next
    /// fetch re-discovers, owe its shelves a fresh read, re-list the open section
    /// in place (its rows stand until the replacement lands, and a choice naming a
    /// vanished catalogue re-seats on the fresh landing), and membership-stale the
    /// rest so their next visit fetches afresh: the `listings_changed` shape, plus
    /// the generation drop below. Sections advertising no catalogues are untouched.
    /// True when anything marked.
    pub(super) fn addon_set_changed(&mut self) -> bool {
        let current = self.cur();
        let mut relist = false;
        // A page out for the re-list was asked under the old set: with the sort
        // menu just forgotten, landing it would re-seat the stale catalogues and
        // sorts and then suppress the owed re-discovery's includeMeta. Unlike
        // `listings_changed` (whose answer cannot change what it re-lists), every
        // branch here drops the in-flight page by generation.
        let mut drop_out = false;
        let mut hit = false;
        for i in 0..self.states.len() {
            if self.states[i].catalogs.is_empty() {
                continue;
            }
            let state = &mut self.states[i];
            state.sorts = Arc::default();
            state.sort_idx = 0;
            state.sort_desc = false;
            state.genre = None;
            state.genres = Arc::default();
            state.genres_done = false;
            if state.hubs.owe_after_addon_change() {
                hit = true;
            }
            if i != current {
                state.membership_changed();
                hit = true;
            } else if state.relist {
                // One is owed already: the one out is dropped, and one more follows it.
                state.relist_again = true;
                drop_out = true;
            } else if state.total >= 0 {
                state.relist = true;
                relist = true;
                drop_out = true;
            } else if state.fetch == SecFetch::Loading {
                // The read out was asked under the old set; drop it and do not let
                // a pre-toggle answer be final.
                state.relist = true;
                state.relist_again = true;
                hit = true;
                drop_out = true;
            }
        }
        if drop_out {
            self.refetch_gen();
        }
        relist || hit
    }
}

/// Seed the server-advertised catalog list the header's dropdown reads, with `shown` seating the
/// catalog in force. The store method exposes this as `seed_catalogs_for_test`.
#[cfg(any(test, feature = "test-support"))]
pub fn seed_for_owner_test(
    state: &mut BrowseState,
    catalogs: Vec<CatalogEntry>,
    shown: Option<&str>,
) {
    plx_base::testlock::assert_held("browse's section table (seed_catalogs_for_test)");
    let cur = state.cur();
    let Some(state) = state.states.get_mut(cur) else { return };
    state.catalogs = Arc::new(catalogs);
    state.catalog = shown.map(str::to_owned);
    state.library_type = LibraryType::Primary;
}
