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
// Fork Nuvio: `AppFx`/`NuvioResult` carry the shim effect and its addressed answer; `RequestId`
// fences that answer to the one request this panel has in flight.
use crate::registry::{AppFx, AppLike, AppMsg, ContentArg, NuvioResult, PageMemory};
use plx_ui::a11y::{A11y, A11yPath};
use plx_machine::machine::{
    Canon, Cx, Delivery, Effects, EntryId, FocusKey, Fx, GroupId, Handled,
    InstanceId, LogicalState, Machine, MachineId, NavOp, RequestId,
};
use plx_ui::screen::{
    At, Dir, FocusSource, Focusable, GroupSpec, HitSource, Placed, RenderStrategy, Screen,
    ScreenEvent, Step,
};
use plx_ui::form::{Form, FormSection, RowKey, RowKind};
// Fork Nuvio: the two-level Streams picker stands on the shared `plx_ui::menu::Menu` — the same
// drill-in machinery the player's Subtitles/More menus and the Library's menu use. `menu` owns the
// page stack, the page slide and the title band; neither performs IO; both are pure state stepped
// from Tick's `dt`. The pushed page names the addon by its lead ranked index (`P = usize`).
use plx_ui::menu::{self, Class, Event, Host, Menu, Out, Page};
use plx_ui::table::{Badge, Row, TableView};
use plx_ui::Rect;

/// The fields [`AltSourcesScreen::write`] canonicalises, for the recorder's shape pin (§5.4). The
/// selected ROW is in it deliberately: this panel's UP/DOWN changes nothing else in the app, so
/// without it a replay grades the panel opening and closing and nothing between.
pub const SHAPE: [&str; 2] = [
    // Fork Nuvio: the arg carries the captured `nuvio` capability; `streams.req` is the
    // correlation of the one in-flight shim effect (0 = none), replacing the old worker mailbox.
    "AltSourcesScreen{arg:AltSourcesArg{host:u32,sid:u32,rk:str,anchor:[u32;4],opener:Option<{entry:u32,elem:u32}>,grows:bool,consume:bool,nuvio:bool},rows:[{sid:u32,rk:str,label:str,detail:str,value:opt<str>,badge:opt<str>,checked:bool}],sel:i32,table:TableViewMotion,streams:{mode:bool,pending:bool,error:bool,attempts:u32,req:u32,page:opt<u32>,root:opt<str>,rows:[{index:u32,label:str,detail:str}]}",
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
    // Fork Nuvio: the control this picker's glass morphs from and drains back into — the page's
    // entry and the pressed control's ENGINE element (the `…` button when the menu handed the
    // hero row over, the Alt pill itself, or an episode still: episodes are interned engine keys,
    // the hero's are its own locals, and the lift's `FocusKey` is the engine's either way),
    // exactly as `VersionsArg::opener` rides. Whether it is also CONSUMED through the opener
    // lift is `consume`'s answer, below.
    pub opener: Option<(EntryId, u32)>,
    // Fork Nuvio: whether the panel MORPHS from the anchor's rect (`Host::Grows`) or arrives as
    // a sheet. The episode still and the hero pill both grow; a mounting with neither (the test
    // rigs) keeps the sheet.
    pub grows: bool,
    // Fork Nuvio: whether the opener is CONSUMED by the morph from the first frame (left out
    // of the page pass, redrawn above the panel at the morph's alpha — the hero pill's rule,
    // `Screen::opener_lifts`). The episode still sets it `false`: while OPEN its card is never
    // consumed or left out — it stays in the page pass under the morph's scrim (synopsis
    // included) while the glass morphs from its live rect (`opener_track` + `opener_rect`);
    // it lifts only while CLOSING, so the drain lands as the card (see `opener_lifts`).
    pub consume: bool,
    // Fork Nuvio: whether this item's server is a Nuvio backend, captured by the application
    // when the surface was presented (see `ContentPanel::surface`). A plain input; no registry read.
    pub nuvio: bool,
}

impl LogicalState for AltSourcesArg {
    fn write(&self, c: &mut Canon) {
        c.u32(self.host.0).u32(u32::from(self.sid.raw())).str(&self.rk).bool(self.nuvio);
        for value in self.anchor {
            c.u32(value);
        }
        // Fork Nuvio: the morph's opener, after the anchor it grows from (VersionsArg's order),
        // then whether it grows and whether that opener is consumed.
        c.option(self.opener, |c, (entry, elem)| { c.u32(entry.0).u32(elem); });
        c.bool(self.grows).bool(self.consume);
    }
    fn probe(&self, out: &mut String) {
        out.push_str("alt_sources_arg");
    }
}


// ---- the model (pure) ------------------------------------------------------------------------

/// A copy's quality, as SCAN LINES — the ordering's second key.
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

/// One drawn row, resolved: what it says and where OK goes.
#[derive(Clone, Debug, PartialEq)]
pub struct AltRow {
    pub label: String,
    pub detail: String,
    pub own_detail: bool,
    pub value: Option<String>,
    pub badge: Option<String>,
    pub checked: bool,
    pub sid: ServerId,
    pub rk: String,
}

fn own_account() -> &'static str { plx_os::i18n::msg::browse_account_own() }

/// Build the panel's rows from `list`, given the copy the page is standing on.
pub fn rows(list: &[AltCopy], here_sid: ServerId, here_rk: &str) -> Vec<AltRow> {
    let here = list
        .iter()
        .position(|c| plx_plex::plex::same_item((c.sid, &c.rk), (here_sid, here_rk)));
    let mut idx: Vec<usize> = (0..list.len()).collect();
    idx.sort_by(|&a, &b| {
        let (ca, cb) = (&list[a], &list[b]);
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
                value: (c.dur_ms > 0).then(|| plx_ui::fmt::duration(c.dur_ms)),
                badge: plx_ui::fmt::resolution(&c.res, c.width, c.height),
                checked: here == Some(i),
                sid: c.sid,
                rk: c.rk.clone(),
            }
        })
        .collect()
}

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
    // Fork Nuvio: a faulted fan-out is not an empty catalog. The row that carries this re-arms the
    // SAME typed effect with the shim's `retry` flag, without dismissing the panel.
    Retry,
    // Fork Nuvio: the Streams picker's second level. A pick on one addon's streams reports this;
    // the application commits the shim's ranked index. The first level drills in via `RowKind::Nav`.
    Stream(usize),
}

/// What one row's OK means, decided once when the row is declared.
pub fn action_for(row: &AltRow, here_sid: ServerId, here_rk: &str) -> Action {
    if plx_plex::plex::same_item((row.sid, &row.rk), (here_sid, here_rk)) || row.rk.is_empty() {
        return Action::None;
    }
    Action::Open {
        sid: row.sid,
        rk: row.rk.clone(),
    }
}

/// A row's identity: the copy it names (server + ratingKey) and which occurrence.
#[derive(Clone, Debug, PartialEq)]
pub struct AltId {
    sid: ServerId,
    rk: String,
    nth: usize,
}

impl AltId {
    fn of(rows: &[AltRow], pos: usize) -> Self {
        let r = &rows[pos];
        let nth = rows[..pos].iter().filter(|o| o.sid == r.sid && o.rk == r.rk).count();
        AltId { sid: r.sid, rk: r.rk.clone(), nth }
    }

    // Fork Nuvio: the Streams picker's rows use the SAME identity type: `sid` names nothing and
    // `rk` carries a marker. An addon is keyed by name as well as group position; a stream by the
    // shim's own ranked index.
    fn addon(group: usize, name: &str) -> Self {
        AltId { sid: ServerId::default(), rk: format!("addon|{group}|{name}"), nth: 0 }
    }
    fn stream(index: usize) -> Self {
        AltId { sid: ServerId::default(), rk: format!("stream|{index}"), nth: 0 }
    }
    // Fork Nuvio: a fixed identity for the failure row; never collides with `addon|…`/`stream|…`.
    fn retry() -> Self {
        AltId { sid: ServerId::default(), rk: "retry|streams".into(), nth: 0 }
    }
}

/// Fork Nuvio: the failure row's focus key — above any ranked stream index but below the form's
/// key ceiling.
const RETRY_KEY: RowKey = RowKey(1_073_741_823);

/// The panel's one section, declared from the resolved rows alone.
pub fn form_for(rows: &[AltRow], here_sid: ServerId, here_rk: &str) -> Form<AltId, Action, usize> {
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
    /// Opening: on the copy you are on.
    OnTheCopyYouAreOn,
    /// Rebuilding under an OPEN panel: leave the cursor where the user put it.
    Keep,
}

/// Fork Nuvio: the two-level Streams picker, as the shared `plx_ui::menu::Menu`. `P = usize` names
/// a pushed page: the addon's lead ranked index. `menu` owns the page stack, the slide and the
/// title band; the host builds a [`Page`] for `None` (the root) and `Some(lead)` (one addon).
type StreamsMenu = Menu<usize, AltId, Action>;

pub struct AltSourcesScreen {
    entry: EntryId,
    arg: AltSourcesArg,
    rows: Vec<AltRow>,
    /// The panel: a sheet hung under or above the pill that opened it, on shared `plx_ui::menu::Menu`.
    // Fork Nuvio: a two-level `Menu`; the fork's Streams picker pushes one page, the addon.
    pub menu: StreamsMenu,
    stream_choices: Vec<plx_plex::plex::nuvio::StreamChoice>,
    // Fork Nuvio: correlation of the one outstanding Nuvio shim effect (0 = none).
    stream_req: u32,
    stream_mode: bool,
    stream_pending: bool,
    stream_error: bool,
    stream_attempts: u32,
    // Fork Nuvio: only a pick ALREADY committing refuses a second one.
    stream_selecting: bool,
}

/// Fork Nuvio: the page builder every `menu.step` takes, pure over the captured list. `None` asks
/// for the root; `Some(lead)` for one addon's page; `None` when that page can no longer be built.
fn build_page(
    stream_mode: bool,
    stream_choices: &[plx_plex::plex::nuvio::StreamChoice],
    stream_error: bool,
    stream_pending: bool,
    rows: &[AltRow],
    arg: &AltSourcesArg,
    page: Option<usize>,
) -> Option<Page<AltId, Action, usize>> {
    if stream_mode {
        Some(stream_page(stream_choices, stream_error, stream_pending, page)?)
    } else {
        let form = form_for(rows, arg.sid, &arg.rk);
        if page.is_some() {
            None
        } else {
            Some(Page::root(form))
        }
    }
}

/// Fork Nuvio: build the Streams picker page for `page` (`None` = the addon list). `None` when a
/// pushed page's addon can no longer be built.
fn stream_page(
    choices: &[plx_plex::plex::nuvio::StreamChoice],
    stream_error: bool,
    stream_pending: bool,
    page: Option<usize>,
) -> Option<Page<AltId, Action, usize>> {
    // Fork Nuvio: placeholder-exempt: this declares rows; draw() counts the visible waiting caption.
    let pages = plx_appkit::source_list::addon_pages(choices);
    if let Some(page) = page {
        let group = pages.iter().find(|g| g.lead == page)?;
        let sec = group.rows.iter().fold(FormSection::new(""), |sec, pos| {
            let choice = &choices[*pos];
            sec.item_keyed(AltId::stream(choice.index), RowKey(choice.index as u32),
                RowKind::Choice, Action::Stream(choice.index),
                plx_appkit::source_list::stream_row_with(choice, false))
        });
        // the page's title band already names the addon
        let title = group.name.clone();
        return Some(Page::new(Form::new().section(sec), title));
    }
    let mut section = pages.iter().enumerate().fold(FormSection::new(""), |sec, (group, g)| {
        let row = Row::new(g.name.clone()).server_label().value(g.rows.len().to_string());
        // Fork Nuvio: a Nav row pushes the addon's page; `P` names it by lead ranked index.
        sec.item_keyed(AltId::addon(group, &g.name), RowKey(group as u32),
            RowKind::Nav(g.lead), Action::None, row)
    });
    if stream_error {
        section = section
            .note(plx_os::i18n::msg::browse_streams_failed())
            .item_keyed(AltId::retry(), RETRY_KEY, RowKind::Choice, Action::Retry,
                Row::new(plx_os::i18n::msg::settings_audio_retry()));
    } else if choices.is_empty() {
        section = section.note(if stream_pending {
            plx_os::i18n::msg::browse_streams_loading()
        } else {
            plx_os::i18n::msg::browse_streams_empty()
        });
    }
    Some(Page::root(Form::new().section(section)))
}

/// Fork Nuvio: **the host the picker stands on, chosen by the argument's `grows`/`consume`** —
/// the hero pill (`consume`) grows through `detail_layout::hero_host` byte-identically (focused
/// pill, synopsis keep-clear, opener consumed and lifted); the episode still grows from the
/// card's EXACT anchor rect (`detail_layout::grows_host(rect, None, Morph::FromRect { radius })`) and is
/// not consumed or lifted WHILE OPEN (it lifts, art-only, while closing — see `opener_lifts`),
/// so while open card and synopsis stay in the page pass under the morph's scrim while the
/// panel — sized by its rows like a sheet's — morphs from and drains into the live card rect.
/// A mounting that does not grow keeps the sheet. Behaviour — rows, the two
/// levels, the pick — is the shared `Menu`'s either way.
fn host_of(arg: &AltSourcesArg) -> Host {
    if !arg.grows {
        Host::Sheet { anchor: arg.anchor }
    } else if arg.consume {
        plx_ui::detail_layout::hero_host(arg.anchor)
    } else {
        let [x, y, w, h] = arg.anchor.map(f32::from_bits);
        // Fork Nuvio: `fill: None` — a card has no flat focused face for the drain blob to
        // whiten toward; the hero's accent fill here drained as a blank white shape over the
        // art and blinked out at hand-back (owner TV bug). The blob stays frosted glass.
        // Fork Nuvio: `radius` is the still's own corner (`theme::STILL_RADIUS`, the value the
        // episode strip draws its cards with): on Back the panel travels panel -> THIS card
        // rect at this corner (not the drain below it) and the art copy lands over the blob's
        // re-form, so the slab visibly becomes the card instead of a capsule glob below it.
        plx_ui::detail_layout::grows_host(Rect::new(x, y, w, h), None, plx_ui::menu::Morph::FromRect { radius: plx_ui::theme::STILL_RADIUS }, None)
    }
}

impl AltSourcesScreen {
    pub fn new(entry: EntryId, arg: AltSourcesArg, meta: plx_data::metadata::MetadataView<'_>) -> Self {
        let stream_mode = arg.nuvio;
        // Fork Nuvio: a two-level `Menu`, picker class — morphing from its anchor's rect when the
        // argument says to grow (see `host_of`), else the sheet it always was.
        let host = host_of(&arg);
        let grows = matches!(host, Host::Grows { .. });
        let mut menu = Menu::new(host, Class::Picker, plx_ui::table_screen::BAND_BASE);
        // Fork Nuvio: a grown picker wears the CLEARER frost face (the owner's call: liquid
        // glass, a step thinner than the shipped menus) — only on this morphing path (the hero
        // pill and the episode still alike), so sheets and every other menu keep the shipped
        // faces. Graded at the tokens.
        if grows {
            menu = menu.clearer_glass();
        }
        let mut screen = Self {
            entry,
            arg,
            rows: Vec::new(),
            menu,
            stream_choices: Vec::new(),
            stream_req: 0,
            stream_mode,
            stream_pending: false,
            stream_error: false,
            stream_attempts: 0,
            stream_selecting: false,
        };
        screen.rebuild(Sel::OnTheCopyYouAreOn, meta);
        screen
    }

    /// The panel's table and cursor.
    pub fn form(&self) -> &plx_ui::form::FormTable<AltId, Action, usize> {
        self.menu.form()
    }

    /// Fork Nuvio: which addon's page is showing — `menu.top()`. `None` is the addon list.
    pub fn stream_page(&self) -> Option<usize> {
        self.menu.top()
    }

    fn next_req(&mut self) -> u32 {
        self.stream_req = self.stream_req.wrapping_add(1).max(1);
        self.stream_req
    }

    /// Fork Nuvio: ask the application to fetch the stream list on a worker. No spawn, no registry
    /// read here; the correlation and every captured fact leave in a typed effect.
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
            retry,
            // Fork Nuvio: the picker poll carries no playing-file duration; only the
            // player's background poll parses late markers against one.
            duration_ms: 0,
        })));
    }

    /// **The Streams picker, as the page that is showing.** Pure over the panel's own captured list.
    pub fn stream_form(&self) -> Form<AltId, Action, usize> {
        // placeholder-exempt: this declares rows; draw() counts the visible waiting caption.
        match stream_page(&self.stream_choices, self.stream_error, self.stream_pending, self.menu.top()) {
            Some(page) => page.form,
            None => Form::new().section(FormSection::new("")),
        }
    }

    /// The second level's title band: the addon whose streams are showing, else none.
    pub fn stream_root(&self) -> Option<String> {
        let page = self.menu.top()?;
        plx_appkit::source_list::addon_pages(&self.stream_choices)
            .into_iter().find(|g| g.lead == page).map(|g| g.name)
    }

    /// Fork Nuvio: drill into one addon. `menu` banks the opener and scroll, pushes the page and
    /// slides. Nothing is reported to the Detail page.
    pub fn push_stream_page(&mut self, group: usize) {
        let key = match self.menu.form().index_of_key(RowKey(group as u32))
            .and_then(|i| self.menu.form().key_at(i)) {
            Some(k) => k.0,
            None => return,
        };
        let _ = self.step_menu(Event::Ok(key));
    }

    /// Fork Nuvio: pop one page. `false` at the root means the caller should dismiss the panel.
    pub fn pop_stream_page(&mut self) -> bool {
        if self.menu.top().is_none() { return false }
        let _ = self.step_menu(Event::Left);
        true
    }

    /// Fork Nuvio: commit row `elem`. `menu` decides (`Event::Ok`); `perform` does the answer.
    pub fn commit<H: AppLike>(&mut self, elem: u32, fx: &mut Effects<'_, H>) {
        let out = self.step_menu(Event::Ok(elem));
        self.perform(out, fx);
    }

    fn step_menu(&mut self, ev: Event<'static, AltId>) -> Out<Action> {
        let stream_choices = &self.stream_choices;
        let stream_error = self.stream_error;
        let stream_pending = self.stream_pending;
        let stream_mode = self.stream_mode;
        let rows = &self.rows;
        let arg = &self.arg;
        let menu = &mut self.menu;
        // Fork Nuvio: the Streams picker has its own wider ceiling; source copies keep the shared cap.
        menu.set_max_panel_w(if stream_mode {
            plx_appkit::source_list::STREAM_MENU_MAX_W
        } else {
            plx_ui::table::MENU_MAX_W
        });
        let mut build = move |page: Option<usize>| {
            build_page(stream_mode, stream_choices, stream_error, stream_pending, rows, arg, page)
        };
        menu.step(ev, &mut build)
    }

    /// The rows the store would produce right now, marked against the server the open PAGE belongs to.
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
        let keep = match sel_mode {
            Sel::Keep => self.menu.form().selected_id().cloned(),
            Sel::OnTheCopyYouAreOn => {
                if self.stream_mode {
                    None
                } else {
                    self.rows.iter().position(|r| r.checked).map(|pos| AltId::of(&self.rows, pos))
                }
            }
        };
        match sel_mode {
            Sel::Keep => {
                // `menu.refresh` drops a page that can no longer be built (a re-ranked addon) and
                // lands on the page beneath; it re-derives the title from `stream_root`.
                let _ = self.step_menu(Event::Refresh { keep });
            }
            Sel::OnTheCopyYouAreOn => {
                let _ = self.step_menu(Event::ReplaceRoot { slide: None });
                // re-seat on the ticked copy when the root holds it
                if let Some(here) = keep {
                    if let Some(i) = self.menu.form().index_of(&here) {
                        if let Some(k) = self.menu.form().key_at(i) {
                            let _ = self.step_menu(Event::Focused(k.0));
                        }
                    }
                }
            }
        }
    }

    pub fn frame(&self, measure: &dyn plx_machine::machine::Measure) -> Rect {
        self.menu.panel_rect(measure)
    }

    fn dismiss<H: AppLike>(&self, fx: &mut Effects<'_, H>) {
        fx.push(Fx::Nav(NavOp::Dismiss(self.entry)));
    }

    /// Fork Nuvio: perform what `menu` answered. A dismissal closes the panel; a pick closes it and
    /// names the copy to open / commits a stream / re-arms the fetch. Pure over the menu's `Out`.
    fn perform<H: AppLike>(&mut self, out: Out<Action>, fx: &mut Effects<'_, H>) {
        match out {
            Out::Stay | Out::Moved | Out::Edge | Out::Stepped(..) => {}
            Out::Dismiss => self.dismiss(fx),
            Out::Picked(Action::None) => self.dismiss(fx),
            Out::Picked(Action::Open { sid, rk }) => {
                self.dismiss(fx);
                fx.push(Fx::Deliver(
                    MachineId::Instance(self.arg.host),
                    Delivery::Screen(ScreenEvent::App(AppMsg::AltSourceOpen(
                        ContentArg::Detail { sid, rk },
                    ))),
                ));
            }
            // Fork Nuvio: re-arm the SAME typed effect with the shim's `retry` flag, in the open panel.
            Out::Picked(Action::Retry) => {
                plx_base::eventlog::log("nuvio: streams Retry pressed — re-arming the addon fan-out");
                self.stream_error = false;
                self.request_streams(fx, true);
                fx.invalidate(plx_machine::present::Provenance::Input);
                let _ = self.step_menu(Event::Refresh { keep: None });
            }
            // Fork Nuvio: a pick commits the shim's ranked index; only a pick ALREADY committing
            // refuses a second. `menu` already seated focus on the row.
            Out::Picked(Action::Stream(index)) => {
                if self.stream_selecting || !self.stream_choices.iter().any(|s| s.index == index) { return; }
                self.stream_selecting = true;
                let req = self.next_req();
                fx.push(Fx::App(AppFx::Nuvio(crate::registry::NuvioReq::Select {
                    sid: self.arg.sid,
                    rk: self.arg.rk.clone(),
                    index,
                    reply: crate::registry::NuvioReply { to: fx.from(), request: req },
                })));
            }
        }
        if self.stream_mode {
            fx.invalidate(plx_machine::present::Provenance::Input);
        }
    }
}

impl<H: AppLike<Memory = PageMemory> + crate::registry::MetadataLike> Machine<H> for AltSourcesScreen {
    type Ev = ScreenEvent<H>;
    fn step(&mut self, ev: &Self::Ev, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) -> Handled {
        match ev {
            ScreenEvent::Mount => {
                // Fork Nuvio: the first stream fetch is an effect emitted here.
                if self.stream_mode && !self.stream_pending { self.request_streams(fx, false); }
                self.refresh(H::metadata(cx));
                // the shared menu's `Opening`
                let _ = self.step_menu(Event::Opening);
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
            // Fork Nuvio: the addressed answers from the application's Nuvio shim worker. `RequestId`
            // is the fence: a late reply to a request this panel no longer owns is dropped.
            ScreenEvent::Async(RequestId(req), AppMsg::Nuvio(NuvioResult::Streams(list)))
                if *req == self.stream_req =>
            {
                self.stream_pending = false;
                self.stream_req = 0;
                self.stream_error = list.as_ref().map_or(true, |l| l.failed);
                if let Some(list) = list {
                    self.stream_choices = if self.stream_error { Vec::new() } else { list.streams.clone() };
                    if !list.complete && !self.stream_error { self.request_streams(fx, false); }
                }
                let had_rows = self.menu.form().focusable_len() > 0;
                self.rebuild(Sel::Keep, H::metadata(cx));
                if !had_rows
                    && self.menu.top().is_none()
                    && self.menu.form().focusable_len() > 0
                    && cx.focus.current.is_none()
                {
                    let elem = self.menu.form().selected_key().or_else(|| self.menu.form().opening_key()).map_or(0, |k| k.0);
                    let from = fx.from();
                    fx.push(Fx::Deliver(from, Delivery::Screen(ScreenEvent::Enter(
                        plx_ui::screen::Enter::Fresh { focus: plx_ui::screen::FocusTarget::Elem(FocusKey { entry: self.entry, elem }) },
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
            // The rest is the shared menu's (`Menu::on_screen`): Tick, FocusMoved, an OK or click,
            // BACK, LEFT/RIGHT. Fork Nuvio streams are answered in `perform`.
            _ => {
                // Fork Nuvio: re-delivered LEFT/RIGHT at the root are inert but answered, never a
                // dead press and never a dismiss. `menu` already swallows them; keep `Handled::Yes`.
                match self.menu.on_screen(ev, cx, self.entry, fx, &mut |page: Option<usize>| {
                    build_page(self.stream_mode, &self.stream_choices, self.stream_error, self.stream_pending, &self.rows, &self.arg, page)
                }) {
                    Some(glued) => {
                        self.perform(glued.out, fx);
                        glued.handled
                    }
                    None => Handled::No,
                }
            }
        }
    }
}

/// **A single-column `Focusable` over the table's own cursor**, the shared `plx_ui::menu` answers.
impl<H: AppLike<Memory = PageMemory>> Focusable<H> for AltSourcesScreen {
    fn groups(&self, cx: &Cx<'_, H>, out: &mut Vec<GroupSpec>) {
        self.menu.groups(GroupId(0), cx.measure, out);
    }
    fn group_of(&self, elem: &u32, _cx: &Cx<'_, H>) -> Option<GroupId> {
        self.menu.group_of(elem, GroupId(0))
    }
    fn neighbour(&self, key: FocusKey<u32>, dir: Dir, _cx: &Cx<'_, H>) -> Step<u32> {
        self.menu.neighbour(self.entry, key, dir)
    }
    fn place(&self, elem: &u32, cx: &Cx<'_, H>, _at: At) -> Option<Placed> {
        self.menu.place(elem, cx.measure)
    }
    fn reconcile(&self, want: FocusKey<u32>, _cx: &Cx<'_, H>) -> FocusKey<u32> {
        self.menu.reconcile(self.entry, want, GroupId(0))
    }
    fn seat(&self, _g: GroupId, _from: Placed, _cx: &Cx<'_, H>) -> FocusKey<u32> {
        self.menu.seat(self.entry)
    }

    fn a11y(&self, elem: &u32, _cx: &Cx<'_, H>) -> Option<A11y<'_>> {
        let form = self.menu.form();
        let slot = form.index_of_key(RowKey(*elem))?;
        plx_ui::geom::table_a11y(&form.table, Some(form), slot)
    }
    fn a11y_elems(&self, g: GroupId, _cx: &Cx<'_, H>, out: &mut Vec<u32>) {
        if g == GroupId(0) {
            let form = self.menu.form();
            out.extend(
                plx_ui::geom::table_elems(&form.table, Some(form))
                    .filter_map(|i| form.key_at(i))
                    .map(|k| k.0),
            );
        }
    }
    fn a11y_find(&self, path: &A11yPath, _cx: &Cx<'_, H>) -> Option<u32> {
        let form = self.menu.form();
        let slot = plx_ui::geom::table_a11y_find(&form.table, Some(form), path)?;
        form.key_at(slot).map(|k| k.0)
    }
}

/// Fork Nuvio: the fork's two-level Streams picker stands on the shared `plx_ui::menu::Menu`.
impl menu::HasMenu for AltSourcesScreen {
    type Page = usize;
    type Row = AltId;
    type Act = Action;
    fn menu(&self) -> &StreamsMenu {
        &self.menu
    }
    fn menu_entry(&self) -> EntryId {
        self.entry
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
        let table = &self.menu.form().table;
        c.u32(table.sel as u32);
        table.write_motion(c);
        // Fork Nuvio: `stream_req` is the in-flight shim-effect correlation.
        c.bool(self.stream_mode).bool(self.stream_pending).bool(self.stream_error).u32(self.stream_attempts).u32(self.stream_req);
        // The two-level picker: page named by lead ranked index + addon name; unchanged replay.
        c.option(self.stream_page().as_ref(), |c, page| { c.u32(*page as u32); });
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
    // Fork Nuvio: the control the glass morphs from and drains into (the hero Alt pill/`…`
    // button, or an episode still), when the argument names one. Whether it is also LIFTED
    // (left out of the page pass, consumed at the morph's alpha) is `opener_lifts`' answer; the
    // morph machinery itself is the menu's.
    fn opener(&self) -> Option<(EntryId, Option<FocusKey<u32>>)> {
        self.arg.opener.map(|(entry, elem)| (entry, Some(FocusKey { entry, elem })))
    }
    // Fork Nuvio: the hero pill's opener is lifted/consumed for the whole morph (its panel
    // covers it whole). The episode still's opener lifts ONLY WHILE CLOSING: while open it
    // stays drawn by the page pass (dimmed, synopsis included — no leave-out, no consume);
    // on Back the lift copy (the still row only, live) fades in over the re-forming blob —
    // tracking the blob's growth (`Morph::FromRect`'s radius, `host_of`), where the hero
    // pill's blob whitens toward its fill instead — so the slab visibly LANDS as the card
    // instead of popping out at hand-back. Row-granular leave-out keeps the synopsis in the
    // page pass throughout.
    fn opener_lifts(&self) -> bool {
        self.arg.consume || self.menu.is_closing()
    }
    // Fork Nuvio: the tracked rect drives a NON-consumed morph's pill (the card's live drawn
    // rect, pop drift included) so the drain lands exactly on the card. A consumed (hero)
    // opener's pill stays as `hero_host` captured it, untouched, as before this tracking existed.
    fn opener_rect(&mut self, drawn: Rect) {
        if !self.arg.consume {
            self.menu.track_opener(drawn);
        }
    }
    // The shared menu's own (`plx_ui::menu_screen_methods!`): dim, prewarm, pointer hold, draw.
    plx_ui::menu_screen_methods!(H, "dt.alt");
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
