//! The *Also available* panel's own suite: the pure row model, the addressed store it reads, and
//! the two rules the surface conversion moved (the rebuild under a correction, and the CUT that a
//! page teardown is as against the FADE a BACK is).

use super::*;
use plx_ui::form::FormTable;
use plx_ui::consts::{SCR_H, SCR_W};
use plx_ui::table::{MENU_MAX_W, MENU_MIN_W};
use plx_ui::popover::{under_or_above, PANEL_EDGE, PANEL_EDGE_X, PANEL_GAP};
use plx_data::metadata::{alt_source_count, alt_stand_in};
use plx_data::stores::metadata::MetadataCmd;

// TEST ONLY: see `screens::detail::tests`'s `TEST_METADATA` for why the owner lives here,
// thread-confined, rather than being threaded through every call site in this file. Reached only
// through `MetadataStore::run`/`state_mut`/`view` (the sole owner API).
thread_local! {
    static TEST_METADATA: std::cell::UnsafeCell<plx_data::stores::metadata::MetadataStore> =
        std::cell::UnsafeCell::new(plx_data::stores::metadata::MetadataStore::default());
}

fn test_store() -> &'static mut plx_data::stores::metadata::MetadataStore {
    TEST_METADATA.with(|cell| unsafe { &mut *cell.get() })
}

/// TEST ONLY: capture the registry facts at each fixture command, as the host does before a step.
fn alt_install(sid: ServerId, rk: &str, copies: Vec<AltCopy>) -> bool {
    test_store().run_with_keys(MetadataCmd::AltInstall { sid, rk: rk.to_string(), copies },
        &plx_data::pms::registry_keys_for_test())
}
fn alt_restamp_owners() -> bool {
    test_store().run_with_keys(MetadataCmd::AltRestampOwners, &plx_data::pms::registry_keys_for_test())
}

#[test]
fn alt_fixture_uses_captured_server_facts() {
    struct Cleanup;
    impl Drop for Cleanup {
        fn drop(&mut self) {
            test_store().run(MetadataCmd::Clear);
            plx_plex::plex::reset_servers_for_test();
        }
    }
    let _guard = plx_base::testlock::serial();
    let _cleanup = Cleanup;
    plx_plex::plex::reset_servers_for_test();
    let server = plx_plex::plex::register_for_test("alt-capture", "127.0.0.1", 1, "t", "cid");
    plx_plex::plex::describe_server(server, "Server", "captured", plx_plex::plex::GrantEvidence::outside());
    let keys = plx_data::pms::registry_keys_for_test();
    plx_plex::plex::describe_server(server, "Server", "current", plx_plex::plex::GrantEvidence::outside());
    assert!(test_store().run_with_keys(MetadataCmd::AltInstall {
        sid: server, rk: "4".into(), copies: vec![copy(server.raw(), "Movies", "stale", "4", "1080")],
    }, &keys));
    assert_eq!(test_store().view().alt_copies(server, "4")[0].owner.as_deref(), Some("captured"));
    assert!(alt_restamp_owners());
    assert_eq!(test_store().view().alt_copies(server, "4")[0].owner.as_deref(), Some("current"));
    plx_plex::plex::describe_server(server, "Server", "latest", plx_plex::plex::GrantEvidence::outside());
    assert!(alt_install(server, "4", vec![copy(server.raw(), "Movies", "stale", "4", "1080")]));
    assert_eq!(test_store().view().alt_copies(server, "4")[0].owner.as_deref(), Some("latest"));
}

fn sid(n: u16) -> ServerId {
    ServerId::from_raw(n)
}
/// The Plex Home admin's plex.tv account id, as a managed profile's `/api/v2/resources` reports
/// it on the family server. Synthetic — no real account id belongs in a public repository.
const ADMIN_ID: i64 = 4_242;
/// **What plex.tv says about the household's own server**, seen by a profile that does not own it.
///
/// It was `GrantEvidence::outside()` here, under a comment that called the same server "the
/// household's own" — a contradiction that was invisible while the evidence was a lone `false`,
/// because `false` only meant "not owned", which is true of a household server as well. `outside`
/// makes a claim, and the claim was wrong: the assertion below wanted the credit to go away
/// BECAUSE this machine is the house's, and stating the opposite meant it passed for the right
/// value and the wrong reason. See [`plx_plex::plex::GrantEvidence::household`].
fn house_evidence() -> plx_plex::plex::GrantEvidence {
    plx_plex::plex::GrantEvidence::household(ADMIN_ID)
}
/// A copy on server `s`, in `library`, owned by `owner` (`""` = this account), at class `res`.
fn copy(s: u16, library: &str, owner: &str, rk: &str, res: &str) -> AltCopy {
    AltCopy {
        sid: sid(s),
        library: library.into(),
        owner: (!owner.is_empty()).then(|| owner.to_string()),
        rk: rk.into(),
        dur_ms: 7_020_000, // 1h 57m, the design's own runtime
        res: res.into(),
        width: 0,
        height: 0,
    }
}
fn labels(rs: &[AltRow]) -> Vec<&str> {
    rs.iter().map(|r| r.label.as_str()).collect()
}

/// A mounted panel for `(sid, rk)`, anchored anywhere — the surface with no dispatcher around it,
/// which is all these tests need: the argument carries everything the panel reads.
fn panel(host_sid: ServerId, rk: &str) -> AltSourcesScreen {
    AltSourcesScreen::new(
        EntryId(7),
        AltSourcesArg {
            host: InstanceId(1),
            sid: host_sid,
            rk: rk.to_string(),
            anchor: [0.0f32, 0.0, 100.0, 40.0].map(f32::to_bits),
            // Fork Nuvio: no opener — the sheet path this fixture always graded.
            opener: None,
            grows: false,
            consume: false,
            nuvio: false,
        },
        test_store().view(),
    )
}

/// The one section the screen draws for `list`, built through the same [`form_for`].
fn section_for(list: &[AltRow]) -> plx_ui::table::Section {
    let mut t = FormTable::<AltId, Action, usize>::new(plx_ui::table_screen::BAND_BASE);
    t.set(form_for(list, sid(0), "0"), None);
    t.table.sections.remove(0)
}

/// What the panel would DRAW — the materialised table, not `rows(alt_copies(..))`. The pure path
/// passes without the rebuild and proves nothing about what is on screen.
fn drawn(p: &AltSourcesScreen) -> Vec<String> {
    p.form().table.sections[0]
        .rows
        .iter()
        .map(|r| r.detail.clone())
        .collect()
}

/// **The gate.** The control is drawn only when a SECOND pinned source holds the item — so one
/// server, or two copies inside one server, draw nothing at all. The middle case is the one
/// worth pinning: two rows would look like a working feature while the second row led back to
/// the machine you are already on.
#[test]
fn the_button_appears_only_when_a_second_source_holds_the_item() {
    assert_eq!(alt_source_count(&[]), 0, "nothing resolved yet");
    assert_eq!(
        alt_source_count(&[copy(0, "Movies", "", "4", "1080")]),
        1,
        "one source is the 90% install"
    );
    assert_eq!(
        alt_source_count(&[
            copy(0, "Movies", "", "4", "1080"),
            copy(0, "4K Movies", "", "9", "4k")
        ]),
        1,
        "two copies on ONE server are still one source"
    );
    assert_eq!(
        alt_source_count(&[
            copy(0, "Movies", "", "4", "1080"),
            copy(1, "Film Club", "friend", "318", "4k")
        ]),
        2
    );
    // and a third source counts once however many copies it contributes
    assert_eq!(
        alt_source_count(&[
            copy(0, "Movies", "", "4", "1080"),
            copy(1, "Film Club", "friend", "318", "4k"),
            copy(1, "Films", "friend", "319", "1080"),
        ]),
        2
    );
}

/// **The ordering rule, exactly as the design states it**: the copy that plays first, then what
/// a viewer would prefer. The design's own example is the case that separates the two clauses —
/// a 1080p copy you are standing on sorts above a friend's 4K one — and it is the row order
/// the canvas draws.
#[test]
fn the_copy_that_plays_comes_first_and_the_rest_rank_by_preference() {
    let list = [
        copy(1, "Film Club", "friend", "318", "4k"),
        copy(0, "Movies", "", "4", "1080"),
    ];
    let rs = rows(&list, sid(0), "4");
    assert_eq!(
        labels(&rs),
        ["Movies", "Film Club"],
        "the copy that plays leads, whatever its class"
    );
    // the sub-line answers WHOSE and only that; the runtime is the trailing read-out, so it
    // lines up down the panel instead of sitting mid-string at a different x on every row
    assert_eq!(rs[0].detail, "This account");
    assert_eq!(rs[1].detail, "friend");
    assert_eq!(rs[0].value.as_deref(), Some("1h 57m"));
    assert_eq!(rs[1].value.as_deref(), Some("1h 57m"));
    assert_eq!(rs[0].badge.as_deref(), Some("1080p"));
    assert_eq!(
        rs[1].badge.as_deref(),
        Some("4K"),
        "the badge is the hero's own resolution vocabulary"
    );

    // …and standing on the OTHER copy inverts only the first key, not the rest
    assert_eq!(labels(&rows(&list, sid(1), "318")), ["Film Club", "Movies"]);
}

/// Below the copy that plays, quality decides — and only at EQUAL quality does "yours cannot go
/// offline mid-film" break the tie. Both halves are asserted against the same fixture, because
/// getting the keys in the other order would pass a test for either one alone.
#[test]
fn quality_outranks_ownership_and_ownership_breaks_the_tie() {
    let here = copy(9, "On now", "", "1", "720");
    let mine = copy(0, "Movies", "", "4", "1080");
    let theirs_4k = copy(1, "Film Club", "friend", "318", "4k");
    let theirs_hd = copy(2, "Kino", "carol", "77", "1080");

    let rs = rows(
        &[
            here.clone(),
            mine.clone(),
            theirs_4k.clone(),
            theirs_hd.clone(),
        ],
        sid(9),
        "1",
    );
    assert_eq!(
        labels(&rs),
        ["On now", "Film Club", "Movies", "Kino"],
        "playing copy, then 4K, then the two 1080p with mine in front"
    );

    // the input order must not decide anything — the same set shuffled sorts identically
    let shuffled = rows(&[theirs_hd, theirs_4k, mine, here], sid(9), "1");
    assert_eq!(labels(&shuffled), labels(&rs));
}

/// The badge and the sort key are read off the SAME fields in the same precedence, so a list
/// can never be ordered against a ladder the badges contradict. (The server's class wins over
/// the stored frame size: a 2.35:1 1080p film is 1918x802, which a height rule would sort as
/// 720p while its badge said 1080p.)
#[test]
fn the_sort_key_agrees_with_the_badge_it_is_drawn_beside() {
    let with = |res: &str, w: i64, h: i64| AltCopy {
        res: res.into(),
        width: w,
        height: h,
        ..Default::default()
    };
    let ladder = ["8k", "4k", "1080", "720", "576", "sd"];
    for pair in ladder.windows(2) {
        let (a, b) = (with(pair[0], 0, 0), with(pair[1], 0, 0));
        assert!(
            scan_lines(&a) > scan_lines(&b),
            "{} must outrank {}",
            pair[0],
            pair[1]
        );
    }
    // the class beats the frame size, exactly as `fmt::resolution` badges it
    let scope = with("1080", 1918, 802);
    assert_eq!(scan_lines(&scope), 1080);
    assert_eq!(
        plx_ui::fmt::resolution(&scope.res, scope.width, scope.height).as_deref(),
        Some("1080p")
    );
    // …and with no class at all both fall back to the frame, and still agree
    let noclass = with("", 3840, 2160);
    assert!(scan_lines(&noclass) > scan_lines(&with("", 1920, 1080)));
    assert_eq!(
        plx_ui::fmt::resolution(&noclass.res, noclass.width, noclass.height).as_deref(),
        Some("4K")
    );
    // a garbage height must not overflow into a top-of-list key
    assert!(scan_lines(&with("", i64::MAX, i64::MAX)) > 0);
}

/// **Exactly one copy is marked current** — the row model's whole claim about the tick. Marked
/// once even when a producer lists the same copy twice, and marked NOWHERE (never twice, never
/// on a guess) when the page's own copy is not in the list at all.
#[test]
fn exactly_one_row_is_ever_ticked() {
    let ticked = |rs: &[AltRow]| rs.iter().filter(|r| r.checked).count();

    let list = [
        copy(0, "Movies", "", "4", "1080"),
        copy(1, "Film Club", "friend", "318", "4k"),
    ];
    let rs = rows(&list, sid(0), "4");
    assert_eq!(ticked(&rs), 1);
    assert!(
        rs[0].checked,
        "the tick is on the copy the page is standing on"
    );

    // a duplicated copy: one identity, one tick
    let dup = [
        copy(0, "Movies", "", "4", "1080"),
        copy(0, "Movies", "", "4", "1080"),
        copy(1, "LDN", "b", "318", "4k"),
    ];
    assert_eq!(
        ticked(&rows(&dup, sid(0), "4")),
        1,
        "one identity cannot be two 'you are here's"
    );

    // the same ratingKey on the OTHER server is a different copy — rk alone must not tick it
    assert_eq!(
        ticked(&rows(
            &[
                copy(0, "Movies", "", "4", "1080"),
                copy(1, "LDN", "b", "4", "4k")
            ],
            sid(0),
            "4"
        )),
        1
    );
    // …and nothing is ticked when the page's copy is not in the list yet
    assert_eq!(
        ticked(&rows(&list, sid(7), "4")),
        0,
        "no guess, no second tick"
    );
}

/// A copy the server sent no runtime for leaves the read-out slot EMPTY and still says whose it
/// is — never "0m", the dangling-clause rule the hero's facts row follows.
#[test]
fn a_copy_with_no_runtime_states_only_its_owner() {
    let mut c = copy(1, "Film Club", "friend", "318", "4k");
    c.dur_ms = 0;
    let rs = rows(&[c], sid(0), "4");
    assert_eq!(rs[0].detail, "friend");
    assert_eq!(rs[0].value, None, "an unknown runtime is absent, not zero");
    // and one with no video at all carries no badge rather than an empty chip
    let mut n = copy(0, "Movies", "", "4", "");
    n.dur_ms = 0;
    assert_eq!(rows(&[n], sid(0), "4")[0].badge, None);
}

/// OK NAVIGATES — and the row you are already on is not a destination: it reports nothing, so
/// the panel simply dismisses rather than re-mounting the page under itself. An out-of-range
/// selection is `None` too, never a neighbouring row's server.
///
/// It is graded on the ROW LIST the panel drew, which since phase 10 is also the destination map:
/// a parallel `DESTS` vector is one more thing that can be resolved against a differently-ordered
/// list, and deleting it is what makes "the row list IS the mapping" true rather than asserted.
#[test]
fn ok_navigates_to_another_copy_and_never_to_the_one_you_are_on() {
    let row = |s: u16, rk: &str| AltRow {
        label: String::new(),
        detail: String::new(),
        own_detail: true,
        value: None,
        badge: None,
        checked: false,
        sid: sid(s),
        rk: rk.into(),
    };
    let list = [row(0, "4"), row(1, "318"), row(2, "")];
    assert_eq!(
        action_for(&list[0], sid(0), "4"),
        Action::None,
        "the copy you are on goes nowhere"
    );
    assert_eq!(
        action_for(&list[1], sid(0), "4"),
        Action::Open {
            sid: sid(1),
            rk: "318".into()
        }
    );
    assert_eq!(
        action_for(&list[2], sid(0), "4"),
        Action::None,
        "a copy with no ratingKey is not a destination"
    );
}

/// The headless stand-in describes what a device capture is looking at, so its SHAPE is graded
/// here: your real copy plus the same film on a second slot, one class better — which is the
/// design's own example, and the only arrangement in which a still can show that the ordering
/// rule put the copy that PLAYS above the better one.
#[test]
fn the_headless_stand_in_shows_the_case_the_ordering_rule_turns_on() {
    let v = alt_stand_in("friend", "Movies", "4", "1080", 7_020_000, sid(0), sid(1));
    assert_eq!(
        alt_source_count(&v),
        2,
        "…or the gate would refuse the very panel it exists to show"
    );
    assert_eq!(
        v[0].owner, None,
        "your copy is the real one, on the current server"
    );
    assert_eq!((v[0].rk.as_str(), v[0].dur_ms), ("4", 7_020_000));
    assert_eq!(v[1].owner.as_deref(), Some("friend"));
    assert_eq!(v[1].rk, v[0].rk, "the same film — the slot is what differs");

    let rs = rows(&v, sid(0), "4");
    assert!(rs[0].checked, "the tick is on yours…");
    assert_eq!(rs[0].badge.as_deref(), Some("1080p"));
    assert_eq!(
        rs[1].badge.as_deref(),
        Some("4K"),
        "…and the better copy is the one BELOW it"
    );

    // the one invention is bounded: the top of the ladder is not promoted past itself, and an
    // unrecognised class is left exactly as the server spelled it
    let better = |res: &str| {
        alt_stand_in("f", "L", "1", res, 0, sid(0), sid(1))[1]
            .res
            .clone()
    };
    assert_eq!(better("4k"), "4k");
    assert_eq!(better("sd"), "720");
    assert_eq!(better(""), "");
    assert_eq!(better("weird"), "weird");
}

/// **A corrected credit re-stamps rows already on an OPEN page**, which is the sixth and last
/// surface that draws the "Shared by …" decision (`plex::servers::owner_credit`,
/// `docs/shared-servers.md` §13).
///
/// `AltCopy::owner` is a COPY of the registry's credit, taken when the cross-source resolve
/// landed. When a roster refresh re-grades that credit — the household's own server ceasing to
/// be captioned with the account holder's handle — every other surface follows and this one
/// could not: `metadata::pump_alt_sources` answered the change by invalidating the resolve and
/// pruning, which retains the installed copies untouched and restarts nothing, so the row went
/// on naming the person watching until the page was remounted.
///
/// The row ORDER is asserted with it, because `owner` is the own-before-a-friend's tiebreak in
/// [`rows`] and a restamp that did not reach the ordering would put the household's copy below
/// a friend's on a page that had just decided they were equals.
///
/// **The last leg of the legacy version is now structural rather than tested.** It checked that a
/// panel already DISMISSED but still fading kept following corrections, because `rebuild_if_showing`
/// gated on `Popover::visible()` rather than `is_open()`. A surface has no such flag to get wrong:
/// the container owns the phase, a `Closing` surface still receives `Tick` and `StoreChanged`
/// (`ModalStack::tick`'s own rule), and this screen's refresh is ungated. What replaces that leg is
/// the assertion below that a REFRESH with no mount and no phase at all still rebuilds.
#[test]
fn a_re_described_source_restamps_the_credit_on_an_open_page() {
    struct Fresh(#[allow(dead_code)] plx_base::testlock::Serial);
    impl Drop for Fresh {
        fn drop(&mut self) {
            test_store().run(plx_data::stores::metadata::MetadataCmd::Clear);
            plx_plex::plex::reset_servers_for_test();
        }
    }
    let _g = Fresh(plx_base::testlock::serial());
    plx_plex::plex::reset_servers_for_test();
    let house = plx_plex::plex::register_for_test("alt-house", "127.0.0.1", 1, "t", "cid");
    let friend = plx_plex::plex::register_for_test("alt-friend", "127.0.0.1", 2, "t", "cid");
    assert_eq!((house, friend), (sid(0), sid(1)), "slots 0 and 1");

    // what a build without the rule published: the household's own server wearing the account
    // holder's handle, and the panel's rows stamped from it
    plx_plex::plex::describe_server(house, "Mac mini", "admin", house_evidence());
    plx_plex::plex::describe_server(friend, "nas-home", "friend", plx_plex::plex::GrantEvidence::outside());
    alt_install(
        house,
        "4",
        vec![
            copy(0, "Movies", "admin", "4", "1080"),
            copy(1, "Film Club", "friend", "318", "1080"),
        ],
    );
    let copies = || test_store().view().alt_copies(house, "4");
    assert_eq!(
        rows(copies(), house, "4")
            .iter()
            .map(|r| r.detail.clone())
            .collect::<Vec<_>>(),
        ["admin", "friend"]
    );

    // the roster refresh re-grades the household's own server, with NO new resolve
    plx_plex::plex::describe_server(house, "Mac mini", "", house_evidence());
    assert!(alt_restamp_owners(), "the credit moved");

    let after = rows(copies(), house, "4");
    assert_eq!(
        after.iter().map(|r| r.detail.clone()).collect::<Vec<_>>(),
        [own_account(), "friend"],
        "the row follows the registry off a credit without waiting for a re-resolve"
    );
    assert_eq!(
        copies()[0].owner,
        None,
        "and absence is spelled `None`, never `Some(\"\")`"
    );

    // the friend is untouched — a restamp is not a blanket clear
    assert_eq!(copies()[1].owner.as_deref(), Some("friend"));

    // **An OPEN panel is a materialised table, not a view of the store.** Without the rebuild it
    // keeps both its old text and its old ORDER — and the order is not cosmetic, `owner` is the
    // own-before-a-friend's tiebreak — until the user closes and reopens it.
    plx_plex::plex::describe_server(house, "Mac mini", "admin", house_evidence());
    alt_restamp_owners();
    let mut p = panel(house, "4");
    // the page's own copy is `(house, "4")`, so its row wears the tick and leads
    assert_eq!(drawn(&p), ["admin", "friend"]);

    plx_plex::plex::describe_server(house, "Mac mini", "", house_evidence());
    alt_restamp_owners();
    assert!(p.refresh(test_store().view()), "the correction reached the drawn table");
    assert_eq!(
        p.form().table.n_rows(),
        2,
        "the open panel is rebuilt, not emptied or duplicated"
    );
    assert_eq!(
        drawn(&p),
        [own_account(), "friend"],
        "an OPEN panel follows the correction; it is a snapshot, not a view of the store"
    );
    assert!(
        !p.refresh(test_store().view()),
        "…and a refresh with nothing to say rebuilds nothing"
    );
}

/// **An empty credit means three things, and this panel still reads two of them as one.**
///
/// The companion to the test above, and the case it deliberately does NOT cover: a share from
/// somebody genuinely outside the household whom plex.tv did not name. Its credit is empty for a
/// reason that has nothing to do with the household — `sourceTitle` was absent, which
/// `ServerFacts::owned` has always documented does not make a share ours — and `alt_copies` turns
/// every empty credit into the "This account" row regardless.
///
/// So the assertion here is that the household server and the unnamed share are drawn the SAME,
/// and that is recorded as wrong rather than as satisfactory. It is one of the two empty-credit
/// readers (`pms::roster`'s Home grouping is the other) that `docs/shared-servers.md` carries as a
/// scoped follow-up: fixing it means teaching this panel the three-state relation, which is
/// derivable from the evidence now but is a change to what "This account" MEANS on a user-facing
/// row, and nobody has asked for that yet.
///
/// What this test does pin down is the half that IS now decided: the two servers are told apart by
/// their evidence at the registry, so the fix has something to read when it is written.
#[test]
fn an_unnamed_external_share_is_drawn_like_the_household_and_that_is_the_open_bug() {
    struct Fresh(#[allow(dead_code)] plx_base::testlock::Serial);
    impl Drop for Fresh {
        fn drop(&mut self) {
            test_store().run(plx_data::stores::metadata::MetadataCmd::Clear);
            plx_plex::plex::reset_servers_for_test();
        }
    }
    let _g = Fresh(plx_base::testlock::serial());
    plx_plex::plex::reset_servers_for_test();
    let house = plx_plex::plex::register_for_test("alt-house", "127.0.0.1", 1, "t", "cid");
    let named = plx_plex::plex::register_for_test("alt-friend", "127.0.0.1", 2, "t", "cid");
    let unnamed = plx_plex::plex::register_for_test("alt-stranger", "127.0.0.1", 3, "t", "cid");

    plx_plex::plex::describe_server(house, "Mac mini", "", house_evidence());
    plx_plex::plex::describe_server(named, "nas-home", "friend", plx_plex::plex::GrantEvidence::outside());
    // plex.tv granted this account the server and sent no `sourceTitle` with it. Nothing about
    // that says the machine is the household's — the credit is absent, not empty-because-ours.
    plx_plex::plex::describe_server(unnamed, "box", "", plx_plex::plex::GrantEvidence::outside());

    // the registry CAN tell them apart: same empty credit, different grant evidence
    let evidence = |id| {
        plx_plex::plex::server_facts(id)
            .map(|f| (f.handle.clone(), f.owned, f.home, f.owner_id))
            .expect("a described slot")
    };
    assert_eq!(evidence(house), (String::new(), false, true, ADMIN_ID));
    assert_eq!(evidence(unnamed), (String::new(), false, false, 0));
    assert!(
        plx_plex::plex::is_household(house_evidence().grant(), &[]),
        "the house is the household's, on the evidence"
    );
    assert!(
        !plx_plex::plex::is_household(plx_plex::plex::GrantEvidence::outside().grant(), &[]),
        "…and the unnamed share is not, on the same evidence"
    );

    // the PANEL, however, collapses both to one row text — the scoped follow-up, stated
    alt_install(
        house,
        "4",
        vec![
            copy(0, "Movies", "", "4", "1080"),
            copy(1, "Film Club", "friend", "318", "1080"),
            copy(2, "Archive", "", "77", "1080"),
        ],
    );
    let drawn: Vec<String> = rows(test_store().view().alt_copies(house, "4"), house, "4")
        .iter()
        .map(|r| r.detail.clone())
        .collect();
    assert_eq!(
        drawn,
        [own_account(), own_account(), "friend"],
        "the unnamed share reads as this account, exactly as the household's does — the \
         empty-credit bug `docs/shared-servers.md` carries, unchanged and out of scope here"
    );
}

/// **A resolve dispatched BEFORE the correction, landing AFTER it.** The worker reads the
/// credit off the registry on a background thread; by the time its list reaches the main
/// thread the roster refresh can have re-graded that credit AND `pump_alt_sources` can have
/// consumed the facts epoch it moved. Nothing downstream would ever look again, so the stale
/// stamp would have outlived every correction — which is why `alt_install` regrades rather than
/// trusting what the worker carried.
#[test]
fn a_resolve_that_landed_after_the_correction_is_regraded_on_the_way_in() {
    struct Fresh(#[allow(dead_code)] plx_base::testlock::Serial);
    impl Drop for Fresh {
        fn drop(&mut self) {
            test_store().run(plx_data::stores::metadata::MetadataCmd::Clear);
            plx_plex::plex::reset_servers_for_test();
        }
    }
    let _g = Fresh(plx_base::testlock::serial());
    plx_plex::plex::reset_servers_for_test();
    let house = plx_plex::plex::register_for_test("alt-late-house", "127.0.0.1", 1, "t", "cid");
    let friend = plx_plex::plex::register_for_test("alt-late-friend", "127.0.0.1", 2, "t", "cid");
    plx_plex::plex::describe_server(house, "Mac mini", "admin", house_evidence());
    plx_plex::plex::describe_server(friend, "nas-home", "friend", plx_plex::plex::GrantEvidence::outside());

    // the worker's list, stamped while the old credit was still published
    let in_flight = vec![
        copy(0, "Movies", "admin", "4", "1080"),
        copy(1, "Film Club", "friend", "318", "1080"),
    ];

    // …then the correction lands, and the epoch that saw it is already spent
    plx_plex::plex::describe_server(house, "Mac mini", "", house_evidence());
    alt_restamp_owners();

    // …and only now does the resolve arrive
    alt_install(house, "4", in_flight);

    let copies = test_store().view().alt_copies(house, "4");
    assert_eq!(
        copies[0].owner, None,
        "the list is graded against the registry as it is NOW, not as the worker found it"
    );
    assert_eq!(copies[1].owner.as_deref(), Some("friend"));
}

/// **The store is ADDRESSED on the pair, and the pair is what a reader supplies.** A cross-source
/// resolve is one round trip PER SOURCE and a share that has gone away costs a whole `connect(2)`
/// timeout, so one asked for the page you just left routinely lands seconds after you have opened
/// another — and with two servers registered "another page with the same ratingKey" is the
/// ordinary case, since both number their items from 1.
///
/// Nothing upstream can catch it: `metadata::pump_alt_sources`' generation guard only moves
/// when a DETAIL lands, and the newly opened page's has not. So an rk-only test here put the
/// OTHER machine's copies on this hero, where the tick would be missing (no listed copy matches
/// the page) and OK would open a different film on a server you were not looking at.
///
/// Since phase 10 the refusal happens on the way OUT rather than on the way in, and that is what
/// removed the whole class of failure: a MAILBOX has to be STAMPED by the page before a landing can
/// be accepted, and the owned `DetailScreen` of phase 7 stopped stamping it — see `AltStore`'s doc.
#[test]
fn a_landing_for_another_servers_copy_with_the_same_key_is_refused() {
    struct Fresh(#[allow(dead_code)] plx_base::testlock::Serial);
    impl Drop for Fresh {
        fn drop(&mut self) {
            test_store().run(plx_data::stores::metadata::MetadataCmd::Clear);
        }
    }
    let _g = Fresh(plx_base::testlock::serial());
    test_store().run(plx_data::stores::metadata::MetadataCmd::Clear);
    let available = |sid: ServerId, rk: &str| test_store().view().alt_available(sid, rk);
    let two_sources = || {
        vec![
            copy(0, "Movies", "", "4", "1080"),
            copy(1, "Film Club", "friend", "318", "4k"),
        ]
    };

    assert!(!available(sid(0), "4"), "a fresh mount holds no copies");
    // OUR film 4's resolve lands while the user is on the SHARE's film 4 — the same key, another
    // machine
    alt_install(sid(0), "4", two_sources());
    assert!(
        !available(sid(1), "4"),
        "our copies are not news about the share's film"
    );

    // the control: the very same landing IS the answer for the page that asked, so the refusal
    // above is about the SERVER and not about the mechanism
    assert!(available(sid(0), "4"), "the awaited landing installs");

    // and the pre-existing rule is untouched: the same server, a different item
    assert!(
        !available(sid(0), "318"),
        "a landing for another item on this server is still refused"
    );

    // a closed page (UNSET, empty rk) can reach nothing
    assert!(
        !available(ServerId::UNSET, ""),
        "nothing lands on a page that is gone"
    );
}

/// The panel hangs off the control that opened it, and is never over it or off the screen.
#[test]
fn the_panel_hangs_off_its_button_and_stays_on_screen() {
    let btn = Rect::new(plx_ui::consts::MARGIN_X, 300.0, 300.0, 60.0);
    let r = under_or_above(btn, 500.0, 224.0);
    assert_eq!(r.w, MENU_MAX_W.min(500.0).max(MENU_MIN_W), "the panel hugs its content width");
    assert_eq!(
        r.y,
        btn.y + btn.h + PANEL_GAP,
        "under the button when there is room"
    );
    assert_eq!(r.x, btn.x, "and aligned to its left edge");

    // a button low on the page flips the panel ABOVE it rather than off the bottom
    let low = Rect::new(plx_ui::consts::MARGIN_X, 900.0, 300.0, 60.0);
    let r = under_or_above(low, 500.0, 224.0);
    assert!(
        r.y + r.h <= low.y - PANEL_GAP + 0.01,
        "flipped above the button"
    );
    assert!(r.y >= PANEL_EDGE);

    // a button near the right edge pulls the panel back inside the keep-out
    let right = Rect::new(SCR_W - 200.0, 300.0, 180.0, 60.0);
    let r = under_or_above(right, 500.0, 224.0);
    assert!(
        r.x + r.w <= SCR_W - PANEL_EDGE_X + 0.01,
        "a panel must not run off the panel"
    );
    // …and a list taller than the screen is clamped rather than drawn past both edges
    let tall = under_or_above(btn, 500.0, 4000.0);
    assert!(tall.y >= PANEL_EDGE && tall.y + tall.h <= SCR_H - PANEL_EDGE + 0.01);

    // Every one of those worst cases is inside the overscan frame — the keep-out is per AXIS
    // precisely so that the horizontal clamp is `MARGIN_X` and not the `space::XL` the vertical
    // one uses. `ui::consts::SAFE` is the frame; this is that predicate on this panel's own
    // extremes, since a panel placed against an ANCHOR has no fixed rect a table could carry.
    for (what, p) in [
        ("under", r),
        ("tall", tall),
        ("right-edge", under_or_above(right, 500.0, 224.0)),
    ] {
        assert!(
            plx_ui::consts::inside_safe(p),
            "the {what} panel leaves the safe area: ({}, {}) {}x{}",
            p.x,
            p.y,
            p.w,
            p.h
        );
    }

    // …and the ANCHOR that decides all of it travels on the argument, bit for bit, so a canonical
    // state can hold it without float equality and a `static mut ANCHOR: PanelAnchor` holding a
    // `Rect` is gone (§15.2: a `Rect` static is never an allowlistable render cache).
    let p = AltSourcesScreen::new(
        EntryId(3),
        AltSourcesArg {
            host: InstanceId(1),
            sid: ServerId::UNSET,
            rk: String::new(),
            anchor: [low.x, low.y, low.w, low.h].map(f32::to_bits),
            opener: None, // Fork Nuvio: no opener — the sheet path.
            grows: false,
            consume: false,
            nuvio: false,
        },
        plx_data::stores::metadata::MetadataStore::default().view(),
    );
    let measure = plx_ui::fixture::FixtureMeasure;
    let want = under_or_above(low, p.form().table.measured_width(&measure), p.form().table.measured_height());
    let got = p.frame(&measure);
    assert_eq!((got.x, got.y, got.w, got.h), (want.x, want.y, want.w, want.h));
}

/// **A page teardown is a CUT; only an interactive exit fades.** Codex review, 2026-09-02: the
/// legacy `reset` called the fading `close`, so a mount that followed a navigation from this menu
/// found `dismiss` a no-op (already not open), left `visible()` true, and drew the previous
/// server's rows over the incoming detail page until the spring ran out.
///
/// Since phase 10 the two verbs are the CONTAINER's — `ModalStack::hide` (jump, retired by the very
/// next `prune`) against `ModalStack::dismiss` (the appear spring run backwards) — and the page
/// being removed is what triggers the first: `Navigation::commit` unmounts a covered stack's
/// surfaces the moment their host page leaves the stack, with no fade to run over a page that is
/// not there. This grades the pair the panel depends on, at the one place it is now decided.
#[test]
fn a_reset_hides_the_menu_at_once_while_back_fades_it() {
    use plx_ui::containers::modal::{ModalStack, Phase, Style};
    use plx_ui::containers::Minter;
    use plx_ui::fixture::{tick, FixtureArg, FixtureHost};
    use plx_machine::machine::PresentHandle;
    use plx_machine::present::Present;

    let opened = || {
        let mut ms: ModalStack<FixtureHost> = ModalStack::new();
        let mut ids = Minter::default();
        let (id, _) = ms.present(&mut ids, FixtureArg::Modal, Style::Compact);
        let mut present = Present::new();
        for i in 0..200u32 {
            let mut ph = PresentHandle::of(&mut present);
            ms.tick(tick(16 + i * 16), &mut ph);
            if ms.surface(id).unwrap().phase == Phase::Open {
                break;
            }
        }
        (ms, id)
    };

    // the teardown
    let (mut ms, id) = opened();
    assert!(ms.hide(id));
    assert_eq!(ms.surface(id).unwrap().motion.appear, 0.0, "JUMPED, not sprung");
    assert_eq!(ms.prune().len(), 2, "gone on the frame it is called");
    assert!(ms.is_empty());

    // BACK, for contrast: the same surface, the same first prune, and it is STILL up
    let (mut ms, id) = opened();
    assert!(ms.dismiss(id));
    assert_eq!(ms.surface(id).unwrap().phase, Phase::Closing);
    assert!(
        ms.surface(id).unwrap().motion.appear > 0.5,
        "…but the sheet is still fading"
    );
    assert!(ms.prune().is_empty());
}

// ---- the Engine focus/hit contract (phase 12, D2) --------------------------------------------
//
// A single-column `Focusable` over `self.table`'s own cursor, following `AccountMenuScreen`'s
// worked pattern: one `GroupKind::Column` of `Bare` elements, `EdgeRule::Stop` on every side
// (this is a standalone surface with nowhere else to escape to), UP/DOWN and OK read entirely
// off the engine (`Focusable::neighbour`/`groups` + the `FocusMoved`/`Activate` events it
// delivers) rather than off raw key syms and hand-rolled `hit_row` coordinate math.
//
// Before this conversion `step` decoded UP/DOWN syms and raw `Pointer`/`Click` coordinates
// itself, and `focus_source`/`hit_source` answered `Legacy` — a suite run against that shape
// (raw `InputKind::Key{sym: SDLK_DOWN}` moving `table.sel`, `InputKind::Click{x,y}` resolving
// through `table.hit_row` to commit or dismiss) passed green. The conversion below changes the
// SIGNATURE those tests drove through — UP/DOWN and click resolution are the engine's job now,
// delivered to `step` as `FocusMoved`/`Activate`, not raw key/pointer events — so, per this
// repo's own rule for a fix that changes what a test can even call (`AGENTS.md`'s testing
// section, the `prime`/`generation` example), these tests are written against the NEW seam and
// say so here rather than claim a historical red that cannot exist for a mechanism swap: the
// observable behaviour they pin (row navigation order, which copy a commit opens, BACK closes
// the panel) is exactly what the removed raw-input tests pinned before the rewrite, verified by
// hand against both trees during the conversion.
pub(crate) mod focus_and_hit {
    use super::*;
    use crate::registry::{AppFx, AppMsg, PageMemory};
    use plx_machine::machine::{
        Canon, Chrome, Edge, FocusKey, FocusRead, Handled, Host, InputEvent, InputKind,
        InputOwner, Key, LogicalState, Machine, PressRead, ScreenId, Source, Tick,
    };
    use plx_ui::screen::{
        At, Dir, Focusable, FocusSource, HitSource, Screen, ScreenArg, ScreenEvent, Step,
    };

    #[derive(Clone)]
    pub(crate) struct FixtureArg;
    impl LogicalState for FixtureArg {
        fn write(&self, _: &mut Canon) {}
        fn probe(&self, _: &mut String) {}
    }
    impl ScreenArg for FixtureArg {
        fn chrome(&self) -> Chrome {
            Chrome::None
        }
        fn id(&self) -> ScreenId {
            ScreenId(1)
        }
        fn title(&self) -> Option<&str> {
            None
        }
        fn same_instance(&self, _: &Self) -> bool {
            true
        }
    }
    pub(crate) struct HostFixture;
    impl Host for HostFixture {
        type Arg = FixtureArg;
        type Fx = AppFx;
        type Msg = AppMsg;
        type Elem = u32;
        type Views<'a> = ();
        type Init = FixtureArg;
        type Memory = PageMemory;
    }
    impl crate::registry::MetadataLike for HostFixture {
        fn metadata<'a>(_cx: &plx_machine::machine::Cx<'a, Self>) -> plx_data::metadata::MetadataView<'a> {
            test_store().view()
        }
    }
    pub(crate) fn fixture_cx(focus: Option<FocusKey<u32>>) -> plx_machine::machine::Cx<'static, HostFixture> {
        plx_machine::machine::Cx {
            views: (),
            tick: Tick::default(),
            measure: &plx_ui::fixture::FixtureMeasure,
            focus: FocusRead { current: focus, ..Default::default() },
            press: PressRead::default(),
            modal: Default::default(), page_image: Default::default(), hold_hint: Default::default(),
            owner: InputOwner::Entry(EntryId(5)),
        }
    }
    fn key_event(key: Key, edge: Edge) -> ScreenEvent<HostFixture> {
        ScreenEvent::Input(InputEvent {
            at: Tick::default(),
            source: Source::Script,
            kind: InputKind::Key { key, sym: 0, wcode: 0, edge, at_edge: false },
        })
    }

    /// Two copies, so the panel has two real rows to walk and to commit against.
    fn two_row_panel() -> (AltSourcesScreen, ServerId, ServerId) {
        let here = sid(1);
        let there = sid(2);
        let mut p = panel(here, "4");
        p.rows = rows(
            &[
                copy(1, "Movies", "", "4", "1080"),
                copy(2, "Film Club", "friend", "9", "4k"),
            ],
            here,
            "4",
        );
        let held = p.rows.clone();
        // Fork Nuvio: set rows on the shared `plx_ui::menu::Menu`.
        p.menu.form_mut().set(form_for(&held, here, "4"), None);
        (p, here, there)
    }

    // Fork Nuvio: the grown picker's morph — `versions_panel`'s pattern, on this screen.
    fn morphing_picker(opener: Option<(EntryId, u32)>, grows: bool, consume: bool) -> AltSourcesScreen {
        AltSourcesScreen::new(
            EntryId(3),
            AltSourcesArg {
                host: InstanceId(1),
                sid: sid(1),
                rk: "42".into(),
                anchor: [500.0f32, 700.0, 220.0, 56.0].map(f32::to_bits),
                opener,
                grows,
                consume,
                nuvio: true,
            },
            test_store().view(),
        )
    }

    fn step_picker(p: &mut AltSourcesScreen, ev: &ScreenEvent<HostFixture>) {
        let mut out = Vec::new();
        let mut present = plx_machine::present::Present::new();
        let mut fx: plx_machine::machine::Effects<'_, HostFixture> =
            plx_machine::machine::Effects::new(&mut out, plx_machine::machine::MachineId::Input, &mut present);
        Machine::<HostFixture>::step(p, ev, &fixture_cx(None), &mut fx);
    }

    fn tick_picker(p: &mut AltSourcesScreen, ms: &mut u32, n: usize) {
        for _ in 0..n {
            *ms += 16;
            step_picker(p, &ScreenEvent::Tick(Tick { ms: *ms, dt_us: 16_667 }));
        }
    }

    /// Fork Nuvio: **the Streams picker GROWS out of the hero control that opened it** when the
    /// argument names one (the hero Alt pill path): the control is the surface's `opener`, the
    /// panel stands on the glass ground, the morph consumes the control while the panel stands
    /// and drains back into it on close — `versions_panel`'s contract, unchanged behaviour
    /// otherwise (rows, levels and the pick are the shared menu's).
    #[test]
    fn the_hero_grown_picker_morphs_out_of_its_control_and_drains_back() {
        let _guard = plx_base::testlock::serial();
        let mut p = morphing_picker(Some((EntryId(1), 9)), true, true);
        assert_eq!(
            Screen::<HostFixture>::opener(&p),
            Some((EntryId(1), Some(FocusKey { entry: EntryId(1), elem: 9 }))),
            "the opener is the hero control, on the page"
        );
        assert_eq!(p.menu.surface(), plx_ui::menu::Surface::Glass, "a named opener stands on glass");
        assert!(Screen::<HostFixture>::opener_lifts(&p), "the hero opener lifts for the whole morph, as before");
        step_picker(&mut p, &ScreenEvent::Mount);
        assert_eq!(Screen::<HostFixture>::opener_alpha(&p), 1.0, "frame 0 is the control whole");
        assert!(Screen::<HostFixture>::scrim(&p).ramp.is_some(), "the dim follows the morph");
        let mut ms = 0;
        tick_picker(&mut p, &mut ms, 96);
        assert_eq!(Screen::<HostFixture>::opener_alpha(&p), 0.0, "the control stays consumed while the panel stands");
        step_picker(&mut p, &ScreenEvent::Closing);
        tick_picker(&mut p, &mut ms, 96);
        assert!(Screen::<HostFixture>::handed_back(&p), "the droplet has drained into the control");
        assert_eq!(Screen::<HostFixture>::opener_alpha(&p), 1.0);
    }

    /// Fork Nuvio: **an episode-grown picker morphs from the card's rect without consuming it
    /// while open, and lands as the card on Back**: the panel stands on glass, sized by its
    /// rows (top-flush with the exact card rect, inside the safe frame); while open
    /// `opener_lifts()` is `false` — no lift target, the card stays drawn (dimmed), synopsis
    /// included, not left out or consumed while open. Once Closing begins it lifts (the
    /// art-only copy fades in over the re-forming blob as the slab drains into the card rect,
    /// hero-style);
    /// the morph's `opener_alpha` progress still runs to 0 while open, unread by any lift.
    #[test]
    fn an_episode_grown_picker_morphs_without_consuming_the_card() {
        let _guard = plx_base::testlock::serial();
        let mut p = morphing_picker(Some((EntryId(1), (1 << 31) + 4)), true, false);
        assert_eq!(
            Screen::<HostFixture>::opener(&p),
            Some((EntryId(1), Some(FocusKey { entry: EntryId(1), elem: (1 << 31) + 4 }))),
            "the card is the tracked morph anchor"
        );
        assert!(!Screen::<HostFixture>::opener_lifts(&p), "but it does not lift while open: no leave-out, no consume");
        assert_eq!(p.menu.surface(), plx_ui::menu::Surface::Glass, "grows without consuming still stands on glass");
        let frame = p.frame(&plx_ui::fixture::FixtureMeasure);
        assert_eq!(frame.y, 700.0, "the panel stands top-flush with the exact card rect (no pill outset)");
        assert!(
            frame.y >= plx_ui::consts::SAFE.y && frame.y + frame.h <= plx_ui::consts::SAFE.y + plx_ui::consts::SAFE.h,
            "the panel stands inside the safe frame: {frame:?}"
        );
        // The drain target is the LIVE drawn card rect, handed over by the dispatcher each frame
        // (`opener_track` → `opener_rect`): the panel (and the morph collecting into it) follows
        // that rect EXACTLY — no focus-pill outset, no pop-stale capture from press time.
        Screen::<HostFixture>::opener_rect(&mut p, Rect::new(600.0, 750.0, 420.0, 236.0));
        assert_eq!(p.frame(&plx_ui::fixture::FixtureMeasure).y, 750.0, "the panel follows the tracked card rect top-exactly");
        step_picker(&mut p, &ScreenEvent::Mount);
        assert_eq!(Screen::<HostFixture>::opener_alpha(&p), 1.0, "frame 0 is the card whole");
        let mut ms = 0;
        tick_picker(&mut p, &mut ms, 96);
        assert_eq!(Screen::<HostFixture>::opener_alpha(&p), 0.0, "the morph progress ran; with no lift nothing consumes it");
        assert!(!Screen::<HostFixture>::opener_lifts(&p), "still no lift while the panel stands");
        step_picker(&mut p, &ScreenEvent::Closing);
        assert!(Screen::<HostFixture>::opener_lifts(&p), "the close landing lifts: the cell copy fades in over the blob as it drains into the card");
        // Fork Nuvio: the close TRAVELS ONTO the card (owner TV verdict on the first fix —
        // "morphing but not animating to the card shape": the slab morphed to a card-sized
        // rect BELOW the card and folded there). Through this real screen: the travelling
        // slab rect converges panel -> the tracked card rect,
        // arriving on it at the card's corner with the landing art whole, the alpha rising
        // with the travel in steps under 0.35 — no frost-only card area, no late snap.
        let card = Rect::new(600.0, 750.0, 420.0, 236.0);
        let edge_dist = |r: Rect| {
            (r.x - card.x).abs() + (r.y - card.y).abs() + ((r.x + r.w) - (card.x + card.w)).abs() + ((r.y + r.h) - (card.y + card.h)).abs()
        };
        let mut travelled: Vec<(Rect, f32, f32)> = Vec::new();
        for _ in 0..40 {
            tick_picker(&mut p, &mut ms, 1);
            if Screen::<HostFixture>::handed_back(&p) {
                break;
            }
            if let Some((rect, radius)) = p.menu.travelling_rect(&plx_ui::fixture::FixtureMeasure) {
                travelled.push((rect, radius, Screen::<HostFixture>::opener_alpha(&p)));
            }
        }
        assert!(!travelled.is_empty(), "the close draws travelling frames");
        let arrival = travelled
            .iter()
            .position(|(r, _, _)| edge_dist(*r) <= 2.0)
            .expect("the slab arrives ON the tracked card rect");
        // Fork Nuvio: the travel is not truncated — arrival lands late in the fitted close
        // (the morph-level pin `a_card_close_keeps_its_rows_for_the_travel` carries the
        // content visibility; through this real screen the slab must still be travelling
        // at tick ~12, not gone by tick 7 as the owner's "just disappears" reported).
        assert!(arrival >= 11, "the slab travels until late in the close, arrived at tick {arrival}: {travelled:?}");
        assert!(travelled.len() >= 12, "the close draws its full travel: {} frames", travelled.len());
        let (_, arrived_radius, arrived_alpha) = travelled[arrival];
        assert!(
            (arrived_radius - plx_ui::theme::STILL_RADIUS).abs() <= 1.0,
            "the corner at arrival is the card's still radius, got {arrived_radius}"
        );
        assert!(arrived_alpha >= 0.9, "the landing art is whole when the shape arrives: {arrived_alpha}");
        let mut prev = f32::INFINITY;
        let mut prev_alpha = travelled[0].2;
        for (i, (r, _, a)) in travelled.iter().enumerate().take(arrival + 1).skip(1) {
            if i >= 2 {
                let d = edge_dist(*r);
                assert!(d <= prev + 0.01, "tick {i}: edge distance to the card falls monotonically ({d} after {prev})");
                prev = d;
            }
            assert!((a - prev_alpha).abs() <= 0.35, "tick {i}: alpha steps {prev_alpha} -> {a}");
            prev_alpha = *a;
        }
        tick_picker(&mut p, &mut ms, 96);
        assert!(Screen::<HostFixture>::handed_back(&p), "the droplet has drained back to the card's rect");
        assert_eq!(Screen::<HostFixture>::opener_alpha(&p), 1.0);
    }

    /// Fork Nuvio: **a picker with no opener keeps the sheet**: no morph, no opener to lift,
    /// the opener whole throughout.
    #[test]
    fn a_picker_with_no_opener_keeps_the_sheet() {
        let _guard = plx_base::testlock::serial();
        let mut p = morphing_picker(None, false, false);
        assert_eq!(p.menu.surface(), plx_ui::menu::Surface::Sheet, "not growing, the sheet ground");
        step_picker(&mut p, &ScreenEvent::Mount);
        step_picker(&mut p, &ScreenEvent::Closing);
        assert_eq!(Screen::<HostFixture>::opener(&p), None);
        assert_eq!(Screen::<HostFixture>::opener_alpha(&p), 1.0);
        assert!(!Screen::<HostFixture>::handed_back(&p));
        assert!(Screen::<HostFixture>::scrim(&p).ramp.is_none());
    }

    #[test]
    fn focus_and_hit_source_are_engine() {
        let (p, ..) = two_row_panel();
        assert_eq!(
            <AltSourcesScreen as Screen<HostFixture>>::focus_source(&p),
            FocusSource::Engine
        );
        assert_eq!(
            <AltSourcesScreen as Screen<HostFixture>>::hit_source(&p),
            HitSource::Engine
        );
    }

    /// **One `Column` group of two `Bare` rows**, matching the two rows the panel built: UP and DOWN
    /// stop at the ends, LEFT and RIGHT are re-delivered to the screen (the menu's, which swallows
    /// them: a one-page menu has no page to pop and no row to enter).
    #[test]
    fn groups_is_one_column_sized_to_the_row_count() {
        let (p, ..) = two_row_panel();
        let cx = fixture_cx(None);
        let mut groups = Vec::new();
        Focusable::<HostFixture>::groups(&p, &cx, &mut groups);
        assert_eq!(groups.len(), 1);
        let g = groups[0];
        assert_eq!(g.len, 2);
        assert!(matches!(g.kind, plx_ui::screen::GroupKind::Column));
        assert!(matches!(g.elem, plx_ui::screen::ElemKind::Bare));
        assert!(matches!(g.edge[..2], [plx_ui::screen::EdgeRule::Stop, plx_ui::screen::EdgeRule::Stop]));
        assert!(matches!(g.edge[2..], [plx_ui::screen::EdgeRule::Screen, plx_ui::screen::EdgeRule::Screen]));
    }

    /// The *Also available* panel over two servers' rows, run through the id conformance
    /// (`AppArg::AltSources`; the coverage table calls this).
    pub(crate) fn alt_sources_conforms() -> plx_ui::a11y::Namespaces {
        let (p, ..) = two_row_panel();
        vec![plx_ui::a11y::conform::<HostFixture, _>(&p, &fixture_cx(None))]
    }

    /// **Every row has an id, `row.<n>` in table order, and the id finds the row again**; the label
    /// is the row's own text.
    #[test]
    fn every_row_answers_an_id_in_table_order() {
        let (p, ..) = two_row_panel();
        let cx = fixture_cx(None);
        plx_ui::a11y::conform::<HostFixture, _>(&p, &cx);
        for n in 0..2u32 {
            let path = plx_ui::a11y::A11yPath::parse_relative(&format!("row.{n}")).expect("a well-formed path");
            assert_eq!(Focusable::<HostFixture>::a11y_find(&p, &path, &cx), Some(n), "row.{n} is table row {n}");
            let a = Focusable::<HostFixture>::a11y(&p, &n, &cx).expect("the row projects");
            assert_eq!(a.path, path);
            assert_eq!(a.role, plx_ui::a11y::Role::Row);
            assert_eq!(a.label.as_deref(), Some(p.rows[n as usize].label.as_str()), "the label is the row's text");
        }
        let past = plx_ui::a11y::A11yPath::parse_relative("row.2").expect("a well-formed path");
        assert_eq!(Focusable::<HostFixture>::a11y_find(&p, &past, &cx), None, "no third row");
    }

    /// **`neighbour` walks the table's own rows, and stops at either end** — the same order
    /// UP/DOWN produced by hand before the conversion (`table.move_sel`).
    #[test]
    fn neighbour_walks_rows_and_stops_at_the_ends() {
        let (p, ..) = two_row_panel();
        let entry = p.entry;
        let cx = fixture_cx(None);
        let row0 = FocusKey { entry, elem: 0 };
        let row1 = FocusKey { entry, elem: 1 };
        assert!(matches!(
            Focusable::<HostFixture>::neighbour(&p, row0, Dir::Down, &cx),
            Step::Move(k) if k == row1
        ));
        assert!(matches!(
            Focusable::<HostFixture>::neighbour(&p, row1, Dir::Down, &cx),
            Step::Edge
        ));
        assert!(matches!(
            Focusable::<HostFixture>::neighbour(&p, row0, Dir::Up, &cx),
            Step::Edge
        ));
        assert!(matches!(
            Focusable::<HostFixture>::neighbour(&p, row1, Dir::Up, &cx),
            Step::Move(k) if k == row0
        ));
    }

    /// `place` answers exactly `TableView::row_frame`'s own geometry — the hit map the draw
    /// registers is this same walk, not a second copy of it.
    #[test]
    fn place_matches_the_tables_own_row_geometry() {
        let (p, ..) = two_row_panel();
        let cx = fixture_cx(None);
        let want = p.form().table.row_frame(p.frame(&plx_ui::fixture::FixtureMeasure), 1).expect("row 1 is drawn");
        let placed = Focusable::<HostFixture>::place(&p, &1, &cx, At::Drawn).expect("row 1 places");
        assert_eq!(
            (placed.rect.x, placed.rect.y, placed.rect.w, placed.rect.h),
            (want.x, want.y, want.w, want.h)
        );
        assert!(Focusable::<HostFixture>::place(&p, &9, &cx, At::Drawn).is_none());
    }

    /// **FocusMoved is what keeps `table.sel` in step with the engine** — the draw and `hit_row`-
    /// free row highlight both read `table.sel`, so this is the one write that has to land.
    #[test]
    fn focus_moved_seats_the_drawn_selection() {
        let (mut p, ..) = two_row_panel();
        let entry = p.entry;
        let cx = fixture_cx(None);
        let mut buf = Vec::new();
        let mut present = plx_machine::present::Present::default();
        let mut fx = plx_machine::machine::Effects::new(&mut buf, plx_machine::machine::MachineId::Input, &mut present);
        let ev = ScreenEvent::FocusMoved {
            from: None,
            to: FocusKey { entry, elem: 1 },
            by: plx_ui::screen::By::Dir,
        };
        assert_eq!(Machine::step(&mut p, &ev, &cx, &mut fx), Handled::Yes);
        assert_eq!(p.form().table.sel, 1);
    }

    /// **`Activate` on the row you are NOT standing on navigates to it**, exactly what OK/click
    /// used to do through `commit`'s old `self.table.sel` read — now driven by the elem the
    /// engine names directly.
    #[test]
    fn activating_another_row_reports_that_copy_and_dismisses() {
        let (mut p, _here, there) = two_row_panel();
        let entry = p.entry;
        let host = p.arg.host;
        let cx = fixture_cx(Some(FocusKey { entry, elem: 1 }));
        let mut buf = Vec::new();
        let mut present = plx_machine::present::Present::default();
        {
            let mut fx = plx_machine::machine::Effects::new(&mut buf, plx_machine::machine::MachineId::Input, &mut present);
            let ev = ScreenEvent::Activate(1);
            assert_eq!(Machine::step(&mut p, &ev, &cx, &mut fx), Handled::Yes);
        }
        assert!(
            buf.iter().any(|s| matches!(
                &s.fx,
                plx_machine::machine::Fx::Nav(plx_machine::machine::NavOp::Dismiss(e)) if *e == entry
            )),
            "the panel closes on any commit"
        );
        let opened = buf.iter().find_map(|s| match &s.fx {
            plx_machine::machine::Fx::Deliver(
                plx_machine::machine::MachineId::Instance(h),
                plx_machine::machine::Delivery::Screen(ScreenEvent::App(AppMsg::AltSourceOpen(
                    crate::registry::ContentArg::Detail { sid, rk },
                ))),
            ) if *h == host => Some((*sid, rk.clone())),
            _ => None,
        });
        assert_eq!(opened, Some((there, "9".to_string())), "row 1 is the friend's copy");
    }

    /// **Activating the row you are already standing on reports nothing to navigate to** — the
    /// pure `action_for` rule the panel's `commit` defers to, exercised here through the same
    /// `Activate` seam a real OK press now takes.
    #[test]
    fn activating_the_current_row_only_dismisses() {
        let (mut p, ..) = two_row_panel();
        let entry = p.entry;
        let cx = fixture_cx(Some(FocusKey { entry, elem: 0 }));
        let mut buf = Vec::new();
        let mut present = plx_machine::present::Present::default();
        let mut fx = plx_machine::machine::Effects::new(&mut buf, plx_machine::machine::MachineId::Input, &mut present);
        let ev = ScreenEvent::Activate(0);
        assert_eq!(Machine::step(&mut p, &ev, &cx, &mut fx), Handled::Yes);
        assert!(buf.iter().all(|s| !matches!(
            &s.fx,
            plx_machine::machine::Fx::Deliver(.., plx_machine::machine::Delivery::Screen(ScreenEvent::App(_)))
        )));
    }

    /// **LEFT and RIGHT at the root are inert**: the engine re-delivers them (`EdgeRule::Screen`), the
    /// screen answers them (an unhandled one is a dead press) and neither closes the panel; BACK alone does.
    #[test]
    fn left_and_right_never_close_the_panel() {
        for key in [Key::Left, Key::Right] {
            for edge in [Edge::Down, Edge::Up] {
                let (mut p, ..) = two_row_panel();
                let cx = fixture_cx(Some(FocusKey { entry: p.entry, elem: 0 }));
                let mut buf = Vec::new();
                let mut present = plx_machine::present::Present::default();
                let mut fx = plx_machine::machine::Effects::new(&mut buf, plx_machine::machine::MachineId::Input, &mut present);
                let ev = ScreenEvent::Input(InputEvent {
                    at: Tick::default(),
                    source: Source::Script,
                    kind: InputKind::Key { key, sym: 0, wcode: 0, edge, at_edge: true },
                });
                assert_eq!(Machine::step(&mut p, &ev, &cx, &mut fx), Handled::Yes, "{key:?} {edge:?} is answered");
                assert!(buf.is_empty(), "{key:?} {edge:?} closes nothing and reports nothing");
            }
        }
    }

    #[test]
    fn back_dismisses_the_panel() {
        let (mut p, ..) = two_row_panel();
        let entry = p.entry;
        let cx = fixture_cx(None);
        let mut buf = Vec::new();
        let mut present = plx_machine::present::Present::default();
        let mut fx = plx_machine::machine::Effects::new(&mut buf, plx_machine::machine::MachineId::Input, &mut present);
        let ev = key_event(Key::Back, Edge::Down);
        assert_eq!(Machine::step(&mut p, &ev, &cx, &mut fx), Handled::Yes);
        assert!(matches!(
            buf.last().map(|s| &s.fx),
            Some(plx_machine::machine::Fx::Nav(plx_machine::machine::NavOp::Dismiss(e))) if *e == entry
        ));
    }

/// Fork Nuvio: the shim's addon fan-out runs to its 60 s deadline. A finite retry budget used
/// to expire first and leave the menu stuck on "No playable streams found" while addons were still
/// answering (reproduced on host: the same ratingKey returned `complete:false, streams:[]` first
/// and 25 streams ~8 s later). The panel must keep polling until the shim says `complete`.
#[test]
fn streams_menu_keeps_polling_while_addons_are_still_answering() {
    let _guard = plx_base::testlock::serial();
    let mut p = AltSourcesScreen::new(
        EntryId(7),
        AltSourcesArg {
            host: InstanceId(1), sid: sid(1), rk: "10012".into(),
            anchor: [0.0f32, 0.0, 100.0, 40.0].map(f32::to_bits), nuvio: true,
            opener: None, // Fork Nuvio: no opener — the sheet path.
            grows: false,
            consume: false,
        },
        test_store().view(),
    );
    let cx = fixture_cx(None);
    let mut present = plx_machine::present::Present::default();

    // Mount emits the first stream-list request.
    let mut mount_fx = Vec::new();
    {
        let mut fx = plx_machine::machine::Effects::new(&mut mount_fx, plx_machine::machine::MachineId::Input, &mut present);
        assert_eq!(Machine::step(&mut p, &ScreenEvent::Mount, &cx, &mut fx), Handled::Yes);
    }
    assert_eq!(p.stream_attempts, 1, "Mount starts the poll");

    // The shim's first answer is the real host observation: not complete, no streams yet.
    let mut answer_fx = Vec::new();
    {
        let mut fx = plx_machine::machine::Effects::new(&mut answer_fx, plx_machine::machine::MachineId::Input, &mut present);
        let answer = NuvioResult::Streams(Some(plx_plex::plex::nuvio::StreamList {
            complete: false, streams: Vec::new(), ..Default::default()
        }));
        let ev = ScreenEvent::Async(plx_machine::machine::RequestId(1), AppMsg::Nuvio(answer));
        assert_eq!(Machine::step(&mut p, &ev, &cx, &mut fx), Handled::Yes);
    }
    assert_eq!(p.stream_attempts, 2, "an incomplete answer must re-arm the poll");
    assert!(p.stream_pending, "the loading caption stays until addons finish");
    assert!(p.stream_choices.is_empty(), "premise: nothing to show yet");
}

/// Fork Nuvio: the shim answers a dead provider with `failed: true` — a fault is NOT an empty
/// catalog. The picker must put the shared Retry label on a real focusable row, not an inert note
/// that tells the viewer to close the panel and start over.
#[test]
fn a_failed_stream_fetch_offers_a_focusable_retry_row() {
    let _guard = plx_base::testlock::serial();
    let mut p = AltSourcesScreen::new(
        EntryId(7),
        AltSourcesArg {
            host: InstanceId(1), sid: sid(1), rk: "10013".into(),
            anchor: [0.0f32, 0.0, 100.0, 40.0].map(f32::to_bits), nuvio: true,
            opener: None, // Fork Nuvio: no opener — the sheet path.
            grows: false,
            consume: false,
        },
        test_store().view(),
    );
    p.stream_mode = true;
    let cx = fixture_cx(None);
    let mut present = plx_machine::present::Present::default();
    let mut fx = Vec::new();
    {
        let mut e = plx_machine::machine::Effects::new(&mut fx, plx_machine::machine::MachineId::Input, &mut present);
        assert_eq!(Machine::step(&mut p, &ScreenEvent::Mount, &cx, &mut e), Handled::Yes);
        let answer = NuvioResult::Streams(Some(plx_plex::plex::nuvio::StreamList {
            complete: true, failed: true, ..Default::default()
        }));
        assert_eq!(Machine::step(&mut p,
            &ScreenEvent::Async(RequestId(1), AppMsg::Nuvio(answer)), &cx, &mut e), Handled::Yes);
    }
    assert!(p.stream_error, "the fault is not read as an empty answer");
    assert!(p.stream_choices.is_empty(), "a failed slot paints no stale rows");
    assert!(ids(&p).contains(&AltId::retry()), "Retry is a row, not just a status note");
    assert_eq!(p.form().focusable_len(), 1, "the faulted panel has one thing to focus and press");
}

/// Fork Nuvio: pressing that row re-arms the SAME typed fetch with the shim's `retry` flag,
/// without dismissing the panel. The player's Streams menu uses the same effect flag.
#[test]
fn the_retry_row_rearms_the_fetch_with_the_shim_bypass() {
    let _guard = plx_base::testlock::serial();
    let mut p = picker(None);
    p.stream_error = true;
    p.stream_choices.clear();
    { let f = p.stream_form(); p.menu.form_mut().set(f, None); }
    let mut present = plx_machine::present::Present::default();
    let mut buf = Vec::new();
    {
        let mut fx: plx_machine::machine::Effects<'_, focus_and_hit::HostFixture> =
            plx_machine::machine::Effects::new(&mut buf, plx_machine::machine::MachineId::Input, &mut present);
        p.commit(RETRY_KEY.0, &mut fx);
    }
    assert!(!p.stream_error, "the fault clears while the retry is in flight");
    assert!(p.stream_pending, "the loading caption returns");
    assert!(p.stream_mode, "the panel stays open");
    assert!(buf.iter().any(|s| matches!(&s.fx, plx_machine::machine::Fx::App(
        AppFx::Nuvio(crate::registry::NuvioReq::Streams { retry: true, .. })))),
        "Retry emits the shim bypass, not a plain poll");
}

/// Fork Nuvio: the panel opens before the shim answers, so its one focus group is empty at
/// `Enter` and the engine refuses to seat a cursor. When the answer first fills the addon list the
/// panel must ask the engine to seat focus on the opening row — otherwise the first DOWN is spent
/// seating row 0 and the viewer has to press DOWN twice to reach the second addon (owner report).
#[test]
fn the_first_addon_landing_seats_focus_on_the_opening_row() {
    let _guard = plx_base::testlock::serial();
    let mut p = AltSourcesScreen::new(
        EntryId(7),
        AltSourcesArg {
            host: InstanceId(1), sid: sid(1), rk: "10012".into(),
            anchor: [0.0f32, 0.0, 100.0, 40.0].map(f32::to_bits), nuvio: true,
            opener: None, // Fork Nuvio: no opener — the sheet path.
            grows: false,
            consume: false,
        },
        test_store().view(),
    );
    let cx = fixture_cx(None); // a fresh surface: the engine never seated the empty group
    let mut present = plx_machine::present::Present::default();
    let is_seat = |s: &plx_machine::machine::Stamped<HostFixture>| matches!(
        &s.fx,
        plx_machine::machine::Fx::Deliver(_, plx_machine::machine::Delivery::Screen(ScreenEvent::Enter(
            plx_ui::screen::Enter::Fresh { focus: plx_ui::screen::FocusTarget::Elem(_) }
        )))
    );

    // Mount while the group is empty: no row, so no seat.
    {
        let mut buf = Vec::new();
        let mut fx = plx_machine::machine::Effects::new(&mut buf, plx_machine::machine::MachineId::Input, &mut present);
        assert_eq!(Machine::step(&mut p, &ScreenEvent::Mount, &cx, &mut fx), Handled::Yes);
        assert!(buf.iter().all(|s| !is_seat(s)), "nothing to seat before the addons land");
    }

    // The answer that first fills the list.
    let choice = |index: usize, label: &str, addon: &str| plx_plex::plex::nuvio::StreamChoice {
        index, label: label.into(), addon: Some(addon.into()), ..Default::default()
    };
    let mut buf = Vec::new();
    {
        let mut fx = plx_machine::machine::Effects::new(&mut buf, plx_machine::machine::MachineId::Input, &mut present);
        let answer = NuvioResult::Streams(Some(plx_plex::plex::nuvio::StreamList {
            complete: true,
            streams: vec![choice(3, "4k DV", "Torrentio"), choice(5, "1080p", "Sootio")],
            ..Default::default()
        }));
        let ev = ScreenEvent::Async(plx_machine::machine::RequestId(1), AppMsg::Nuvio(answer));
        assert_eq!(Machine::step(&mut p, &ev, &cx, &mut fx), Handled::Yes);
    }
    let seat = buf.iter().find_map(|s| match &s.fx {
        plx_machine::machine::Fx::Deliver(_, plx_machine::machine::Delivery::Screen(ScreenEvent::Enter(
            plx_ui::screen::Enter::Fresh { focus: plx_ui::screen::FocusTarget::Elem(key) }
        ))) => Some(*key),
        _ => None,
    }).expect("the landing seats focus on the opening row");
    assert_eq!(seat.entry, p.entry);
    assert_eq!(seat.elem, p.form().selected_key().unwrap().0, "row 0 is the opening addon");

    assert_eq!(buf.iter().filter(|s| is_seat(s)).count(), 1, "exactly one seat on the first landing");

    // A later poll (rows already present) must not re-seat and yank the cursor off the addon the
    // viewer is on. Re-arm the fence through Mount, then deliver another answer.
    let req2 = {
        let mut buf2 = Vec::new();
        let mut fx = plx_machine::machine::Effects::new(&mut buf2, plx_machine::machine::MachineId::Input, &mut present);
        Machine::step(&mut p, &ScreenEvent::Mount, &cx, &mut fx);
        p.stream_req
    };
    let mut buf3 = Vec::new();
    {
        let mut fx = plx_machine::machine::Effects::new(&mut buf3, plx_machine::machine::MachineId::Input, &mut present);
        let answer = NuvioResult::Streams(Some(plx_plex::plex::nuvio::StreamList {
            complete: true,
            streams: vec![choice(3, "4k DV", "Torrentio"), choice(5, "1080p", "Sootio")],
            ..Default::default()
        }));
        let ev = ScreenEvent::Async(plx_machine::machine::RequestId(req2), AppMsg::Nuvio(answer));
        Machine::step(&mut p, &ev, &cx, &mut fx);
    }
    assert!(buf3.iter().all(|s| !is_seat(s)), "a later poll must not re-seat");
}
}

// Fork Nuvio: the two-level Streams picker. All of this is pure over the captured
// `StreamList`; the only writes are effects, so no worker or registry is needed to host-test it.
fn two_addons() -> Vec<plx_plex::plex::nuvio::StreamChoice> {
    let choice = |index: usize, label: &str, addon: &str| plx_plex::plex::nuvio::StreamChoice {
        index, label: label.into(), addon: Some(addon.into()), ..Default::default()
    };
    vec![choice(3, "4k DV", "Torrentio"), choice(5, "1080p", "Sootio"), choice(7, "720p", "Torrentio")]
}

/// The panel with the list already landed: addon list (`None`) or one addon's page (`Some`).
fn picker(page: Option<usize>) -> AltSourcesScreen {
    let mut p = panel(sid(0), "0");
    p.stream_mode = true;
    p.stream_choices = two_addons();
    p.rebuild(Sel::Keep, test_store().view());
    if let Some(lead) = page {
        let pages = plx_appkit::source_list::addon_pages(&p.stream_choices);
        if let Some(group) = pages.iter().position(|g| g.lead == lead) {
            p.push_stream_page(group);
        }
    }
    p
}

fn ids(p: &AltSourcesScreen) -> Vec<AltId> {
    (0..p.form().table.n_rows() as usize).filter_map(|i| p.form().id_at(i).cloned()).collect()
}

#[test]
fn the_streams_picker_lists_addons_first_and_then_one_addons_streams() {
    let _serial = plx_base::testlock::serial();
    let p = picker(None);
    let pages = plx_appkit::source_list::addon_pages(&p.stream_choices);
    let shape: Vec<(&str, usize, Vec<usize>)> =
        pages.iter().map(|g| (g.name.as_str(), g.lead, g.rows.clone())).collect();
    assert_eq!(shape, vec![("Torrentio", 3, vec![0, 2]), ("Sootio", 5, vec![1])],
        "groups in ranked order, each named by its lead stream's ranked index");

    let rows = &p.form().table.sections[0].rows;
    let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
    assert_eq!(labels, ["Torrentio", "Sootio"], "the first level lists addons, not streams");
    let counts: Vec<Option<String>> = rows.iter().map(|r| r.value.clone()).collect();
    assert_eq!(counts, [Some("2".into()), Some("1".into())], "each states its stream count");
    assert_eq!(p.form().table.title(), None, "the first level carries no band");
    assert_eq!(ids(&p).len(), 2);

    let p = picker(Some(5));
    assert_eq!(p.form().table.title().as_deref(), Some("Sootio"), "the band names the addon");
    let rows = &p.form().table.sections[0].rows;
    let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
    assert_eq!(labels, ["1080p"], "only that addon's stream");
    assert!(!rows[0].detail.contains("Sootio"), "the row does not repeat the band");
}

#[test]
fn the_picker_drills_in_and_back_out_with_the_shared_page_slide() {
    use plx_base::fontcov::advances::ShippedMeasure;

    let _serial = plx_base::testlock::serial();
    let mut p = picker(None);
    p.menu.step(plx_ui::menu::Event::Tick { dt: 1.0 / 60.0, measure: &ShippedMeasure, focus: None }, &mut &mut |_: Option<usize>| None);
    assert!(!p.menu.motion().transitioning(), "a fresh panel is at rest");

    // an addon row is a Nav row: a press pushes a page, it does not leave the panel
    assert_eq!(
        p.form().index_of_key(RowKey(1)).and_then(|i| p.form().activate(i)),
        Some(plx_ui::form::Activation::Push(5)),
    );
    p.menu.form_mut().table.sel = 1;
    p.push_stream_page(1);
    assert_eq!(p.stream_page(), Some(5), "named by the addon's first RANKED index");
    assert_eq!(p.form().table.title().as_deref(), Some("Sootio"));
    assert_eq!(p.menu.top(), Some(5), "one page is banked on the shared Menu");
    assert!(p.menu.motion().sliding(), "a push slides the pages");
    assert!(p.menu.motion().live_dx() > 0.0, "the arriving page comes in from the right");
    assert_eq!(p.form().selected_id(), Some(&AltId::stream(5)), "the page opens on its first stream");
    assert_eq!(p.menu.pages().next().map(|s| s.return_id.clone()), Some(AltId::addon(1, "Sootio")));

    let mut n = 0;
    while p.menu.motion().transitioning() {
        p.menu.step(plx_ui::menu::Event::Tick { dt: 1.0 / 60.0, measure: &ShippedMeasure, focus: None }, &mut &mut |_: Option<usize>| None);
        n += 1;
        if n > 240 { panic!("the push never settles"); }
    }
    assert_eq!(p.menu.motion().live_dx(), 0.0);

    assert!(p.pop_stream_page(), "BACK pops the page");
    assert_eq!(p.stream_page(), None);
    assert_eq!(p.form().table.title(), None, "the band goes with the page");
    assert_eq!(p.menu.depth(), 0, "the stack is empty again");
    assert!(p.menu.motion().sliding(), "a pop slides the pages back");
    assert!(p.menu.motion().live_dx() < 0.0, "the arriving page comes in from the left");
    assert_eq!(p.form().selected_id(), Some(&AltId::addon(1, "Sootio")), "the opener comes back focused");
    assert!(!p.pop_stream_page(), "there is nothing to pop at the first level");
}

#[test]
fn a_pop_whose_addon_was_dropped_by_a_rerank_goes_back_up() {
    let _serial = plx_base::testlock::serial();
    let mut p = picker(None);
    p.menu.form_mut().table.sel = 1;
    p.push_stream_page(1);
    assert_eq!(p.stream_page(), Some(5));

    p.stream_choices = p.stream_choices.into_iter()
        .filter(|c| c.addon.as_deref() != Some("Sootio")).collect();
    p.rebuild(Sel::Keep, test_store().view());

    assert_eq!(p.stream_page(), None, "the emptied page goes back up");
    assert_eq!(p.menu.depth(), 0);
    assert_eq!(p.form().selected_id(), Some(&AltId::addon(0, "Torrentio")),
        "the fallback is the first surviving row, not the dropped opener");
}

#[test]
fn an_untagged_stream_gets_the_fallback_heading() {
    let untagged = vec![plx_plex::plex::nuvio::StreamChoice {
        index: 9, label: "720p".into(), addon: None, ..Default::default()
    }];
    assert_eq!(
        plx_appkit::source_list::addon_pages(&untagged),
        vec![plx_appkit::source_list::AddonPage {
            name: plx_appkit::source_list::untagged_source().to_string(),
            lead: 9, rows: vec![0],
        }],
    );
}

/// A pick while addons are still answering emits the addressed Select effect: the shim commits
/// from its own slot, so a loading caption is no reason to refuse the viewer's choice.
#[test]
fn a_stream_pick_leaves_as_an_effect_while_addons_are_still_answering() {
    use plx_machine::machine::Effects;

    let _serial = plx_base::testlock::serial();
    let mut p = picker(Some(5));
    p.stream_pending = true;
    let mut present = plx_machine::present::Present::default();
    let mut buf = Vec::new();
    {
        let mut fx: Effects<'_, focus_and_hit::HostFixture> =
            Effects::new(&mut buf, plx_machine::machine::MachineId::Input, &mut present);
        p.commit(5, &mut fx);
    }
    assert!(p.stream_selecting, "a second pick is now refused until the answer lands");
    assert!(buf.iter().any(|s| matches!(&s.fx, plx_machine::machine::Fx::App(
        AppFx::Nuvio(crate::registry::NuvioReq::Select { index: 5, .. })))), "the pick is a typed effect, not IO");
}

/// **Every app-owned run of the *Also available* panel fits its column, in every shipped
/// language.** Built through the real [`rows`] (from copies) and the same [`form_for`] the
/// screen draws from; the library and a friend's name are server/user text and exempt, so what is
/// judged is the "This account" sub-line and the runtime read-out, at the shared [`MENU_MAX_W`] cap.
#[test]
fn every_app_owned_run_fits_the_panel_in_every_language() {
    use plx_os::i18n::{language_on_this_thread_for_test, SHIPPED};
    let mut list = Vec::new();
    for (i, dur_ms) in [0_i64, 60_000, 7_020_000, 360_000_000].into_iter().enumerate() {
        let mut own = copy(i as u16, "Movies", "", &format!("{i}"), "4k");
        own.dur_ms = dur_ms;
        let mut friend = copy(i as u16 + 10, "Films", "a-friend-with-a-long-plex-handle", &format!("{}", i + 10), "1080");
        friend.dur_ms = dur_ms;
        list.extend([own, friend]);
    }
    let built = rows(&list, sid(0), "0");
    // The cap check needs a fixture whose SERVER text (a friend's handle) is short: the long handle
    // above is exempt from the ellipsis test but would count toward `measured_width`.
    let short: Vec<_> = list.iter().cloned().map(|mut c| {
        if c.owner.is_some() { c.owner = Some("friend".into()); }
        c
    }).collect();
    let short_built = rows(&short, sid(0), "0");
    let mut out = Vec::new();
    for language in SHIPPED {
        let _guard = language_on_this_thread_for_test(language);
        let mut table = plx_ui::table::TableView::new();
        table.set_sections(vec![section_for(&built)], 0, false);
        let mut capped = plx_ui::table::TableView::new();
        capped.set_sections(vec![section_for(&short_built)], 0, false);
        out.extend(capped.menu_cap_failure(&plx_base::fontcov::advances::ShippedMeasure, language.tag()));
        out.extend(table.app_fit_failures(MENU_MAX_W, language.tag()));
        out.extend(table.app_fit_failures_hugged(language.tag()));
    }
    plx_ui::table::assert_no_fit_failures(&out);
}

/// The two levels hold their rows in every shipped language. The addon names, stream labels and
/// technical facts are server text, but the fallback heading and the loading/failure notes are
/// ours, and a drill-in page must fit the same panel as the addon list.
#[test]
fn the_streams_picker_pages_fit_the_panel_in_every_language() {
    use plx_base::fontcov::advances::ShippedMeasure;
    use plx_os::i18n::{language_on_this_thread_for_test, SHIPPED};

    let _serial = plx_base::testlock::serial();
    let untagged = vec![plx_plex::plex::nuvio::StreamChoice {
        index: 1,
        label: "1080p".into(),
        video_codec: Some("h264".into()),
        audio_codec: Some("eac3".into()),
        size_bytes: Some(15_000_000_000),
        bitrate_kbps: Some(12_345),
        ..Default::default()
    }];
    let mut out = Vec::new();
    for language in SHIPPED {
        let _guard = language_on_this_thread_for_test(language);
        for page in [None, Some(5)] {
            let p = picker(page);
            out.extend(p.form().table.menu_cap_failure(&ShippedMeasure, language.tag()));
            out.extend(p.form().table.app_fit_failures(MENU_MAX_W, language.tag()));
            out.extend(p.form().table.app_fit_failures_hugged(language.tag()));
        }
        let mut p = picker(None);
        p.stream_choices = untagged.clone();
        { let f = p.stream_form(); p.menu.form_mut().set(f, None); }
        out.extend(p.form().table.menu_cap_failure(&ShippedMeasure, language.tag()));
        out.extend(p.form().table.app_fit_failures(MENU_MAX_W, language.tag()));
        out.extend(p.form().table.app_fit_failures_hugged(language.tag()));
    }
    plx_ui::table::assert_no_fit_failures(&out);
}

/// The second level's title band is a pointer-only stop that pops one page; the engine never
/// seats a D-pad focus on it, so its key lives outside the form's row range.
#[test]
fn clicking_the_addon_title_band_pops_one_page() {
    use plx_machine::machine::Effects;

    let _serial = plx_base::testlock::serial();
    let mut p = picker(None);
    p.menu.form_mut().table.sel = 1;
    p.push_stream_page(1);
    assert_eq!(p.stream_page(), Some(5));
    let cx = focus_and_hit::fixture_cx(None);
    let mut present = plx_machine::present::Present::default();
    let mut buf = Vec::new();
    {
        let mut fx: Effects<'_, focus_and_hit::HostFixture> =
            Effects::new(&mut buf, plx_machine::machine::MachineId::Input, &mut present);
        assert_eq!(Machine::step(&mut p, &ScreenEvent::Activate(plx_ui::page_stack::TITLE_KEY), &cx, &mut fx), Handled::Yes);
    }
    assert_eq!(p.stream_page(), None, "the title band walks back one level");
    assert_eq!(p.form().selected_id(), Some(&AltId::addon(1, "Sootio")), "the opener is restored");
}

/// A BACK out of a drill-in leaves the engine holding a focus key from the page that just left.
/// `pop_stream_page` restores the cursor onto the opener; `reconcile` must honour that restored
/// selection instead of falling back to the list's first row (which read as "snapped to the top").
#[test]
fn a_pop_reconciles_focus_to_the_opener_not_the_first_row() {
    use plx_machine::machine::FocusKey;

    let _serial = plx_base::testlock::serial();
    let mut p = picker(None);
    p.menu.form_mut().table.sel = 1;
    p.push_stream_page(1);
    let stale = FocusKey { entry: p.entry, elem: 5 }; // the stream row we drilled into
    assert!(p.pop_stream_page());
    assert_eq!(p.form().selected_id(), Some(&AltId::addon(1, "Sootio")));

    let cx = focus_and_hit::fixture_cx(Some(stale));
    let got = <AltSourcesScreen as Focusable<focus_and_hit::HostFixture>>::reconcile(&p, stale, &cx);
    assert_eq!(got.elem, 1, "focus returns to the addon row the viewer opened, not row 0");
}
