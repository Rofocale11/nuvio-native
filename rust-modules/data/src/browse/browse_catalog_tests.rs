// the client half of the Movies/TV Shows Catalogs dropdown — parsing the shim's
// `Meta.Type` catalog rows, selection, and the wire filter a selection puts on every request.

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::super::catalog::from_meta;
    use super::super::test_support::loopback_page_source;
    use crate::stores::browse::{LibraryWork, QueryEdit, SectionAddress};

    fn catalog(key: &str, title: &str, active: bool) -> CatalogEntry {
        CatalogEntry { key: key.into(), title: title.into(), active }
    }

    fn sort() -> SortEntry {
        SortEntry {
            key: "addedAt".into(), desc_key: String::new(), title: "Date Added".into(),
            default_desc: true,
        }
    }

    fn input_with_gen<'a>(
        keys: &'a ClientKeys,
        session: &'a plx_plex::plex::session::Session,
        addon_gen: Option<u64>,
    ) -> BrowseRosterInput<'a> {
        BrowseRosterInput { addon_gen, tenure: 0, keys, session, visible_generation: 0,
            settled: false, profile_key: "p",
            seat: &plx_plex::plex::session::Seat::Unseated,
            live_tv_channels: 0, live_tv_source: None }
    }

    #[test]
    fn catalogs_are_parsed_only_from_meta_rows_carrying_a_catalog_key() {
        let body = r#"{"MediaContainer":{"Meta":{"Type":[
            {"key":"/library/sections/1/all","type":"movie","title":"movie","active":true,"Sort":[]},
            {"key":"/library/sections/1/all?catalog=cine%2Ftop","type":"movie","catalogKey":"cine/top","title":"Popular","active":true,"Sort":[]},
            {"key":"/library/sections/1/all?catalog=cine%2Fimdb","type":"movie","catalogKey":"cine/imdb","Sort":[]}
        ]}}}"#;
        let env: plx_plex::plex::Envelope = serde_json::from_str(body).expect("a parseable container");
        let meta = env.media_container.meta.as_ref().expect("Meta");
        assert_eq!(meta.types[0].type_id, "movie", "the wire `type` is the string field");
        assert_eq!(meta.types[0].catalog_key, "", "an ordinary PMS row has no catalog key");
        assert_eq!(from_meta(meta), Some(vec![
            catalog("cine/top", "Popular", true),
            catalog("cine/imdb", "cine/imdb", false),
        ]), "only catalogKey rows, with an empty title falling back to the key");

        let legacy: plx_plex::plex::Envelope =
            serde_json::from_str(r#"{"MediaContainer":{"Meta":{"Type":[{"type":"movie","active":true}]}}}"#)
                .expect("a legacy container");
        assert_eq!(from_meta(legacy.media_container.meta.as_ref().unwrap()), None,
            "a real PMS advertises no catalogs, so the upstream LibraryType menu stays in force");
    }

    #[test]
    fn an_unadvertised_catalog_is_refused_and_none_resets_the_choice() {
        let _guard = plx_base::testlock::serial();
        let mut state = BrowseState::default();
        seed_two_source_table_for_owner_test(&mut state);
        let adapter = Arc::new(BrowseAdapter::default());
        state.set_cur(1);
        let target = SectionAddress {
            epoch: state.table_epoch(), sid: state.section_sid(1).unwrap(), section: 2,
        };
        seed_catalogs_for_owner_test(&mut state,
            vec![catalog("cine/top", "Popular", true), catalog("cine/imdb", "Top Rated", false)],
            Some("cine/top"));

        let commit = |state: &mut BrowseState, key| state.addressed_with_adapter(&adapter, target,
            LibraryWork::Commit { select: false, choice: false, query: Some(QueryEdit::Catalog(key)) },
            &ClientKeys::default(), &mut Vec::new());

        assert!(!commit(&mut state, Some("not/advertised".into())), "the server did not offer it");
        assert_eq!(state.states()[1].catalog.as_deref(), Some("cine/top"), "a refused choice changes nothing");
        assert!(commit(&mut state, Some("cine/imdb".into())));
        assert_eq!(state.states()[1].catalog.as_deref(), Some("cine/imdb"));
        assert_eq!(state.states()[1].library_type, LibraryType::Primary, "a catalog keeps the primary listing");
        assert!(commit(&mut state, None));
        assert_eq!(state.states()[1].catalog, None, "None resets to the server's default");
    }

    #[test]
    fn a_named_catalog_survives_sort_and_genre_edits_and_rides_every_request() {
        let _guard = plx_base::testlock::serial();
        let mut state = BrowseState::default();
        seed_two_source_table_for_owner_test(&mut state);
        let adapter = Arc::new(BrowseAdapter::default());
        state.set_cur(1);
        let target = SectionAddress {
            epoch: state.table_epoch(), sid: state.section_sid(1).unwrap(), section: 2,
        };
        seed_catalogs_for_owner_test(&mut state,
            vec![catalog("cine/top", "Popular", false), catalog("cine/imdb", "Top Rated", true)],
            None);
        let commit = |state: &mut BrowseState, query| state.addressed_with_adapter(&adapter, target,
            LibraryWork::Commit { select: false, choice: false, query: Some(query) },
            &ClientKeys::default(), &mut Vec::new());

        assert!(commit(&mut state, QueryEdit::Catalog(Some("cine/imdb".into()))));
        // A catalog has its own menus; once they land, later sort/genre edits must not drop it.
        {
            let current = &mut state.states[1];
            current.sorts = Arc::new(vec![SortEntry {
                key: "addedAt".into(), desc_key: String::new(), title: "Date Added".into(),
                default_desc: true,
            }]);
            current.genres = Arc::new(vec![GenreEntry { id: "7".into(), title: "Drama".into() }]);
        }
        assert!(commit(&mut state, QueryEdit::Sort { key: "addedAt".into(), desc: true }));
        assert!(commit(&mut state, QueryEdit::Genre(Some("7".into()))));
        let current = &state.states[1];
        assert_eq!(current.catalog.as_deref(), Some("cine/imdb"), "later edits keep the catalog");
        assert_eq!(current.genre.as_ref().map(|g| g.id.as_str()), Some("7"), "the genre still landed");
        let filters = current.query_filters(SecKind::Show);
        assert!(filters.contains(&("catalog".into(), "cine/imdb".into())),
            "?catalog= is a wire filter of the listing and its directories: {filters:?}");
        assert!(filters.contains(&("genre".into(), "7".into())));
    }

    #[test]
    fn a_catalog_landing_seats_the_active_choice_and_publishes_it_to_the_view() {
        let _guard = plx_base::testlock::serial();
        // The loopback rig registers a credential-eligible test client and cleans the registry up;
        // `plex::client()` alone would panic with "plex::install not called" in a data test.
        let (_cleanup, mut browse, _sid, client) = loopback_page_source();
        let state = &mut browse.state;
        let adapter = &browse.adapter;
        adapter.page.claim(0);
        let gen = state.query_gen();
        adapter.page.post(PageResult {
            client, token_gen: client.token_gen(), gen, sec: 0, start: 0,
            items: Vec::new(), total: 0,
            sorts: None, restored: None, genres: None, genre: None,
            catalogs: Some(vec![
                catalog("cine/top", "Popular", false),
                catalog("cine/imdb", "Top Rated", true),
            ]),
            resolved: Default::default(),
        }, |_| true);
        let _ = state.pump_owned(adapter);

        let snapshot = state.listing_snapshot();
        let view = snapshot.view();
        assert_eq!(view.catalogs().to_vec(), vec![
            catalog("cine/top", "Popular", false),
            catalog("cine/imdb", "Top Rated", true),
        ]);
        assert_eq!(view.catalog(), Some("cine/imdb"), "the server's active row is seated");
        assert_eq!(view.library_type(), LibraryType::Primary);
    }

    /// The regression this pins: disabling an addon in Settings > Addons moved the
    /// shim's addon generation, but the Movies/TV Catalogs menu (and its sort menu)
    /// kept listing the disabled addon's catalogues until the app restarted —
    /// restart only worked because a fresh store asks includeMeta again. A moved
    /// generation must forget the sort menus of catalog-carrying sections (so the
    /// next fetch carries includeMeta and lands the fresh list) and re-list the
    /// open one; sections not on screen forget their pages like a membership change.
    #[test]
    fn an_addon_set_change_relists_catalog_sections_and_forgets_their_sort_menus() {
        let _guard = plx_base::testlock::serial();
        let mut state = BrowseState::default();
        seed_two_source_table_for_owner_test(&mut state);
        state.set_cur(1);
        seed_catalogs_for_owner_test(&mut state,
            vec![catalog("cine/top", "Popular", true), catalog("cine/imdb", "Top Rated", false)],
            Some("cine/imdb"));
        {
            let other = &mut state.states[0];
            other.catalogs = Arc::new(vec![catalog("cine/top", "Popular", true)]);
            other.sorts = Arc::new(vec![sort()]);
            other.total = 5;
        }
        {
            let current = &mut state.states[1];
            current.sorts = Arc::new(vec![sort(), sort()]);
            current.sort_idx = 1;
            current.sort_desc = true;
            current.genre = Some(Arc::new(GenreEntry { id: "7".into(), title: "Drama".into() }));
            current.genres = Arc::new(vec![GenreEntry { id: "7".into(), title: "Drama".into() }]);
            current.genres_done = true;
            current.total = 5;
            current.fetch = SecFetch::Ready;
        }
        super::super::section_hubs::seed_shelves_for_owner_test(&mut state, 1, &["Popular"], 2);
        assert!(!state.states[1].hubs.needs_tick(), "premise: the seeded shelves owe nothing");

        let mut keys = ClientKeys::default();
        keys.refill_roster(ServerId::UNSET, 1, 1, [ServerId::UNSET, ServerId::UNSET],
            |_| None, |_| None, |_| None);
        let session = plx_plex::plex::session::Session::default();

        // First capture only baselines the generation.
        state.sync_roster_owned(&input_with_gen(&keys, &session, Some(1)));
        assert!(!state.states[1].sorts.is_empty() && !state.states[1].relist,
            "the baseline capture changes no listing");
        assert!(!state.states[0].sorts.is_empty());

        // The addon set moves (a toggle in Settings > Addons).
        assert!(state.sync_roster_owned(&input_with_gen(&keys, &session, Some(2))).changed);
        assert!(state.states[1].sorts.is_empty(),
            "the open section's sort menu is forgotten, so its re-list asks includeMeta again");
        assert!(state.states[1].relist, "the open catalog section re-lists in place");
        assert_eq!(state.states[1].catalog.as_deref(), Some("cine/imdb"),
            "the choice stands until the fresh list lands and re-seats it");
        // The genre filter and sort index belonged to the old catalogue's menus:
        // they clear with the sort menu (remembered sort/genre re-restore from
        // the view memory on the re-discovery fetch, as after a catalog pick).
        assert!(state.states[1].genre.is_none(), "the old catalogue's genre filter clears");
        assert!(state.states[1].genres.is_empty() && !state.states[1].genres_done,
            "the old catalogue's genre list is forgotten");
        assert_eq!(state.states[1].sort_idx, 0);
        assert!(!state.states[1].sort_desc);
        // The section shelves owe a fresh read (they may name the disabled
        // addon's catalogues), but the committed ones stand until it lands.
        assert!(state.states[1].hubs.needs_tick(), "the shelves owe a re-read after the toggle");
        assert!(!state.states[1].hubs.committed.is_empty(),
            "the committed shelves are held, not blanked, until the re-read lands");
        assert!(state.states[0].sorts.is_empty(),
            "the other catalog section forgets its sort menu too");
        assert_eq!(state.states[0].total, -1,
            "the other section forgets its pages, so its next visit fetches afresh");

        // The same generation again does not re-mark anything.
        state.sync_roster_owned(&input_with_gen(&keys, &session, Some(2)));
        assert!(!state.states[1].relist_again, "an unchanged generation owes no second re-list");
    }

    /// A landing that advertises NO catalogues (every catalog addon is off) is an
    /// answer, not an absence of one: the dropdown empties and the choice clears,
    /// instead of keeping the disabled addon's rows until restart.
    #[test]
    fn a_landing_with_no_catalogs_clears_the_dropdown_and_the_choice() {
        let _guard = plx_base::testlock::serial();
        let (_cleanup, mut browse, _sid, client) = loopback_page_source();
        let state = &mut browse.state;
        seed_catalogs_for_owner_test(state,
            vec![catalog("cine/top", "Popular", true), catalog("cine/imdb", "Top Rated", false)],
            Some("cine/imdb"));
        let adapter = &browse.adapter;
        adapter.page.claim(0);
        let gen = state.query_gen();
        adapter.page.post(PageResult {
            client, token_gen: client.token_gen(), gen, sec: 0, start: 0,
            items: Vec::new(), total: 0,
            sorts: None, restored: None, genres: None, genre: None,
            catalogs: Some(Vec::new()),
            resolved: Default::default(),
        }, |_| true);
        let _ = state.pump_owned(adapter);

        let snapshot = state.listing_snapshot();
        let view = snapshot.view();
        assert!(view.catalogs().is_empty(), "no catalogues are advertised any more");
        assert_eq!(view.catalog(), None, "the choice on a vanished catalogue clears");
    }

    /// A choice whose catalogue left the advertised list is re-seated on the
    /// server's active row when the fresh list lands.
    #[test]
    fn a_landing_without_the_chosen_catalog_reseats_on_the_active_one() {
        let _guard = plx_base::testlock::serial();
        let (_cleanup, mut browse, _sid, client) = loopback_page_source();
        let state = &mut browse.state;
        seed_catalogs_for_owner_test(state,
            vec![catalog("cine/top", "Popular", true), catalog("cine/imdb", "Top Rated", false)],
            Some("cine/imdb"));
        let adapter = &browse.adapter;
        adapter.page.claim(0);
        let gen = state.query_gen();
        adapter.page.post(PageResult {
            client, token_gen: client.token_gen(), gen, sec: 0, start: 0,
            items: Vec::new(), total: 0,
            sorts: None, restored: None, genres: None, genre: None,
            catalogs: Some(vec![catalog("cine/top", "Popular", true)]),
            resolved: Default::default(),
        }, |_| true);
        let _ = state.pump_owned(adapter);

        let snapshot = state.listing_snapshot();
        let view = snapshot.view();
        assert_eq!(view.catalogs().to_vec(), vec![catalog("cine/top", "Popular", true)]);
        assert_eq!(view.catalog(), Some("cine/top"), "the vanished choice re-seats on the active row");
    }

    fn catalog_section_state() -> BrowseState {
        let mut state = BrowseState::default();
        seed_two_source_table_for_owner_test(&mut state);
        state.set_cur(1);
        seed_catalogs_for_owner_test(&mut state,
            vec![catalog("cine/top", "Popular", true), catalog("cine/imdb", "Top Rated", false)],
            Some("cine/imdb"));
        state
    }

    fn unset_roster() -> ClientKeys {
        let mut keys = ClientKeys::default();
        keys.refill_roster(ServerId::UNSET, 1, 1, [ServerId::UNSET, ServerId::UNSET],
            |_| None, |_| None, |_| None);
        keys
    }

    /// A first page in flight when the toggle lands was asked under the old set
    /// (with includeMeta, since its sort menu had not landed). Dropping it by
    /// generation is what stops its stale catalogues/sorts landing and then
    /// suppressing the owed re-discovery fetch's includeMeta.
    #[test]
    fn a_gen_move_drops_a_first_page_in_flight_for_the_old_set() {
        let _guard = plx_base::testlock::serial();
        let mut state = catalog_section_state();
        state.states[1].sorts = Arc::new(vec![sort()]);
        assert_eq!(state.states[1].fetch, SecFetch::Loading, "premise: the first read is out");
        let keys = unset_roster();
        let session = plx_plex::plex::session::Session::default();
        state.sync_roster_owned(&input_with_gen(&keys, &session, Some(1)));
        let gen = state.query_gen();

        state.sync_roster_owned(&input_with_gen(&keys, &session, Some(2)));
        assert_ne!(state.query_gen(), gen, "the pre-toggle page is dropped by generation");
        assert!(state.states[1].relist && state.states[1].relist_again,
            "one more read follows the kept one, under the new set");
        assert!(state.states[1].sorts.is_empty());
    }

    /// The same drop applies when a re-list is already owed: the page out for it
    /// predates the toggle, so the generation moves and one more follows.
    #[test]
    fn a_gen_move_drops_a_relist_page_in_flight_for_the_old_set() {
        let _guard = plx_base::testlock::serial();
        let mut state = catalog_section_state();
        {
            let current = &mut state.states[1];
            current.sorts = Arc::new(vec![sort()]);
            current.total = 5;
            current.fetch = SecFetch::Ready;
            current.relist = true;
        }
        let keys = unset_roster();
        let session = plx_plex::plex::session::Session::default();
        state.sync_roster_owned(&input_with_gen(&keys, &session, Some(1)));
        let gen = state.query_gen();

        state.sync_roster_owned(&input_with_gen(&keys, &session, Some(2)));
        assert_ne!(state.query_gen(), gen, "the pre-toggle re-list page is dropped by generation");
        assert!(state.states[1].relist && state.states[1].relist_again);
        assert!(state.states[1].sorts.is_empty());
    }
}
