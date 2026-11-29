//! **Also available** — the same film held by more than one source, as a list you can walk into.
//!
//! Deliverable E of the Shared Sources design (`docs/shared-servers.md` §6): when a second pinned
//! source also holds the item on screen, the detail page's actions row grows an *Also available*
//! pill with a trailing chevron, and it opens this panel — a `TableView` on the panel ground
//! (`widgets::panel_ground`), the same object the Library's Sort and Filter chips open one page over.
//!
//! **A `Style::Compact` surface on the container tree** since restructure phase 10 (§6.2): the
//! anchored menu the Library's chips already are. The container owns its PHASE and its appear
//! spring; the surface owns input while it is `Opening | Open`; and its ANCHOR — the drawn rect of
//! the pill that opened it — rides on its [`AltSourcesArg`] exactly as `LibraryMenuArg`'s does,
//! which is what retired a `static mut ANCHOR: PanelAnchor` holding a `Rect` (a geometry static is
//! never an allowlistable render cache, §15.2).
//!
//! Its rows use all FOUR of that cell's content places — the leading mark, the label over its
//! sub-line, the trailing read-out, and the right-aligned badge:
//!
//! | mark | label | sub-line | read-out | badge |
//! |---|---|---|---|---|
//! | ✓ | `Movies`    | `This account` | `1h 57m` | `1080p` |
//! |   | `Film Club` | `friend`       | `1h 57m` | `4K`    |
//!
//! # The four calls this module implements, and why each is not the obvious thing
//!
//! **A CONTROL in the actions row, not a section of the page.** An item on several servers is a
//! rare fact; a permanent band would spend a whole row on nothing on every other page in the
//! library. So the list is behind a button, and the button itself is drawn ONLY when a second
//! pinned source holds this item — the same "with one source, none of this is drawn" rule the
//! shelf heading's annotation implements as absence rather than as a branch that draws nothing
//! visible. **That gate is `metadata::alt_available`, asked by the PAGE about its own item**, and
//! it is deliberately not a question about this panel: a screen must never have to mount a surface
//! to find out how many columns its own footer has.
//!
//! **The tick marks the copy you are on now**, and the badge is the RESOLUTION class — the
//! vocabulary the hero's badges row already speaks (`ui::fmt::resolution`, one spelling of "4K" in
//! the product). A row is `[library] [owner · runtime] [class]`: the label answers *which library*,
//! the sub-line *whose*, the badge *what you would get*.
//!
//! **OK NAVIGATES.** It opens that server's own page for the film; it does not swap the copy under
//! you. That is also what settles the per-server progress problem: **a RESUME POSITION does not
//! travel between servers** — it is about a file you are streaming from one host — so a design that
//! switched the copy in place would have had to explain a resume position that jumped. Navigating
//! makes it self-evident: you are on a different page, and it says where you are in *that* copy.
//! Like every other menu here this surface only REPORTS the choice; it delivers
//! [`AppMsg::AltSourceOpen`] to the Detail instance named by its argument and the PAGE performs the
//! navigation, which is `LibraryMenu`'s shape and keeps one owner of "what a press means here".
//!
//! This paragraph said "watch state does not travel between servers" flat, and half of that stopped
//! being true when [`plx_data::viewstate`] began fanning a Mark as Watched out over every source
//! holding the guid. The two halves are not the same claim and the split is the whole point: the
//! **watched flag follows the TITLE** (having seen a film is not a fact about a host), while the
//! **offset stays with the copy**. Nothing here changed — this panel still navigates rather than
//! swaps, for the reason above, which is about the offset.
//!
//! **Ordering is the copy that PLAYS first**, then what a viewer would prefer: higher quality
//! first, and at equal quality yours before a friend's, because yours cannot go offline mid-film.
//! The design's own example pins the first clause against the second — a 1080p copy you are
//! standing on sorts above a friend's 4K one.
//!
//! Explicitly rejected, and not to be re-introduced: merging the copies invisibly and playing the
//! best one (it is what makes a film disappear when a friend goes offline, with no way to see why);
//! a permanent section on the page; switching the copy silently on OK.
//!
//! # Where the copies come from
//!
//! **The identity is the `guid` (`plex://movie/…`), never the `ratingKey`.** Every item-shaped
//! integer in Plex is server-local and starts at 1, so both servers in this household have a
//! `ratingKey` 4 and a section 1 (`docs/shared-servers.md` §1). Matching on one would confidently
//! offer a different film — which is why the STORE is ADDRESSED on the `(server, ratingKey)` PAIR:
//! a resolve outliving the page that asked for it is the normal case, not the exotic one. The
//! store, the cross-source resolve that fills it and the headless `/tmp/plxnative-shared` stand-in
//! all live in `plx_data::metadata`, beside the detail fetch whose landing kicks them; this module
//! ORDERS, MARKS and DRAWS and owns nothing else.
//!
//! **Rows are a SNAPSHOT, refreshed against a stamp.** `TableView` is built once and drawn from,
//! so a correction reaching the store — a re-described source's credit, a revoked share — has to
//! be carried the last step by rebuilding. The stamp is the row list itself, so a rebuild happens
//! exactly when the drawn content would differ, and the ORDER moves with the text (the credit is
//! the own-before-a-friend's tiebreak, so a corrected panel can legitimately swap two of its rows).
//! The cursor is KEPT across a rebuild rather than re-seated on the tick: the rows can re-order
//! beneath it, which is a smaller surprise than the cursor jumping mid-interaction.

use std::borrow::Cow;

use plx_data::metadata::AltCopy;
use plx_plex::plex::ServerId;
// Fork Rofocale11: `AppFx`/`NuvioResult` carry the shim effect and its addressed answer; `RequestId`
// fences that answer to the one request this panel has in flight.
use crate::registry::{AppFx, AppLike, AppMsg, ContentArg, NuvioResult, PageMemory};
use plx_ui::a11y::{A11y, A11yPath};
use plx_ui::frame::Budget;
use plx_machine::machine::{
    Canon, Cx, Delivery, Edge, Effects, EntryId, FocusKey, Fx, GroupId, Handled, InputKind,
    InstanceId, Key, LogicalState, Machine, MachineId, NavOp, RequestId,
};
use plx_ui::screen::{
    Activate, At, AxisMask, Dir, DrawFrame, EdgeRule, ElemKind, Enter, FocusSource, FocusTarget,
    Focusable, GroupKind, GroupSpec, Hover, HitSource, Placed, RenderStrategy, Screen, ScreenEvent,
    Scrim, Seat, Step, Stop,
};
use plx_ui::form::{Form, FormSection, FormTable, RowKey, RowKind};
// Fork Rofocale11: the two-level Streams picker stands on the same drill-in machinery the player's
// Subtitles/More menus and the Library's menu use — PageStack remembers the opener, PanelMotion
// slides the pages. Neither performs IO; both are pure state stepped from Tick's `dt`.
use plx_ui::page_stack::{self, PageStack};
use plx_ui::panel_motion::PanelMotion;
use plx_ui::table::{Badge, Row, TableView};
use plx_ui::{theme, Rect};

/// The fields [`AltSourcesScreen::write`] canonicalises, for the recorder's shape pin (§5.4). The
/// selected ROW is in it deliberately: this panel's UP/DOWN changes nothing else in the app, so
/// without it a replay grades the panel opening and closing and nothing between.
pub const SHAPE: [&str; 2] = [
    // Fork Rofocale11: the arg carries the captured `nuvio` capability; `streams.req` is the
    // correlation of the one in-flight shim effect (0 = none), replacing the old worker mailbox.
    "AltSourcesScreen{arg:AltSourcesArg{host:u32,sid:u32,rk:str,anchor:[u32;4],nuvio:bool},rows:[{sid:u32,rk:str,label:str,detail:str,value:opt<str>,badge:opt<str>,checked:bool}],sel:i32,table:TableViewMotion,streams:{mode:bool,pending:bool,error:bool,attempts:u32,req:u32,page:opt<u32>,root:opt<str>,rows:[{index:u32,label:str,detail:str}]}",
    TableView::MOTION_SHAPE,
];

/// What the container is asked to present.
///
/// `host` is the Detail instance the choice is reported back to; it rides on the argument rather
/// than being looked up, for `LibraryMenuArg`'s reason — the entry outlives any one frame's idea of
/// which page is on top. `sid`/`rk` are the copy the page is STANDING ON: the tick's other half,
/// and the pair the addressed store is read with.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AltSourcesArg {
    pub host: InstanceId,
    pub sid: ServerId,
    pub rk: String,
    /// Bit-preserving rest rectangle of the pill that opened it; valid in canonical arguments
    /// without float equality.
    pub anchor: [u32; 4],
    // Fork Rofocale11: whether this item's server is a Nuvio backend, captured by the application
    // when the surface was presented (see `ContentPanel::surface`). A plain input; no registry read.
    pub nuvio: bool,
}

impl LogicalState for AltSourcesArg {
    fn write(&self, c: &mut Canon) {
        c.u32(self.host.0).u32(u32::from(self.sid.raw())).str(&self.rk).bool(self.nuvio);
        for value in self.anchor {
            c.u32(value);
        }
    }
    fn probe(&self, out: &mut String) {
        out.push_str("alt_sources_arg");
    }
}

// ---- geometry --------------------------------------------------------------------------------

/// The pinned ~20px corner radius, the item menu's.
const PANEL_RAD: f32 = 20.0;
/// How far the panel rises into place, matching those same chip menus. The container's appear
/// spring drives it now (`DrawFrame::page_alpha` IS `Surface::motion.appear`), so the translate is
/// applied here rather than by `Popover::painter`; at rest it contributes nothing, which is what
/// makes a settled capture of this panel byte-identical across the conversion.
const RISE: f32 = plx_ui::popover::Popover::RISE;

// ---- the model (pure) ------------------------------------------------------------------------

/// A copy's quality, as SCAN LINES — the ordering's second key.
///
/// It reads the same three fields `ui::fmt::resolution` badges the row with, in the same
/// precedence (the server's own class first, the stored frame size only as its fallback), so the
/// ladder the eye sees on the badges and the order the rows are in cannot disagree. Saturating,
/// because these are wire values through the lenient `de_i64` and a garbage 19-digit height must
/// not overflow into a top-of-list sort key.
fn scan_lines(c: &AltCopy) -> i64 {
    let r = c.res.trim().to_ascii_lowercase();
    match r.as_str() {
        "" => {}
        "8k" => return 4320,
        "4k" => return 2160,
        "sd" => return 480,
        _ if r.chars().all(|ch| ch.is_ascii_digit()) => return r.parse::<i64>().unwrap_or(0),
        _ => {}
    }
    if c.height > 0 {
        c.height
    } else {
        c.width.saturating_mul(9) / 16
    }
}

/// One drawn row, resolved: what it says and where OK goes. The panel builds its `TableView` from
/// these and nothing else, so the ordering, the tick and the destination map are ONE list.
#[derive(Clone, Debug, PartialEq)]
pub struct AltRow {
    /// the library, on that source
    pub label: String,
    /// whose copy it is: `"This account"` / `"friend"`
    pub detail: String,
    /// `detail` is this app's own "This account" word (`true`), not another person's name (`false`,
    /// user text) — which of the two the sub-line's text-fit check may hold to account.
    pub own_detail: bool,
    /// the runtime, for the row's trailing read-out — `None` for a copy the server sent no
    /// duration for, which then says nothing rather than "0m"
    pub value: Option<String>,
    /// the resolution class, or `None` for a copy the server described no video for
    pub badge: Option<String>,
    /// the copy the page is on NOW — the picker's tick
    pub checked: bool,
    pub sid: ServerId,
    pub rk: String,
}

/// What the sub-line calls a source with no owner: the signed-in account's own server. A PERSON in
/// every case, which is the design's rule for every browsing surface — the machine name never
/// appears outside the Sources list.
fn own_account() -> &'static str { plx_os::i18n::msg::browse_account_own() }

/// Build the panel's rows from `list`, given the copy the page is standing on (`here_sid` +
/// `here_rk`). PURE — every ordering and marking decision in this module is here, and the host
/// suite drives it directly.
///
/// **Exactly one row is ticked**, by construction: the mark is placed on the FIRST copy matching
/// the page's own (server, ratingKey), so a producer that listed the same copy twice still yields
/// one "you are here" rather than two. A list with no such copy is ticked nowhere at all — which
/// is the honest answer while a landing is being reconciled, and never two.
///
/// The order is the design's: the copy that plays first, then higher quality, then yours before a
/// friend's, then by library name so the list cannot reshuffle between two frames that resolved
/// the same facts.
pub fn rows(list: &[AltCopy], here_sid: ServerId, here_rk: &str) -> Vec<AltRow> {
    // `same_item`, not a hand-rolled `&&`: it is the one place the pair rule lives, and its own doc
    // promises every stored-item lookup routes through it. These two sites were the last that did
    // not — and they are the ones that decide which row wears the tick and which press does nothing.
    let here = list
        .iter()
        .position(|c| plx_plex::plex::same_item((c.sid, &c.rk), (here_sid, here_rk)));
    let mut idx: Vec<usize> = (0..list.len()).collect();
    idx.sort_by(|&a, &b| {
        let (ca, cb) = (&list[a], &list[b]);
        // `false` sorts before `true`, so each key is written as "the one that loses"
        (
            here != Some(a),
            std::cmp::Reverse(scan_lines(ca)),
            ca.owner.is_some(),
            &ca.library,
        )
            .cmp(&(
                here != Some(b),
                std::cmp::Reverse(scan_lines(cb)),
                cb.owner.is_some(),
                &cb.library,
            ))
    });
    idx.into_iter()
        .map(|i| {
            let c = &list[i];
            let who = c.owner.as_deref().unwrap_or(own_account());
            AltRow {
                label: c.library.clone(),
                detail: who.to_string(),
                own_detail: c.owner.is_none(),
                // a copy the server sent no duration for leaves the read-out slot EMPTY rather
                // than claiming "0m" — the same rule the sub-line's dangling separator followed
                // while the runtime was part of it
                value: (c.dur_ms > 0).then(|| plx_ui::fmt::duration(c.dur_ms)),
                badge: plx_ui::fmt::resolution(&c.res, c.width, c.height),
                checked: here == Some(i),
                sid: c.sid,
                rk: c.rk.clone(),
            }
        })
        .collect()
}

/// One row's drawing: its four content places. The tick is WHICH copy you are on, the label WHICH
/// LIBRARY (a server's name), the sub-line WHOSE (another person's name, or this app's "This
/// account"), the read-out HOW LONG and the badge WHAT YOU GET.
fn row_for(r: &AltRow) -> Row {
    let mut row = Row::new(r.label.clone()).server_label().detail(r.detail.clone()).checked(r.checked);
    if !r.own_detail {
        row = row.server_detail();
    }
    if let Some(v) = &r.value {
        row = row.value(v.clone());
    }
    if let Some(b) = &r.badge {
        row = row.badge(Badge::Text(b.clone()));
    }
    row
}

/// What OK on the highlighted row does.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    None,
    /// Open `rk` on server `sid` — that copy's own page. Never a swap of the copy in place.
    Open { sid: ServerId, rk: String },
    // Fork Rofocale11: the Streams picker's two levels. A drill-in reports nothing to the Detail
    // page; only a stream pick does, and that is an addressed effect (never IO in this machine).
    /// First level: drill into one addon's streams, by its position in `source_list::addon_pages`.
    Addon(usize),
    /// Second level: select this stream (the shim's ranked index) through the shim worker.
    Stream(usize),
    // Fork Rofocale11: a faulted fan-out is not an empty catalog. The row that carries this
    // re-arms the SAME typed effect with the shim's `retry` flag, the way the player's Streams
    // menu does, so the viewer never has to close the panel to try again.
    Retry,
}

/// What one row's OK means, decided once when the row is declared, so the "the row you are on is
/// not a destination" rule is host-testable and no press ever indexes a list.
pub fn action_for(row: &AltRow, here_sid: ServerId, here_rk: &str) -> Action {
    if plx_plex::plex::same_item((row.sid, &row.rk), (here_sid, here_rk)) || row.rk.is_empty() {
        return Action::None;
    }
    Action::Open {
        sid: row.sid,
        rk: row.rk.clone(),
    }
}

/// A row's identity: the copy it names (server + ratingKey) and, for a producer that listed the
/// same copy twice, which occurrence — a duplicate is a second row, never a second identity
/// collision. Selection across a rebuild follows this, not a position.
#[derive(Clone, Debug, PartialEq)]
pub struct AltId {
    sid: ServerId,
    rk: String,
    nth: usize,
}

impl AltId {
    /// The identity of the row at `pos` of `rows`.
    fn of(rows: &[AltRow], pos: usize) -> Self {
        let r = &rows[pos];
        let nth = rows[..pos].iter().filter(|o| o.sid == r.sid && o.rk == r.rk).count();
        AltId { sid: r.sid, rk: r.rk.clone(), nth }
    }

    // Fork Rofocale11: the Streams picker's rows use the SAME identity type: `sid` names nothing
    // and `rk` carries a marker. An addon is keyed by name as well as group position (a re-ranked
    // list must not rename the page under the cursor); a stream by the shim's own ranked index.
    fn addon(group: usize, name: &str) -> Self {
        AltId { sid: ServerId::default(), rk: format!("addon|{group}|{name}"), nth: 0 }
    }
    fn stream(index: usize) -> Self {
        AltId { sid: ServerId::default(), rk: format!("stream|{index}"), nth: 0 }
    }
    // Fork Rofocale11: a fixed identity for the failure row; it is not a source and must never
    // collide with an addon (`addon|…`) or a ranked stream (`stream|…`) key.
    fn retry() -> Self {
        AltId { sid: ServerId::default(), rk: "retry|streams".into(), nth: 0 }
    }
}

/// Fork Rofocale11: the failure row's focus key — above any ranked stream index but below the
/// form's key ceiling.
const RETRY_KEY: RowKey = RowKey(1_073_741_823);

/// The panel's one section, declared from the resolved rows alone (pure, so the text-fit suite
/// drives it): every row carries its own destination ([`action_for`]). The dynamic rows' focus key
/// is their position in the list (docs/settings-form.md, "Dynamic rows"): the list is one
/// unheaded section whose length and order the store decides.
pub fn form_for(rows: &[AltRow], here_sid: ServerId, here_rk: &str) -> Form<AltId, Action, Action> {
    let mut sec = FormSection::new("");
    for (pos, r) in rows.iter().enumerate() {
        let id = AltId::of(rows, pos);
        sec = sec.item_keyed(id, RowKey(pos as u32), RowKind::Choice, action_for(r, here_sid, here_rk), row_for(r));
    }
    Form::new().section(sec)
}

// ---- the surface -----------------------------------------------------------------------------

/// Where the selection lands when the table is rebuilt.
enum Sel {
    /// Opening: on the copy you are on — the row the tick is against — because that is where the
    /// eye already is, and one DOWN from it is the alternative.
    OnTheCopyYouAreOn,
    /// Rebuilding under an OPEN panel: leave the cursor where the user put it.
    Keep,
}

pub struct AltSourcesScreen {
    entry: EntryId,
    arg: AltSourcesArg,
    /// The rows the `TableView` and `dests` were built from — the rebuild stamp (module doc).
    rows: Vec<AltRow>,
    /// The table and what each row does, replaced together ([`form_for`] / [`Self::stream_form`]).
    pub form: FormTable<AltId, Action, Action>,
    stream_choices: Vec<plx_plex::plex::nuvio::StreamChoice>,
    // Fork Rofocale11: correlation of the one outstanding Nuvio shim effect (0 = none). The answer
    // comes back as an addressed `AppMsg::Nuvio`; this fence drops a reply the panel no longer owns.
    stream_req: u32,
    stream_mode: bool,
    stream_pending: bool,
    stream_error: bool,
    stream_attempts: u32,
    // Fork Rofocale11: only a pick ALREADY committing refuses a second one. Addons still answering
    // are no reason to wait — the shim commits the chosen index from its own slot — so this latch
    // replaces the old `stream_pending` pick guard. Unhashed: a latch between two events.
    stream_selecting: bool,
    /// Which addon's page is showing: `None` is the addon list. NAMED by its lead ranked index so
    /// a re-rank cannot point the page at another source.
    stream_page: Option<usize>,
    /// The opener and scroll the current page pushed over, so a pop restores them exactly. The
    /// same shared `PageStack` the player's Subtitles/More menus use.
    pages: PageStack<usize, AltId>,
    /// The card's resize and page-slide motion (the player menus' `PanelMotion`). Stepped from
    /// `Tick`'s `dt`; it holds the pointer while a page is sliding.
    motion: PanelMotion,
}

impl AltSourcesScreen {
    pub fn new(entry: EntryId, arg: AltSourcesArg, meta: plx_data::metadata::MetadataView<'_>) -> Self {
        // Fork Rofocale11: the capability is an input captured by the application at presentation
        // (see `ContentPanel::surface`), not a registry read in this machine. The first stream
        // request is emitted on `Mount`, where the screen has an `Effects` to push it onto.
        let stream_mode = arg.nuvio;
        let screen = Self {
            entry,
            arg,
            rows: Vec::new(),
            form: FormTable::new(plx_ui::table_screen::BAND_BASE),
            stream_choices: Vec::new(),
            stream_req: 0,
            stream_mode,
            stream_pending: false,
            stream_error: false,
            stream_attempts: 0,
            stream_selecting: false,
            stream_page: None,
            pages: PageStack::new(),
            motion: PanelMotion::new(),
        };
        let mut screen = screen;
        screen.rebuild(Sel::OnTheCopyYouAreOn, meta);
        screen
    }

    fn next_req(&mut self) -> u32 {
        self.stream_req = self.stream_req.wrapping_add(1).max(1);
        self.stream_req
    }

    /// Fork Rofocale11: ask the application to fetch the stream list on a worker. No spawn, no
    /// registry read here — the correlation and every captured fact leave in a typed effect, and
    /// the answer returns as an addressed `AppMsg::Nuvio` (`Streams`) event.
    fn request_streams<H: AppLike>(&mut self, fx: &mut Effects<'_, H>, retry: bool) {
        self.stream_attempts += 1;
        self.stream_pending = true;
        let req = self.next_req();
        let delay_ms = if self.stream_attempts > 1 { 500 } else { 0 };
        fx.push(Fx::App(AppFx::Nuvio(crate::registry::NuvioReq::Streams {
            sid: self.arg.sid,
            rk: self.arg.rk.clone(),
            delay_ms,
            reply: crate::registry::NuvioReply { to: fx.from(), request: req },
            // Fork Rofocale11: ordinary polls respect the shim's fault backoff; the Retry row
            // (and the player menu's Retry) ask it to drop the slot and fan out again now.
            retry,
        })));
    }

    /// **The Streams picker, as the page that is showing**: the addons that answered on the first
    /// level, one addon's streams on the second. Pure over the panel's own captured list, so both
    /// pages are host-testable and no IO happens here.
    ///
    /// A row's focus key is its IDENTITY, not its position: the list is polled and re-ranked while
    /// the panel is open, so a position-keyed row would slide onto its neighbour under the cursor.
    fn stream_form(&self) -> Form<AltId, Action, Action> {
        // placeholder-exempt: this declares rows; draw() counts the visible waiting caption.
        let pages = plx_appkit::source_list::addon_pages(&self.stream_choices);
        if let Some(page) = self.stream_page {
            if let Some(group) = pages.iter().find(|g| g.lead == page) {
                let sec = group.rows.iter().fold(FormSection::new(""), |sec, pos| {
                    let choice = &self.stream_choices[*pos];
                    // the page's title band already names the addon, so the row does not repeat it
                    sec.item_keyed(AltId::stream(choice.index), RowKey(choice.index as u32),
                        RowKind::Choice, Action::Stream(choice.index),
                        plx_appkit::source_list::stream_row_with(choice, false))
                });
                return Form::new().section(sec);
            }
        }
        let mut section = pages.iter().enumerate().fold(FormSection::new(""), |sec, (group, g)| {
            // the trailing count is our arithmetic; the name is the addon's own
            let row = Row::new(g.name.clone()).server_label().value(g.rows.len().to_string());
            sec.item_keyed(AltId::addon(group, &g.name), RowKey(group as u32),
                RowKind::Nav(Action::Addon(group)), Action::Addon(group), row)
        });
        if self.stream_error {
            // Fork Rofocale11: the player's Streams drill-in already puts the shared "Retry"
            // label on a real row for exactly this case. Reuse it here instead of an inert note
            // that told the viewer to close the panel — a fault is not an empty menu.
            section = section
                .note(plx_os::i18n::msg::browse_streams_failed())
                .item_keyed(AltId::retry(), RETRY_KEY, RowKind::Choice, Action::Retry,
                    Row::new(plx_os::i18n::msg::settings_audio_retry()));
        } else if self.stream_choices.is_empty() {
            section = section.note(if self.stream_pending {
                plx_os::i18n::msg::browse_streams_loading()
            } else {
                plx_os::i18n::msg::browse_streams_empty()
            });
        }
        Form::new().section(section)
    }

    /// The second level's title band: the addon whose streams are showing, else none (the first
    /// level is the panel's own list).
    fn stream_root(&self) -> Option<String> {
        let page = self.stream_page?;
        plx_appkit::source_list::addon_pages(&self.stream_choices)
            .into_iter().find(|g| g.lead == page).map(|g| g.name)
    }

    /// Drill into one addon. The outgoing page is banked whole on the shared `PageStack` and
    /// handed to `PanelMotion::begin_slide(+1.0)`, so the pages slide instead of snapping. Nothing
    /// is reported to the Detail page: drilling is not a choice.
    fn push_stream_page(&mut self, group: usize) {
        let Some(g) = plx_appkit::source_list::addon_pages(&self.stream_choices).into_iter().nth(group)
        else { return };
        if let Some(opener) = self.form.selected_id().cloned() {
            self.pages.push(g.lead, opener, self.form.table.scroll_pos());
        }
        self.stream_page = Some(g.lead);
        let leaving = page_stack::leave_page(&mut self.form);
        self.form.open(self.stream_form(), None);
        self.form.table.set_title(self.stream_root());
        self.motion.begin_slide(leaving, 1.0);
    }

    /// Pop one page: the addon list comes back with its opener and scroll, using the same slide
    /// the player menus use. `false` at the root means the caller should dismiss the panel.
    fn pop_stream_page(&mut self) -> bool {
        if self.stream_page.take().is_none() { return false }
        let Some(saved) = self.pages.pop() else { return true };
        let leaving = page_stack::leave_page(&mut self.form);
        self.motion.begin_slide(leaving, -1.0);
        let form = self.stream_form();
        let landing = if form.contains(&saved.return_id) {
            Some(saved.return_id.clone())
        } else {
            form.slots().into_iter().flatten().next().map(|b| b.id.clone())
        };
        self.form.restore(form, landing.as_ref(), saved.scroll);
        self.form.table.set_title(None);
        true
    }

    /// The rows the store would produce right now, marked against **the server the open PAGE
    /// belongs to** and the item it is showing.
    ///
    /// The page's server, not `plex::current_server()`. Those were the same thing only while
    /// browsing a shared library also re-pointed `current`; once that stopped, opening a borrowed
    /// film left `current` on our own server, no copy matched the pair, and the panel drew **no
    /// tick at all** — owner-reported. The tick answers "which of these am I looking at", and only
    /// the page knows; since phase 10 it says so on the argument.
    fn live_rows(&self, meta: plx_data::metadata::MetadataView<'_>) -> Vec<AltRow> {
        rows(
            meta.alt_copies(self.arg.sid, &self.arg.rk),
            self.arg.sid,
            &self.arg.rk,
        )
    }

    /// Materialise the store into the table, when and only when the drawn content would differ.
    fn refresh(&mut self, meta: plx_data::metadata::MetadataView<'_>) -> bool {
        if self.stream_mode { return false; }
        let next = self.live_rows(meta);
        if next == self.rows {
            return false;
        }
        self.rows = next;
        self.rebuild(Sel::Keep, meta);
        true
    }

    fn rebuild(&mut self, sel_mode: Sel, meta: plx_data::metadata::MetadataView<'_>) {
        if matches!(sel_mode, Sel::OnTheCopyYouAreOn) {
            self.rows = self.live_rows(meta);
        }
        // A re-rank can drop the addon whose page was showing. The page cannot survive under a
        // name the list no longer has: come back up, discard the banked opener, and let the form
        // below be the addon list again.
        if self.stream_mode && self.stream_page.is_some() && self.stream_root().is_none() {
            self.stream_page = None;
            self.pages.clear();
        }
        let form = if self.stream_mode { self.stream_form() } else { form_for(&self.rows, self.arg.sid, &self.arg.rk) };
        // rows carry a sub-line — the track menu's size class, not the account popover's
        self.form.table.compact = false;
        match sel_mode {
            // leave the cursor where the user put it — on the same copy, found by identity
            Sel::Keep => {
                let held = self.form.selected_id().cloned();
                self.form.set(form, held.as_ref());
            }
            // on the copy you are on (the tick), else the first row
            Sel::OnTheCopyYouAreOn => {
                let here = self.rows.iter().position(|r| r.checked).map(|pos| AltId::of(&self.rows, pos));
                self.form.set(form, here.as_ref());
            }
        }
        // A late stream batch can rebuild the page under an open title band; keep the band naming
        // the addon the reader drilled into (or clear it if that addon vanished from the list).
        if self.stream_mode { self.form.table.set_title(self.stream_root()); }
    }

    pub fn frame(&self, measure: &dyn plx_machine::machine::Measure) -> Rect {
        let [x, y, w, h] = self.arg.anchor.map(f32::from_bits);
        plx_ui::popover::under_or_above(Rect::new(x, y, w, h), self.form.table.measured_width(measure), self.form.table.measured_height())
    }

    /// The card as laid out, unless a page slide is stretching it: `PanelMotion` caches the
    /// natural rect by the table's layout revision and springs the drawn rect toward it.
    fn natural(&self, measure: &dyn plx_machine::machine::Measure) -> Rect {
        self.motion.natural(self.form.table.layout_rev(), || self.frame(measure))
    }

    /// Step the card's resize/page slide and the table's own springs from the Tick's `dt`. No
    /// clock read here — `dt` is the only time a machine sees.
    fn step_motion(&mut self, dt: f32, measure: &dyn plx_machine::machine::Measure) {
        let natural = self.natural(measure);
        self.form.table.update(dt, natural.h);
        self.motion.step(dt, natural);
    }

    fn dismiss<H: AppLike>(&self, fx: &mut Effects<'_, H>) {
        fx.push(Fx::Nav(NavOp::Dismiss(self.entry)));
    }

    /// Commit row `elem` and close. The row you are ALREADY on reports nothing — there is nowhere
    /// to navigate to, and the tick has already answered the question the press was asking.
    ///
    /// Takes the elem directly rather than reading the table's cursor: the engine's OK arm reads it
    /// off the current focus key and a pointer click's `Activate` names the STOP that was clicked,
    /// which need not be the row the cursor was already resting on — the same distinction
    /// `AccountMenuScreen::activate` draws.
    fn commit<H: AppLike>(&mut self, elem: u32, fx: &mut Effects<'_, H>) {
        if self.stream_mode {
            // First level: drill into an addon. This is a page change in this machine, not a
            // choice the Detail page has to act on, so it reports nothing outside the panel.
            if self.stream_page.is_none() {
                match self.form.index_of_key(RowKey(elem)).and_then(|i| self.form.activate(i)) {
                    // Fork Rofocale11: Retry re-arms the fetch with the shim's bypass flag, in the
                    // open panel. No dismiss, no page change — the viewer stays where the fault was.
                    Some(plx_ui::form::Activation::Action(Action::Retry)) => {
                        plx_base::eventlog::log("nuvio: streams Retry pressed — re-arming the addon fan-out");
                        self.stream_error = false;
                        self.request_streams(fx, true);
                        fx.invalidate(plx_machine::present::Provenance::Input);
                    }
                    Some(plx_ui::form::Activation::Push(Action::Addon(group))) => {
                        self.push_stream_page(group);
                        fx.invalidate(plx_machine::present::Provenance::Input);
                    }
                    _ => {}
                }
                return;
            }
            // Only a pick ALREADY committing refuses a second one. Addons still answering are no
            // reason to wait: the shim commits the chosen index from its own slot.
            if self.stream_selecting || !self.stream_choices.iter().any(|s| s.index == elem as usize) { return; }
            // Fork Rofocale11: the `/nuvio/select` write runs on an application worker as a typed
            // effect; its boolean answer returns as an addressed `AppMsg::Nuvio` (`Selected`) event.
            self.stream_selecting = true;
            let req = self.next_req();
            fx.push(Fx::App(AppFx::Nuvio(crate::registry::NuvioReq::Select {
                sid: self.arg.sid,
                rk: self.arg.rk.clone(),
                index: elem as usize,
                reply: crate::registry::NuvioReply { to: fx.from(), request: req },
            })));
            return;
        }
        let action = match self.form.index_of_key(RowKey(elem)).and_then(|i| self.form.activate(i)) {
            Some(plx_ui::form::Activation::Action(action)) => action,
            _ => Action::None,
        };
        self.dismiss(fx);
        if let Action::Open { sid, rk } = action {
            // The PAGE navigates. This surface names the destination and nothing else — the
            // `LibraryMenu` shape, and what keeps "what a press means on the Detail page" in one
            // place instead of two.
            fx.push(Fx::Deliver(
                MachineId::Instance(self.arg.host),
                Delivery::Screen(ScreenEvent::App(AppMsg::AltSourceOpen(
                    ContentArg::Detail { sid, rk },
                ))),
            ));
        }
    }
}

impl<H: AppLike<Memory = PageMemory> + crate::registry::MetadataLike> Machine<H> for AltSourcesScreen {
    type Ev = ScreenEvent<H>;
    fn step(&mut self, ev: &Self::Ev, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) -> Handled {
        match ev {
            ScreenEvent::Mount => {
                // Fork Rofocale11: the first stream fetch is an effect emitted here, where the
                // machine has an `Effects` to push it onto. `new()` cannot start work.
                if self.stream_mode && !self.stream_pending { self.request_streams(fx, false); }
                self.refresh(H::metadata(cx));
                Handled::Yes
            }
            ScreenEvent::Enter(_) => {
                self.refresh(H::metadata(cx));
                Handled::Yes
            }
            ScreenEvent::StoreChanged(ord, _) => {
                if *ord == plx_data::stores::StoreId::Metadata.ord() && self.refresh(H::metadata(cx)) {
                    fx.invalidate(plx_machine::present::Provenance::Landing(fx.from()));
                }
                Handled::Yes
            }
            // Fork Rofocale11: the addressed answers from the application's Nuvio shim worker.
            // The `RequestId` is the fence: a late reply to a request this panel no longer owns is
            // dropped, exactly as a stale mailbox write would have been superseded.
            ScreenEvent::Async(RequestId(req), AppMsg::Nuvio(NuvioResult::Streams(list)))
                if *req == self.stream_req =>
            {
                self.stream_pending = false;
                self.stream_req = 0;
                // Fork Rofocale11: `failed` is the shim's "faulted with no rows at all" verdict —
                // the provider failed, the title was not proven to have no streams. Show the Retry
                // row for that and for a refused answer, never an empty menu. A partial fault with
                // rows still shows those rows and keeps polling.
                self.stream_error = list.as_ref().map_or(true, |l| l.failed);
                if let Some(list) = list {
                    self.stream_choices = if self.stream_error { Vec::new() } else { list.streams.clone() };
                    // Fork Rofocale11: the shim's addon fan-out can run to its 60 s deadline. A
                    // finite retry budget used to expire first and leave the menu stuck on
                    // "No playable streams found" while addons were still answering. Poll until
                    // the shim says `complete`; a failed slot waits for the viewer's Retry instead.
                    if !list.complete && !self.stream_error { self.request_streams(fx, false); }
                }
                // Fork Rofocale11: the panel opens BEFORE the shim answers, so its one focus group
                // was empty at `Enter` and the engine refused to seat a cursor (`resolve_group`
                // rejects a `len == 0` group). On the landing that first fills the addon list, ask
                // the engine to seat focus on the opening row. Without this the first DOWN is spent
                // on the engine's "no focus yet" fallback (which seats row 0) and the viewer has to
                // press DOWN twice to reach the second addon. Later polls and page pops already
                // hold a cursor, so they leave focus alone — `preferences.rs`'s empty-table rule.
                let had_rows = self.form.focusable_len() > 0;
                self.rebuild(Sel::Keep, H::metadata(cx));
                if !had_rows
                    && self.stream_page.is_none()
                    && self.form.focusable_len() > 0
                    && cx.focus.current.is_none()
                {
                    let elem = self.form.selected_key().or_else(|| self.form.opening_key()).map_or(0, |k| k.0);
                    let from = fx.from();
                    fx.push(Fx::Deliver(from, Delivery::Screen(ScreenEvent::Enter(
                        Enter::Fresh { focus: FocusTarget::Elem(FocusKey { entry: self.entry, elem }) },
                    ))));
                }
                fx.invalidate(plx_machine::present::Provenance::Landing(fx.from()));
                Handled::Yes
            }
            ScreenEvent::Async(RequestId(req), AppMsg::Nuvio(NuvioResult::Selected(ok)))
                if *req == self.stream_req =>
            {
                self.stream_selecting = false;
                self.stream_req = 0;
                if *ok {
                    self.dismiss(fx);
                    fx.push(Fx::Deliver(MachineId::Instance(self.arg.host),
                        Delivery::Screen(ScreenEvent::App(AppMsg::NuvioStreamSelected))));
                } else {
                    self.stream_error = true;
                    self.rebuild(Sel::Keep, H::metadata(cx));
                }
                fx.invalidate(plx_machine::present::Provenance::Landing(fx.from()));
                Handled::Yes
            }
            ScreenEvent::Tick(tick) => {
                // Re-derive the drawn selection from the engine's own tracked focus every tick,
                // exactly as `AccountMenuScreen::step` does — `FocusMoved` already keeps the two
                // in step, this is the belt to its suspenders for a focus change this screen was
                // not told about directly (a remembered-cursor seat on `Enter`, say).
                self.form.table.sel = cx
                    .focus
                    .current
                    .filter(|key| key.entry == self.entry)
                    .and_then(|key| self.form.index_of_key(RowKey(key.elem)))
                    .map_or(self.form.table.sel, |i| i as i32);
                self.step_motion(tick.dt(), cx.measure);
                Handled::Yes
            }
            ScreenEvent::FocusMoved { to, .. } => {
                if let Some(i) = self.form.index_of_key(RowKey(to.elem)) {
                    self.form.table.sel = i as i32;
                }
                fx.invalidate(plx_machine::present::Provenance::Input);
                Handled::Yes
            }
            // The engine's OK arm, for a `Bare` element, delivers `Activate` directly rather than
            // arming a hold — see `Focusable::groups` below. A pointer click on a registered row
            // stop reaches the same arm through the hit map's own `Activate::Immediate` policy.
            ScreenEvent::Activate(elem) => {
                // The "< ADDON" band is a pointer-only stop: a click pops one level, the same
                // affordance the player's drill-in menus give it. D-pad BACK/LEFT uses the arm below.
                if self.stream_mode && page_stack::is_title_key(*elem) {
                    if self.pop_stream_page() {
                        fx.invalidate(plx_machine::present::Provenance::Input);
                    }
                } else {
                    self.commit(*elem, fx);
                }
                Handled::Yes
            }
            ScreenEvent::PressCommit(_) => {
                if let Some(key) = cx.focus.current {
                    self.commit(key.elem, fx);
                }
                Handled::Yes
            }
            // UP/DOWN, OK and the pointer are no longer read here at all — the engine's own
            // direction/OK/hit-map machinery drives them through `Focusable` and the arms above,
            // exactly as it does for every other Engine screen (`AccountMenuScreen` is the
            // worked example this module follows). A click BESIDE every registered row stop is a
            // HIT-MAP MISS, and `Style::Compact`'s `on_miss` (`OnMiss::Dismiss`) is what closes
            // the panel — the same "click outside a popover dismisses it" rule this arm used to
            // implement by hand against raw pointer coordinates.
            ScreenEvent::Input(input) => match input.kind {
                // Fork Rofocale11: the Streams picker walks back one level before it closes —
                // the same LEFT/BACK rule the player's Subtitles and More menus use.
                InputKind::Key {
                    key: Key::Back | Key::Left,
                    edge: Edge::Down,
                    ..
                } if self.stream_mode && self.pop_stream_page() => {
                    fx.invalidate(plx_machine::present::Provenance::Input);
                    Handled::Yes
                }
                InputKind::Key {
                    key: Key::Back,
                    edge: Edge::Down,
                    ..
                } => {
                    self.dismiss(fx);
                    Handled::Yes
                }
                _ => Handled::No,
            },
            _ => Handled::No,
        }
    }
}

/// **A single-column `Focusable` over the table's own cursor** (phase 12, D2) — the same shape
/// `AccountMenuScreen::groups` uses for its own `TableView`: one `GroupKind::Column` of
/// one `Bare` element per row (OK/click activates on the down edge, never arms a hold —
/// there is nothing here to hold), `EdgeRule::Stop` on every side since this is a standalone
/// surface with no page to escape onto, and `place`/`neighbour` read straight off `TableView`'s
/// own row geometry (`row_frame`, `next_selectable`) rather than a second copy of it.
impl<H: AppLike<Memory = PageMemory>> Focusable<H> for AltSourcesScreen {
    fn groups(&self, cx: &Cx<'_, H>, out: &mut Vec<GroupSpec>) {
        out.push(GroupSpec {
            id: GroupId(0),
            kind: GroupKind::Column,
            seat: Seat::Remembered,
            reachable: AxisMask::BOTH,
            edge: [EdgeRule::Stop; 4],
            extent: self.frame(cx.measure),
            len: self.form.focusable_len(),
            elem: ElemKind::Bare,
        });
    }
    fn group_of(&self, elem: &u32, _cx: &Cx<'_, H>) -> Option<GroupId> {
        self.form.index_of_key(RowKey(*elem)).map(|_| GroupId(0))
    }
    fn neighbour(&self, key: FocusKey<u32>, dir: Dir, _cx: &Cx<'_, H>) -> Step<u32> {
        let delta = match dir {
            Dir::Up => -1,
            Dir::Down => 1,
            _ => return Step::Edge,
        };
        match self.form.step_key(RowKey(key.elem), delta) {
            Some(next) => Step::Move(FocusKey {
                entry: self.entry,
                elem: next.0,
            }),
            None => Step::Edge,
        }
    }
    fn place(&self, elem: &u32, cx: &Cx<'_, H>, at: At) -> Option<Placed> {
        let index = self.form.index_of_key(RowKey(*elem))?;
        let frame = self.natural(cx.measure);
        let row = self.form.table.row_frame(frame, index as i32)?;
        let (clip, dx) = match at {
            At::Drawn => (self.motion.shown(frame), self.motion.live_dx()),
            At::SpringTarget => (frame, 0.0),
        };
        Some(page_stack::panel_stop(row, clip, dx, Some(index as u32)))
    }
    fn reconcile(&self, want: FocusKey<u32>, cx: &Cx<'_, H>) -> FocusKey<u32> {
        if self.group_of(&want.elem, cx).is_some() {
            want
        } else {
            // Fork Rofocale11: after a drill-in POP the page the engine still holds belongs to the
            // level we just left. `form.restore` has already put the cursor back on the opener, so
            // seat on the SELECTED row (the Library menu's rule), not on `opening_key()` — the
            // latter is the first row of the restored list and is what made BACK snap to the top.
            FocusKey {
                entry: self.entry,
                elem: self.form.selected_key().or_else(|| self.form.opening_key()).map_or(0, |k| k.0),
            }
        }
    }
    fn seat(&self, _g: GroupId, _from: Placed, _cx: &Cx<'_, H>) -> FocusKey<u32> {
        FocusKey {
            entry: self.entry,
            elem: self.form.selected_key().or_else(|| self.form.opening_key()).map_or(0, |k| k.0),
        }
    }

    /// **Row `n` is `row.<n>`**, the shared table convention
    /// ([`plx_ui::geom::table_a11y`]): `n` is the row's ordinal among the focusable rows (the same
    /// count `GroupSpec::len` states), so a separator or note never shifts an id. The label is the
    /// row's own text, for the state file only. The elements and the inverse are the shared ones.
    fn a11y(&self, elem: &u32, _cx: &Cx<'_, H>) -> Option<A11y<'_>> {
        let slot = self.form.index_of_key(RowKey(*elem))?;
        plx_ui::geom::table_a11y(&self.form.table, Some(&self.form), slot)
    }
    fn a11y_elems(&self, g: GroupId, _cx: &Cx<'_, H>, out: &mut Vec<u32>) {
        if g == GroupId(0) {
            out.extend(
                plx_ui::geom::table_elems(&self.form.table, Some(&self.form))
                    .filter_map(|i| self.form.key_at(i))
                    .map(|k| k.0),
            );
        }
    }
    fn a11y_find(&self, path: &A11yPath, _cx: &Cx<'_, H>) -> Option<u32> {
        let slot = plx_ui::geom::table_a11y_find(&self.form.table, Some(&self.form), path)?;
        self.form.key_at(slot).map(|k| k.0)
    }
}

impl LogicalState for AltSourcesScreen {
    fn write(&self, c: &mut Canon) {
        self.arg.write(c);
        c.seq(self.rows.len());
        for r in &self.rows {
            c.u32(u32::from(r.sid.raw()))
                .str(&r.rk)
                .str(&r.label)
                .str(&r.detail)
                .option(r.value.as_deref(), |c, v| {
                    c.str(v);
                })
                .option(r.badge.as_deref(), |c, b| {
                    c.str(b);
                })
                .bool(r.checked);
        }
        c.u32(self.form.table.sel as u32);
        self.form.table.write_motion(c);
        // Fork Rofocale11: `stream_req` is the in-flight shim-effect correlation, part of the
        // recorded state so a replay grades the same outstanding request.
        c.bool(self.stream_mode).bool(self.stream_pending).bool(self.stream_error).u32(self.stream_attempts).u32(self.stream_req);
        // The two-level picker: the page is named by its lead ranked index and by the addon whose
        // name heads it, so a re-rank cannot silently retarget a recorded page.
        c.option(self.stream_page.as_ref(), |c, page| { c.u32(*page as u32); });
        c.option(self.stream_root().as_deref(), |c, root| { c.str(root); });
        c.seq(self.stream_choices.len());
        for choice in &self.stream_choices {
            let row = plx_appkit::source_list::stream_row(choice);
            c.u32(choice.index as u32).str(&row.label).str(&row.detail);
        }
    }
    fn probe(&self, out: &mut String) {
        out.push_str("alt");
    }
}

impl<H: AppLike<Memory = PageMemory> + crate::registry::MetadataLike> Screen<H> for AltSourcesScreen {
    fn name(&self) -> &'static str {
        "alt"
    }
    fn state(&self) -> &dyn LogicalState {
        self
    }
    fn crumb(&self, _cx: &Cx<'_, H>) -> Option<Cow<'_, str>> {
        None
    }
    fn prepare(&mut self, _b: &mut Budget, _cx: &Cx<'_, H>) {}
    /// The modal dim, asked for rather than drawn. Nothing is lifted back out of it: this picker
    /// hangs under the detail page's Source chip, and the chip is a control that says which copy
    /// is playing rather than the subject of the panel — unlike the card menu's tile or the
    /// profile menu's chip, there is nothing here whose dimming contradicts what the panel is
    /// about.
    ///
    /// **The ordering this replaces was load-bearing and is now the container's** (§16.3): the
    /// panel's ground once sampled the framebuffer (`Glass::CACHED`), so the dim had to be down
    /// before the backdrop was taken; the ground is the latched underlay field (a sheet is never glass; DS6 glass is for menus), latched at the
    /// head of the dims from the undimmed page. `ModalStack::draw_scrims` draws it at the end of the PAGE pass,
    /// which is strictly earlier than the surface pass this `draw` runs in, and multiplies by the
    /// appear spring and by `nav::page_alpha` — the second of which the in-`draw` version could
    /// not reach, `DrawFrame::page_alpha` being the surface's own spring alone.
    fn scrim(&self) -> Scrim {
        // The PANEL role (`theme::underlay::DIM_PANEL`): a picker in the middle of the frame. The
        // page recedes; it is not blanked, and the hero behind stays readable.
        Scrim::dim(theme::underlay::DIM_PANEL)
    }
    fn draw(&mut self, f: &mut DrawFrame<'_, '_, H>) {
        let appear = f.page_alpha;
        let natural = self.natural(f.measure);
        let p = f.painter.alpha(appear).translate(0.0, RISE * (1.0 - appear));
        if self.stream_mode && self.stream_pending && self.stream_choices.is_empty() {
            plx_ui::placeholder::note(p, plx_ui::placeholder::Reason::WorkingReadout, &self.arg.rk);
        }
        let measure = f.measure;
        // Named for `/tmp/plxnative-cpuprof` beside the page's own phases, so a slow frame while
        // this panel is up can be read as the PANEL or as the host under it.
        let field = f.underlay;
        plx_ui::profile::phase("dt.alt", || {
            // The frosted ground follows the animated card; `PanelMotion::draw` paints the live
            // page and the leaving one inside the clip, which is the player menus' page slide.
            plx_ui::widgets::panel_ground(p, self.motion.shown(natural), PANEL_RAD, field, plx_ui::widgets::Ground::Sheet);
            self.motion.draw(p, natural, PANEL_RAD, &self.form.table, measure);
        });
        // The hit map's stops are registered against the SETTLED geometry (`self.frame()`, what
        // `Focusable::place` answers) rather than the transient slide `p` draws with — at rest
        // (`appear == 1`) the two coincide exactly (`RISE * (1.0 - appear)` is 0), and only during
        // the open/close fade would they differ; `ui/hit.rs`'s own module doc already carries the
        // wider version of this gap (no container feeds a fading surface's alpha into the map
        // yet), so this keeps the one known edge rather than inventing a second.
        let hit_p = f.painter.alpha(appear);
        for index in 0..self.form.table.n_rows() as usize {
            let Some(elem) = self.form.key_at(index).map(|k| k.0) else {
                continue;
            };
            if let Some(placed) = <Self as Focusable<H>>::place(self, &elem, f.cx, At::Drawn) {
                f.stop(
                    hit_p,
                    Stop {
                        key: FocusKey {
                            entry: self.entry,
                            elem,
                        },
                        rect: placed.rect,
                        rest_rect: placed.rest_rect,
                        clip: placed.clip,
                        hover: Hover::Focus,
                        activate: Activate::Immediate,
                    },
                );
            }
        }
        // The second level's title band is the drill-in's "back" affordance: a pointer-only
        // stop at the shared page-stack key, never a D-pad row (the player menus' rule).
        if self.stream_mode {
            if let Some(band) = self.form.table.title_rect(natural) {
                let placed = page_stack::panel_stop(band, self.motion.shown(natural), self.motion.live_dx(), None);
                f.stop(hit_p, Stop {
                    key: FocusKey { entry: self.entry, elem: page_stack::TITLE_KEY },
                    rect: placed.rect,
                    rest_rect: placed.rest_rect,
                    clip: placed.clip,
                    hover: Hover::Ignore,
                    activate: Activate::Direct,
                });
            }
        }
    }
    /// The pointer is held while a page slides or the card resizes, so no click can mutate a
    /// surface in motion (the player overlay's `Panel::More` rule).
    fn pointer_held(&self) -> bool {
        self.motion.transitioning()
    }
    fn render(&self) -> RenderStrategy {
        RenderStrategy::Page
    }
    fn focus_source(&self) -> FocusSource {
        FocusSource::Engine
    }
    fn hit_source(&self) -> HitSource {
        HitSource::Engine
    }
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

#[cfg(test)]
#[path = "alt_sources_tests.rs"]
pub(crate) mod tests;
