//! The stored collection folder page (`TABBED_GRID`, `ROWS` or `FOLLOW_LAYOUT`).
//!
//! The page is a `plx_ui::cards::Stack`: a folder header, a row of source tabs (in `TABBED_GRID`)
//! or one horizontal shelf per source (in `ROWS` / `FOLLOW_LAYOUT`), then the shared status
//! read-out. The store (`plx_data::collection_folders`) owns every request, selection and paging
//! decision; this screen only presents it, reads item cards through the shared `CardSource` and
//! sends the store's commands.

use std::ffi::CString;

use plx_data::collection_folders::{
    CollectionFolderView, FolderPage, FolderSelection, FolderSourceState, FolderSourceStatus,
    FolderViewMode,
};
use plx_data::pms::PmsMovie;
use plx_data::stores::collection_folders::CollectionFoldersCmd;
use plx_machine::machine::{
    Canon, Cx, Edge, Effects, EntryId, FocusKey, GroupId, Handled, Host, InputEvent, InputKind, Key,
    Leave, LogicalState, Machine, Measure, Tick,
};
use plx_machine::present::Provenance;
use plx_ui::cards::{
    CardEvent, CardSource, GridSpec, Kind, RowStyle, SectionSpec, Stack, StackEvent, StackPage,
    TileLabel,
};
use plx_ui::consts::*;
use plx_ui::label::{Label, VAlign};
use plx_ui::screen::{
    AxisMask, By, Dir, DrawFrame, EdgeRule, ElemKind, FocusSource, Focusable, GroupKind, GroupSpec, HitSource,
    Link, RenderStrategy, Screen, ScreenEvent, Seat,
};
use plx_ui::folder_card::{FolderCardFacts, FolderShape};
use plx_ui::theme;
use plx_ui::widgets::{Art, PageGround, StatusKind, StatusOverlay};
use plx_ui::{Env, Painter, Rect};

use super::registry::{
    tile_facts, AppFx, CardKeys, CardPageMemory, CollectionFoldersLike, ContentArg, ContentLike,
    ContentReq, PageMemory,
};

const RETRY_ELEM: u32 = 1;
const TAB_ELEM_BASE: u32 = 0x100;
const ROW_RETRY_BASE: u32 = 0x800;
const FIRST_CARD_ELEM: u32 = 0x1000;
const MISSING_CARD_ELEM: u32 = 0xF000_0000;

const HEAD_GROUP: GroupId = GroupId(9);
const TABS_GROUP: GroupId = GroupId(0);
const GRID_GROUP: GroupId = GroupId(1);
const STATUS_GROUP: GroupId = GroupId(2);
const ROW_GROUP_BASE: u32 = 100;
const ROW_STATE_GROUP_BASE: u32 = 1000;

fn row_group(i: usize) -> GroupId { GroupId(ROW_GROUP_BASE + i as u32) }
fn row_state_group(i: usize) -> GroupId { GroupId(ROW_STATE_GROUP_BASE + i as u32) }

// Header/hero geometry, aligned with the Collection page's 96px content edge.
const HEAD_TOP: f32 = MARGIN_X;
const ART_W: f32 = 200.0;
const ART_H: f32 = 300.0;
const HEADER_GAP: f32 = theme::space::XL;
const TEXT_W: f32 = 1344.0;
const SUBTITLE_DY: f32 = 88.0;
const HEAD_H: f32 = HEAD_TOP + ART_H + 64.0;
const TAB_H: f32 = 72.0;
const GRID_TOP: f32 = HEAD_H + TAB_H + 24.0;
const CONTENT_TOP: f32 = MARGIN_X;
const ROW_STATE_H: f32 = 124.0;
const SHELF_STYLE: RowStyle = RowStyle::HOME;
const SHELF_LABEL_H: f32 = TITLE_DY + CARD_DY;
const TAB_PAD: f32 = 28.0;
const TAB_GAP: f32 = 14.0;
const TAB_H_PILL: f32 = 56.0;
const RETRY_PILL_W: f32 = 190.0;
const RETRY_PILL_H: f32 = 52.0;
const STATUS_FRAME: Rect = Rect {
    x: MARGIN_X,
    y: GRID_TOP,
    w: SCR_W - 2.0 * MARGIN_X,
    h: SCR_H - MARGIN_Y - GRID_TOP,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sec {
    Head,
    Tabs,
    Grid,
    Row(usize),
    RowState(usize),
    Status,
}

fn cstring(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap_or_default()
}

/// One source's visible label: its own label, or the shared localized fallback when a provider
/// gave none. Kept in one helper so the tab strip, the row heading and the failed-row state all
/// say the same thing.
fn source_label(label: &str, index: usize) -> String {
    if label.trim().is_empty() {
        format!("{} {}", plx_os::i18n::msg::nuvio_collections_source(), index + 1)
    } else {
        label.to_string()
    }
}

fn tab_labels(page: &FolderPage) -> Vec<String> {
    let mut labels = Vec::new();
    if page.all_available {
        labels.push(plx_os::i18n::msg::browse_library_all().to_string());
    }
    for (i, source) in page.sources.iter().enumerate() {
        labels.push(source_label(&source.label, i));
    }
    labels
}

fn tab_selection(page: &FolderPage, index: usize) -> Option<FolderSelection> {
    let all = page.all_available;
    if all {
        if index == 0 { Some(FolderSelection::All) } else {
            let i = index - 1;
            (i < page.sources.len()).then_some(FolderSelection::Source(i))
        }
    } else {
        (index < page.sources.len()).then_some(FolderSelection::Source(index))
    }
}

fn tab_index(page: &FolderPage, selection: FolderSelection) -> Option<usize> {
    match selection {
        FolderSelection::All => page.all_available.then_some(0),
        FolderSelection::Source(i) => {
            if i >= page.sources.len() { return None; }
            Some(i + usize::from(page.all_available))
        }
    }
}

fn tab_rects(page: &FolderPage, measure: &dyn Measure, top: f32) -> Vec<Rect> {
    let mut out = Vec::new();
    let labels = tab_labels(page);
    let mut x = MARGIN_X;
    let y = top + (TAB_H - TAB_H_PILL) * 0.5;
    for label in labels {
        let w = measure.width_str(&label, theme::size::BODY, true) + 2.0 * TAB_PAD;
        out.push(Rect::new(x, y, w, TAB_H_PILL));
        x += w + TAB_GAP;
    }
    out
}

fn folder_facts<'a>(page: &'a FolderPage, hide_title: bool, hero_precedence: bool) -> FolderCardFacts<'a> {
    FolderCardFacts {
        owner: page as *const FolderPage as usize,
        src: page.sid.raw(),
        shape: FolderShape::from_wire(&page.tile_shape),
        title: if !page.folder_title.is_empty() { page.folder_title.as_str() } else { page.visible_title.as_str() },
        cover: page.cover_image_url.as_deref().unwrap_or(""),
        hero: page.hero_backdrop_url.as_deref().unwrap_or(""),
        collection_backdrop: page.collection_backdrop_url.as_deref().unwrap_or(""),
        logo: "",
        emoji: "",
        hide_title,
        gif: "",
        gif_enabled: false,
        glow: page.focus_glow_enabled,
        hero_precedence,
    }
}

/// The folder header art box for its tile shape, centred vertically in the poster header band so
/// a landscape or square folder does not draw a small shape bottom-aligned in a portrait slot.
fn header_art_rect(shape: FolderShape, top: f32) -> Rect {
    let (w, h) = match shape {
        FolderShape::Poster => (ART_W, ART_H),
        FolderShape::Landscape => (360.0, 360.0 * 9.0 / 16.0),
        FolderShape::Square => (ART_H, ART_H),
    };
    Rect::new(MARGIN_X, top + (ART_H - h) * 0.5, w, h)
}

fn visible_title(page: &FolderPage) -> String {
    if page.hide_title { return String::new(); }
    let title = if !page.folder_title.is_empty() { &page.folder_title } else { &page.visible_title };
    match page.cover_emoji.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(emoji) => format!("{emoji}  {title}"),
        None => title.to_string(),
    }
}

struct FolderCards<'a> {
    items: &'a [PmsMovie],
    cards: &'a CardKeys,
    policy: plx_ui::caption_policy::CaptionPolicy,
    more: bool,
    page_epoch: u32,
}

impl<H: Host<Elem = u32>> CardSource<H> for FolderCards<'_> {
    fn len(&self) -> usize { self.items.len() }

    fn elem(&self, i: usize) -> u32 {
        self.items.get(i)
            .and_then(|item| self.cards.elem_for(item.sid, &item.rk))
            .unwrap_or(MISSING_CARD_ELEM)
    }

    fn index_of(&self, e: &u32) -> Option<usize> {
        let id = self.cards.get(*e)?;
        self.items.iter().position(|item| {
            plx_plex::plex::same_item((item.sid, item.rk.as_str()), (id.sid, id.rk.as_str()))
        })
    }

    fn art(&self, i: usize) -> Art<'_> {
        Art::Poster(self.items.get(i).map(tile_facts::of))
    }

    fn label(&self, i: usize) -> TileLabel {
        match self.items.get(i) {
            Some(item) => {
                let facts = plx_ui::caption_policy::CaptionFacts {
                    address_on_art: item.kind == 3 || (item.kind == 2 && item.season_index > 0),
                    ..tile_facts::caption_facts(item)
                };
                crate::registry::captions::label(&self.policy, &facts, None)
            }
            None => TileLabel::default(),
        }
    }

    fn more(&self) -> bool { self.more }

    fn page_epoch(&self) -> u32 { self.page_epoch }

    fn progress(&self, i: usize) -> Option<f32> { self.items.get(i)?.resume_frac() }

    fn subject(&self, i: usize) -> Option<std::borrow::Cow<'_, str>> {
        self.items.get(i).map(|item| std::borrow::Cow::Borrowed(item.rk.as_str()))
    }

    /// The item's own title, whatever the focused caption policy decides to show under it.
    fn a11y_title(&self, i: usize) -> Option<std::borrow::Cow<'_, str>> {
        self.items.get(i).map(|item| std::borrow::Cow::Borrowed(item.title.as_str()))
    }

    fn overlay(&self, p: Painter, i: usize, tile: &plx_ui::cards::Tile, measure: &dyn Measure) {
        let Some(item) = self.items.get(i) else { return };
        let persistent = crate::registry::member_label(item);
        if !persistent.is_empty() {
            plx_ui::widgets::poster_label(p, tile.rect, tile.radius, &persistent, measure);
        }
        if let Some(frac) = item.resume_frac() {
            plx_ui::cards::resume_bar(p, tile.rect, frac, tile.radius);
        }
    }
}

struct Page {
    entry: EntryId,
    collection: String,
    folder: String,
    cards: CardKeys,
    policy: plx_ui::caption_policy::CaptionPolicy,
    synced: Option<u64>,
    return_pending: bool,
    focus_elem: Option<u32>,
    restore_elem: Option<u32>,
    links: Vec<Link>,
    tab_count: usize,
    status_action: bool,
    row_retry: Vec<bool>,
}

impl Page {
    fn page<'a, H: CollectionFoldersLike>(&self, cx: &Cx<'a, H>) -> Option<&'a FolderPage> {
        let view = H::collection_folders(cx);
        view.current().filter(|p| p.matches(&self.collection, &self.folder))
    }

    fn view<'a, H: CollectionFoldersLike>(&self, cx: &Cx<'a, H>) -> CollectionFolderView<'a> {
        H::collection_folders(cx)
    }

    fn shows_elem(&self, page: Option<&FolderPage>, elem: u32) -> bool {
        let (Some(page), Some(id)) = (page, self.cards.get(elem)) else { return false };
        let has = |items: &[PmsMovie]| items.iter().any(|m| {
            plx_plex::plex::same_item((m.sid, m.rk.as_str()), (id.sid, id.rk.as_str()))
        });
        has(&page.all.items) || page.sources.iter().any(|s| has(&s.items))
    }

    fn items<'a>(&self, page: Option<&'a FolderPage>, row: Option<usize>) -> &'a [PmsMovie] {
        let Some(page) = page else { return &[] };
        match row {
            Some(i) => page.sources.get(i).map_or(&[], |s| s.items.as_slice()),
            None => page.items(),
        }
    }

    fn cards<'a>(&'a self, page: Option<&'a FolderPage>, row: Option<usize>, policy: plx_ui::caption_policy::CaptionPolicy) -> Option<FolderCards<'a>> {
        let items = self.items(page, row);
        let state = match (page, row) {
            (Some(page), None) => page.active_state(),
            (Some(page), Some(i)) => page.sources.get(i),
            _ => None,
        };
        let more = state.is_some_and(|s| s.status == FolderSourceStatus::Ready && s.has_more && !s.want_more);
        let page_epoch = state.map_or(0, |s| s.page);
        (!items.is_empty()).then_some(FolderCards { items, cards: &self.cards, policy, more, page_epoch })
    }

    fn area_more(&self, page: Option<&FolderPage>, row: Option<usize>) -> bool {
        match (page, row) {
            (Some(page), None) => page.active_state().is_some_and(|s| {
                s.status == FolderSourceStatus::Ready && s.has_more && !s.want_more
            }),
            (Some(page), Some(i)) => page.sources.get(i).is_some_and(|s| {
                s.status == FolderSourceStatus::Ready && s.has_more && !s.want_more
            }),
            _ => false,
        }
    }

    fn sync<H: CollectionFoldersLike>(&mut self, cx: &Cx<'_, H>, page: Option<&FolderPage>) {
        let view = self.view(cx);
        let rev = view.revision();
        if self.synced == Some(rev) { return; }
        self.synced = Some(rev);
        if let Some(page) = page {
            let mut present = Vec::new();
            for item in page.all.items.iter().chain(page.sources.iter().flat_map(|s| s.items.iter())) {
                if self.cards.elem_for(item.sid, &item.rk).is_none() {
                    self.cards.intern(item.sid, &item.rk, "nuvio-folder");
                }
                if let Some(elem) = self.cards.elem_for(item.sid, &item.rk) { present.push(elem); }
            }
            let keep: std::collections::HashSet<u32> = present.into_iter()
                .chain(self.focus_elem).chain(self.restore_elem).collect();
            self.cards.prune(keep.len(), |elem| keep.contains(&elem));
            self.tab_count = if page.view_mode == FolderViewMode::TabbedGrid { tab_labels(page).len() } else { 0 };
            self.status_action = page.open_error.is_some()
                || (page.view_mode == FolderViewMode::TabbedGrid
                    && page.active_state().is_some_and(|s| s.status == FolderSourceStatus::Error));
            self.row_retry = page.sources.iter().map(|s| s.status == FolderSourceStatus::Error).collect();
            let next = self.build_links(page);
            self.links = next;
        } else {
            self.links.clear();
            self.tab_count = 0;
            self.status_action = false;
            self.row_retry.clear();
        }
    }

    fn build_links(&self, page: &FolderPage) -> Vec<Link> {
        let mut out = Vec::new();
        let tabbed = page.view_mode == FolderViewMode::TabbedGrid;
        let tabs = if tabbed { tab_labels(page) } else { Vec::new() };
        if tabbed {
            let grid_has_cards = !self.items(Some(page), None).is_empty();
            let status_retry = self.retry_focusable(page);
            if !tabs.is_empty() {
                if grid_has_cards {
                    out.push(Link { from: TABS_GROUP, dir: Dir::Down, to: GRID_GROUP });
                    out.push(Link { from: GRID_GROUP, dir: Dir::Up, to: TABS_GROUP });
                } else if status_retry {
                    out.push(Link { from: TABS_GROUP, dir: Dir::Down, to: STATUS_GROUP });
                    out.push(Link { from: STATUS_GROUP, dir: Dir::Up, to: TABS_GROUP });
                }
            }
            return out;
        }
        if page.open_error.is_some() { return out; }
        let mut keys = Vec::new();
        for (i, state) in page.sources.iter().enumerate() {
            match state.status {
                FolderSourceStatus::Ready if !state.items.is_empty() => keys.push(Sec::Row(i)),
                FolderSourceStatus::Error => keys.push(Sec::RowState(i)),
                _ => {}
            }
        }
        for pair in keys.windows(2) {
            let from = match pair[0] { Sec::Row(i) => row_group(i), Sec::RowState(i) => row_state_group(i), _ => continue };
            let to = match pair[1] { Sec::Row(i) => row_group(i), Sec::RowState(i) => row_state_group(i), _ => continue };
            out.push(Link { from, dir: Dir::Down, to });
            out.push(Link { from: to, dir: Dir::Up, to: from });
        }
        out
    }

    fn elem_for(&self, k: Sec) -> Option<u32> {
        match k {
            Sec::Status => self.status_action.then_some(RETRY_ELEM),
            Sec::RowState(i) => self.row_retry.get(i).copied().unwrap_or(false).then_some(ROW_RETRY_BASE + i as u32),
            _ => None,
        }
    }

    fn plain_count(&self, k: Sec) -> usize {
        match k {
            Sec::Tabs => self.tab_count,
            Sec::Status | Sec::RowState(_) => usize::from(self.elem_for(k).is_some()),
            _ => 0,
        }
    }

    fn retry_focusable(&self, page: &FolderPage) -> bool {
        if page.open_error.is_some() { return true; }
        if page.view_mode != FolderViewMode::TabbedGrid { return false; }
        page.active_state().is_some_and(|s| s.status == FolderSourceStatus::Error)
    }

    fn find_item<'a>(&self, page: Option<&'a FolderPage>, elem: u32) -> Option<&'a PmsMovie> {
        let page = page?;
        let id = self.cards.get(elem)?;
        let find = |items: &'a [PmsMovie]| items.iter().find(|m| {
            plx_plex::plex::same_item((m.sid, m.rk.as_str()), (id.sid, id.rk.as_str()))
        });
        if let Some(item) = find(&page.all.items) { return Some(item); }
        for state in &page.sources {
            if let Some(item) = find(&state.items) { return Some(item); }
        }
        None
    }

    fn memory(&self, focus: Option<FocusKey<u32>>) -> CardPageMemory {
        let elem = focus.map(|k| k.elem)
            .filter(|e| *e >= FIRST_CARD_ELEM && *e < MISSING_CARD_ELEM)
            .or(self.focus_elem)
            .or(self.restore_elem);
        CardPageMemory {
            cards: self.cards.clone(),
            header_marked: false,
            total: 0,
            counts: Vec::new(),
            generation: 0,
            focus_index: None,
            focus_elem: elem,
        }
    }
}

struct StatusView {
    overlay: StatusOverlay<'static>,
    action: bool,
}

fn status_for<'a>(
    page: Option<&FolderPage>,
    tick: u32,
    _measure: &dyn Measure,
) -> Option<StatusView> {
    let page = page?;
    if let Some(_error) = page.open_error.as_deref() {
        let overlay = StatusOverlay::new(Rect::FULL, plx_os::i18n::msg::browse_home_failed_c(), StatusKind::Failed)
            .page(plx_ui::icons::Icon::ServerBadgeMinus)
            .action(plx_os::i18n::msg::browse_action_retry_c());
        return Some(StatusView { overlay, action: true });
    }
    if !page.header_ready {
        // placeholder-exempt: builds the value only; counted where drawn (StatusOverlay::draw_geometry, Working)
        return Some(StatusView {
            overlay: StatusOverlay::new(STATUS_FRAME, plx_os::i18n::msg::browse_collection_loading_c(), StatusKind::Working).phase(tick),
            action: false,
        });
    }
    if page.view_mode != FolderViewMode::TabbedGrid {
        if page.sources.is_empty() {
            return Some(StatusView {
                overlay: StatusOverlay::new(STATUS_FRAME, plx_os::i18n::msg::browse_collection_empty_c(), StatusKind::Empty),
                action: false,
            });
        }
        return None;
    }
    let Some(state) = page.active_state() else {
        // placeholder-exempt: builds the value only; counted where drawn (StatusOverlay::draw_geometry, Working)
        return Some(StatusView {
            overlay: StatusOverlay::new(STATUS_FRAME, plx_os::i18n::msg::browse_collection_loading_c(), StatusKind::Working).phase(tick),
            action: false,
        });
    };
    match state.status {
        FolderSourceStatus::Idle | FolderSourceStatus::Loading => Some(StatusView {
            // placeholder-exempt: builds the value only; counted where drawn (StatusOverlay::draw_geometry, Working)
            overlay: StatusOverlay::new(STATUS_FRAME, plx_os::i18n::msg::browse_collection_loading_c(), StatusKind::Working).phase(tick),
            action: false,
        }),
        FolderSourceStatus::Error => {
            let overlay = StatusOverlay::new(STATUS_FRAME, plx_os::i18n::msg::browse_home_failed_c(), StatusKind::Failed)
                .action(plx_os::i18n::msg::browse_action_retry_c());
            Some(StatusView { overlay, action: true })
        }
        FolderSourceStatus::Ready if state.items.is_empty() => Some(StatusView {
            overlay: StatusOverlay::new(STATUS_FRAME, plx_os::i18n::msg::browse_collection_empty_c(), StatusKind::Empty),
            action: false,
        }),
        FolderSourceStatus::Ready => None,
    }
}

pub struct CollectionFolderScreen {
    page: Page,
    stack: Stack<Sec>,
    teardown_closed: bool,
    ground: PageGround,
    ground_seeded: bool,
    /// Test-only counter of how many times the tab strip measured its labels.
    #[cfg(test)]
    _measured: (),
}

impl CollectionFolderScreen {
    pub const SHAPE: &'static str = "CollectionFolderScreen{entry:u32,collection:String,folder:String,return_pending:bool,next_elem:u32,card_keys:[{sid:u32,rk:String,elem:u32}],stack:Stack{scroll:{pos:f32,vel:f32},target:f32,sections:[Grid{bands,pop},Shelf{motion}]}}";

    pub fn new(entry: EntryId, collection: String, folder: String) -> Self {
        Self {
            page: Page {
                entry,
                collection,
                folder,
                cards: CardKeys::new(FIRST_CARD_ELEM),
                policy: crate::registry::caption_policy_of(plx_plex::plex::session::UnderPosters::DEFAULT),
                synced: None,
                return_pending: false,
                focus_elem: None,
                restore_elem: None,
                links: Vec::new(),
                tab_count: 0,
                status_action: false,
                row_retry: Vec::new(),
            },
            stack: Stack::new(entry).hold_hint().home_when_unfocused(true),
            teardown_closed: false,
            ground: PageGround::new(),
            ground_seeded: false,
            #[cfg(test)]
            _measured: (),
        }
    }

    pub fn restore(&mut self, memory: &CardPageMemory) {
        self.page.cards.merge(&memory.cards, FIRST_CARD_ELEM, "nuvio-folder");
        self.page.restore_elem = memory.focus_elem;
        self.page.focus_elem = memory.focus_elem;
        self.page.return_pending = memory.focus_elem.is_some();
    }

    fn entry(&self) -> EntryId { self.page.entry }

    fn selection_command(selection: FolderSelection) -> CollectionFoldersCmd {
        CollectionFoldersCmd::SelectSource(selection)
    }

    fn push_cmd<H: Host<Fx = AppFx>>(&self, cmd: CollectionFoldersCmd, fx: &mut Effects<'_, H>) {
        fx.push(plx_machine::machine::Fx::App(AppFx::Store(
            plx_data::stores::StoreId::CollectionFolders,
            plx_data::stores::StoreCmd::CollectionFolders(cmd),
        )));
    }

    fn request_open<H: CollectionFoldersLike>(&self, fx: &mut Effects<'_, H>) {
        self.push_cmd(CollectionFoldersCmd::Open {
            collection: self.page.collection.clone(),
            folder: self.page.folder.clone(),
        }, fx);
    }

    fn focused_item<'a, H: CollectionFoldersLike>(&self, focus: Option<FocusKey<u32>>, cx: &Cx<'a, H>) -> Option<&'a PmsMovie> {
        let elem = focus.filter(|k| k.entry == self.entry()).map(|k| k.elem)?;
        self.page.find_item(self.page.page(cx), elem)
    }

    fn tick<H: ContentLike + CollectionFoldersLike>(&mut self, t: Tick, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) {
        let page = self.page.page(cx);
        let focus_key = cx.focus.current.filter(|k| k.entry == self.entry());
        self.page.focus_elem = focus_key.map(|k| k.elem);
        if self.page.return_pending {
            let settled = focus_key.is_some_and(|k| self.page.shows_elem(page, k.elem))
                || self.page.restore_elem.is_some_and(|e| self.page.shows_elem(page, e));
            if settled { self.page.return_pending = false; }
        }
        let focused = focus_key.and_then(|k| self.page.find_item(page, k.elem));
        let first = page.and_then(|p| p.items().first());
        let target = PageGround::page_target(focused.or(first).map(tile_facts::of));
        if self.ground_seeded { self.ground.key_target(target, t.dt()); }
        else { self.ground.jump_target(target); self.ground_seeded = true; }
        if let Some(page) = page {
            let next = self.page.build_links(page);
            if next != self.page.links { self.page.links = next; fx.invalidate(Provenance::Nav); }
        }
    }

    fn draw_header(p: Painter, page: &FolderPage, measure: &dyn Measure, scroll: f32) {
        let top = HEAD_TOP - scroll;
        let shape = FolderShape::from_wire(&page.tile_shape);
        let art = header_art_rect(shape, top);
        let col_x = art.x + art.w + HEADER_GAP;
        let text_w = TEXT_W.min(SCR_W - MARGIN_X - col_x).max(0.0);
        let title = visible_title(page);
        // The header art is the shared folder-card surface with hero precedence
        // (heroBackdropUrl → cover → collection backdrop); the text column carries the visible
        // title/logo and collection subtitle. A hidden title still names the page for a11y.
        let facts = folder_facts(page, true, true);
        plx_ui::widgets::card_named(p, art, Art::Folder(Some(facts)), None, theme::CARD_RING_RAD, false, 1.0, 0.0);
        let logo = page.title_logo_url.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("");
        if !logo.is_empty() {
            let band = Rect::new(col_x, top, text_w, plx_ui::hero_logo::band_h(plx_ui::hero_logo::LogoRung::Compact));
            plx_ui::hero_logo::HeroLogo::new(page.sid.raw(), logo, &title, plx_ui::hero_logo::LogoRung::Compact)
                .draw(p, band, measure);
        } else if !title.is_empty() {
            let fitted = measure.fit_line(&title, text_w, theme::size::DISPLAY, true);
            Label::new(fitted.as_ptr(), theme::size::DISPLAY, theme::TEXT_PRIMARY).bold()
                .v(VAlign::CapTop).draw(p, Rect::new(col_x, top, text_w, 0.0));
        }
        let subtitle = if page.hide_title { "" } else if !page.collection_title.is_empty() {
            page.collection_title.as_str()
        } else { page.subtitle.as_str() };
        if !subtitle.is_empty() {
            let fitted = measure.fit_line(subtitle, text_w, theme::size::LABEL, false);
            Label::new(fitted.as_ptr(), theme::size::LABEL, theme::TEXT_SECONDARY)
                .v(VAlign::CapTop).draw(p, Rect::new(col_x, top + SUBTITLE_DY, text_w, 0.0));
        }
    }

    fn draw_tabs(p: Painter, page: &FolderPage, focused_elem: Option<u32>, measure: &dyn Measure, top: f32) {
        let labels = tab_labels(page);
        let rects = tab_rects(page, measure, top);
        let selected = tab_index(page, page.selection);
        for (i, (label, rect)) in labels.iter().zip(rects).enumerate() {
            let elem = TAB_ELEM_BASE + i as u32;
            let focused = focused_elem == Some(elem);
            let is_selected = selected == Some(i);
            let (top_col, bot_col, ink) = if focused {
                (theme::ACCENT, theme::ACCENT, theme::ACCENT_INK)
            } else if is_selected {
                (theme::TAB_PLATE_SELECTED, theme::TAB_PLATE_SELECTED_OVER, theme::TEXT_PRIMARY)
            } else {
                (theme::TAB_PLATE_IDLE, theme::TAB_PLATE_IDLE, theme::CONTROL_TEXT_REST)
            };
            p.rect(rect, rect.h * 0.5, top_col, bot_col, 0.0);
            let text = cstring(label);
            Label::new(text.as_ptr(), theme::size::BODY, ink).h(plx_ui::label::HAlign::Center)
                .draw(p, rect);
        }
    }

    fn draw_row_state(p: Painter, i: usize, state: &FolderSourceState, focused: bool, rect: Rect, measure: &dyn Measure) {
        let label = source_label(&state.label, i);
        let fitted = measure.fit_line(&label, TEXT_W, theme::size::HEADLINE, true);
        Label::new(fitted.as_ptr(), theme::size::HEADLINE, theme::TEXT_PRIMARY).bold()
            .v(VAlign::CapTop).draw(p, Rect::new(MARGIN_X, rect.y, TEXT_W, 0.0));
        // placeholder-exempt: this builds the caption only; draw() counts the visible row wait below.
        let text = match state.status {
            FolderSourceStatus::Idle | FolderSourceStatus::Loading => plx_os::i18n::msg::browse_collection_loading().to_string(),
            FolderSourceStatus::Error => plx_os::i18n::msg::browse_home_failed().to_string(),
            FolderSourceStatus::Ready => plx_os::i18n::msg::browse_collection_empty().to_string(),
        };
        let line = cstring(&text);
        Label::new(line.as_ptr(), theme::size::LABEL, theme::TEXT_SECONDARY)
            .v(VAlign::CapTop).draw(p, Rect::new(MARGIN_X, rect.y + 52.0, TEXT_W, 0.0));
        if state.status == FolderSourceStatus::Error {
            let pill = Rect::new(MARGIN_X, rect.y + 88.0, RETRY_PILL_W, RETRY_PILL_H);
            let (top, bot, ink) = if focused {
                (theme::ACCENT, theme::ACCENT, theme::ACCENT_INK)
            } else {
                (theme::TAB_PLATE_SELECTED, theme::TAB_PLATE_SELECTED_OVER, theme::TEXT_PRIMARY)
            };
            p.rect(pill, pill.h * 0.5, top, bot, 0.0);
            let label = cstring(&plx_os::i18n::msg::browse_action_retry());
            Label::new(label.as_ptr(), theme::size::BODY, ink).h(plx_ui::label::HAlign::Center)
                .draw(p, pill);
        }
    }

    fn activate_elem<H: ContentLike + CollectionFoldersLike>(&mut self, elem: u32, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) -> Handled {
        let page = self.page.page(cx);
        if elem >= TAB_ELEM_BASE && elem < ROW_RETRY_BASE {
            let index = (elem - TAB_ELEM_BASE) as usize;
            if let Some(selection) = page.and_then(|p| tab_selection(p, index)) {
                self.page.return_pending = false;
                let cmd = Self::selection_command(selection);
                self.push_cmd(cmd, fx);
                fx.invalidate(Provenance::Input);
                return Handled::Yes;
            }
            return Handled::No;
        }
        if elem == RETRY_ELEM {
            self.page.return_pending = false;
            self.push_cmd(CollectionFoldersCmd::Retry, fx);
            fx.invalidate(Provenance::Input);
            return Handled::Yes;
        }
        if elem >= ROW_RETRY_BASE && elem < ROW_RETRY_BASE + 0x100 {
            self.page.return_pending = false;
            self.push_cmd(CollectionFoldersCmd::Retry, fx);
            fx.invalidate(Provenance::Input);
            return Handled::Yes;
        }
        Handled::No
    }

    fn request_want<H: ContentLike + CollectionFoldersLike>(&mut self, sec: Option<Sec>, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) {
        let Some(page) = self.page.page(cx) else { return };
        let cmd = match sec {
            Some(Sec::Grid) if self.page.area_more(Some(page), None) => Some(CollectionFoldersCmd::LoadMore { source: None }),
            Some(Sec::Row(i)) if self.page.area_more(Some(page), Some(i)) => Some(CollectionFoldersCmd::LoadMore { source: Some(i) }),
            _ => None,
        };
        if let Some(cmd) = cmd { self.push_cmd(cmd, fx); }
    }

    fn sync_policy<H: CollectionFoldersLike>(&mut self, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) {
        if crate::registry::moved(&mut self.page.policy, crate::registry::captions::policy_for(H::screen_inputs(cx))) {
            fx.invalidate(Provenance::Nav);
        }
    }
}

impl LogicalState for CollectionFolderScreen {
    fn write(&self, c: &mut Canon) {
        let page = &self.page;
        c.u32(page.entry.0).str(&page.collection).str(&page.folder).bool(page.return_pending)
            .u32(page.cards.next).seq(page.cards.len());
        for key in &page.cards.keys { c.u32(key.sid.raw() as u32).str(&key.rk).u32(key.elem); }
        self.stack.write(c);
    }
    fn probe(&self, out: &mut String) {
        out.push_str(&format!("nuvio_folder collection={} folder={} cards={} next={} return_pending={}",
            self.page.collection, self.page.folder, self.page.cards.len(), self.page.cards.next, self.page.return_pending));
    }
}

impl<H: ContentLike + CollectionFoldersLike> StackPage<H> for Page {
    type Key = Sec;
    type Cards<'a> = FolderCards<'a>;

    fn revision(&self, cx: &Cx<'_, H>) -> u64 {
        let view = H::collection_folders(cx);
        let status = self.page(cx).map_or(0, |p| {
            let active = p.active_state().map_or(0, |s| match s.status {
                FolderSourceStatus::Idle => 1,
                FolderSourceStatus::Loading => 2,
                FolderSourceStatus::Ready => 3,
                FolderSourceStatus::Error => 4,
            });
            let rows = p.sources.iter().fold(0u64, |acc, s| (acc << 4) | match s.status {
                FolderSourceStatus::Idle => 1,
                FolderSourceStatus::Loading => 2,
                FolderSourceStatus::Ready => 3,
                FolderSourceStatus::Error => 4,
            });
            let mode = match p.view_mode {
                FolderViewMode::TabbedGrid => 1,
                FolderViewMode::Rows => 2,
                FolderViewMode::FollowLayout => 3,
            };
            let selection = match p.selection { FolderSelection::All => 0u64, FolderSelection::Source(i) => (i as u64 + 1) << 20 };
            (mode << 12) | u64::from(p.header_ready) << 8 | u64::from(p.open_error.is_some()) << 9 | (active << 4) | rows | selection
        });
        view.revision().wrapping_mul(1_000_003).wrapping_add(status)
    }

    fn pending(&self, cx: &Cx<'_, H>, want: &u32) -> bool {
        self.return_pending && self.cards.get(*want).is_some()
            && !self.shows_elem(self.page(cx), *want)
    }

    fn sections(&self, cx: &Cx<'_, H>, out: &mut Vec<SectionSpec<Sec>>) {
        let page = self.page(cx);
        out.push(SectionSpec::new(Sec::Head, Kind::Custom { height: HEAD_H, focusable: false }, HEAD_GROUP)
            .ranked(0).named("head"));
        let tabbed = page.map_or(true, |p| p.view_mode == FolderViewMode::TabbedGrid);
        let tabs = page.map(tab_labels).unwrap_or_default();
        if tabbed && !tabs.is_empty() {
            let height = HEAD_H + TAB_H + 24.0 - HEAD_H;
            out.push(SectionSpec::new(Sec::Tabs, Kind::Custom { height, focusable: true }, TABS_GROUP)
                .ranked(1).named("tabs"));
        }
        if tabbed {
            out.push(SectionSpec::new(Sec::Grid, Kind::Grid { spec: GridSpec::new(GRID_TOP, CONTENT_TOP) }, GRID_GROUP)
                .ranked(2).named("items"));
            let retry = page.is_some_and(|p| status_for(Some(p), cx.tick.ms, cx.measure).is_some_and(|s| s.action));
            let rect = if retry {
                status_for(page, cx.tick.ms, cx.measure)
                    .and_then(|s| s.overlay.action_frame_measured(cx.measure))
                    .unwrap_or(STATUS_FRAME)
            } else { STATUS_FRAME };
            out.push(SectionSpec::new(Sec::Status, Kind::Overlay { rect, focusable: retry }, STATUS_GROUP)
                .ranked(3).named("status"));
        } else if page.is_some_and(|p| p.open_error.is_some() || p.sources.is_empty()) {
            let retry = page.is_some_and(|p| p.open_error.is_some());
            let rect = if retry {
                status_for(page, cx.tick.ms, cx.measure)
                    .and_then(|s| s.overlay.action_frame_measured(cx.measure))
                    .unwrap_or(Rect::FULL)
            } else { STATUS_FRAME };
            out.push(SectionSpec::new(Sec::Status, Kind::Overlay { rect, focusable: retry }, STATUS_GROUP)
                .ranked(3).named("status"));
        } else if let Some(page) = page {
            for (i, state) in page.sources.iter().enumerate() {
                if state.status == FolderSourceStatus::Ready && !state.items.is_empty() {
                    out.push(SectionSpec::new(Sec::Row(i),
                        Kind::Shelf { style: &SHELF_STYLE, heading: SHELF_LABEL_H }, row_group(i))
                        .ranked(2).named_at("source", i));
                } else {
                    let retry = state.status == FolderSourceStatus::Error;
                    out.push(SectionSpec::new(Sec::RowState(i),
                        Kind::Custom { height: ROW_STATE_H, focusable: retry }, row_state_group(i))
                        .ranked(2).named_at("source_state", i));
                }
            }
        }
    }

    fn fallback(&self, _cx: &Cx<'_, H>, out: &mut Vec<Sec>) {
        out.extend([Sec::Tabs, Sec::Grid, Sec::Status]);
        out.extend((0..32).map(Sec::Row));
        out.push(Sec::Head);
    }

    fn caption_policy(&self, cx: &Cx<'_, H>, k: Sec) -> Option<plx_ui::caption_policy::CaptionPolicy> {
        matches!(k, Sec::Grid | Sec::Row(_))
            .then(|| crate::registry::captions::policy_for(H::screen_inputs(cx)))
    }

    fn cards<'a>(&'a self, cx: &'a Cx<'_, H>, k: Sec) -> Option<FolderCards<'a>> {
        let page = self.page(cx);
        let policy = crate::registry::captions::policy_for(H::screen_inputs(cx));
        match k {
            Sec::Grid => self.cards(page, None, policy),
            Sec::Row(i) => self.cards(page, Some(i), policy),
            _ => None,
        }
    }

    fn card_has_menu(&self, cx: &Cx<'_, H>, k: Sec, elem: &u32) -> bool {
        let page = self.page(cx);
        let row = match k { Sec::Row(i) => Some(i), Sec::Grid => None, _ => return false };
        let items = self.items(page, row);
        let Some(id) = self.cards.get(*elem) else { return false };
        items.iter().find(|m| plx_plex::plex::same_item((m.sid, m.rk.as_str()), (id.sid, id.rk.as_str())))
            .is_some_and(crate::registry::item_has_menu)
    }

    fn elem_of(&self, k: Sec) -> Option<u32> {
        self.elem_for(k)
    }

    fn plain_len(&self, k: Sec) -> usize { self.plain_count(k) }

    fn plain_elem(&self, k: Sec, n: usize) -> Option<u32> {
        match k {
            Sec::Tabs => (n < self.tab_count).then_some(TAB_ELEM_BASE + n as u32),
            _ => if n == 0 { self.elem_for(k) } else { None },
        }
    }

    fn plain_name(&self, k: Sec, _n: usize) -> Option<&'static str> {
        match k {
            Sec::Tabs => None,
            Sec::Status | Sec::RowState(_) => Some("retry"),
            _ => None,
        }
    }

    fn plain_a11y<'a>(&'a self, cx: &Cx<'_, H>, k: Sec, n: usize, mut a11y: plx_ui::a11y::A11y<'a>) -> plx_ui::a11y::A11y<'a> {
        match k {
            Sec::Tabs => {
                if let Some(page) = self.page(cx) {
                    if let Some(label) = tab_labels(page).get(n) {
                        a11y = a11y.with_label(label.clone());
                        if !page.folder_title.is_empty() { a11y = a11y.with_subject(page.folder_title.clone()); }
                    }
                }
            }
            Sec::Status | Sec::RowState(_) => {
                a11y = a11y.with_label(plx_os::i18n::msg::browse_action_retry());
            }
            _ => {}
        }
        a11y
    }

    fn plain_step(&self, k: Sec, at: usize, dir: Dir) -> Option<usize> {
        match (k, dir) {
            (Sec::Tabs, Dir::Left) => at.checked_sub(1),
            (Sec::Tabs, Dir::Right) => {
                let next = at.checked_add(1)?;
                (next < self.tab_count).then_some(next)
            }
            _ => None,
        }
    }

    fn focus_rect(&self, _cx: &Cx<'_, H>, k: Sec, section: Rect) -> Rect {
        match k {
            Sec::Tabs => Rect::new(MARGIN_X, section.y, SCR_W - 2.0 * MARGIN_X, TAB_H),
            Sec::RowState(_) => Rect::new(MARGIN_X, section.y + 88.0, RETRY_PILL_W, RETRY_PILL_H),
            Sec::Status => section,
            _ => section,
        }
    }

    fn element_rect(&self, cx: &Cx<'_, H>, k: Sec, n: usize, section: Rect) -> Rect {
        match k {
            Sec::Tabs => {
                let page = self.page(cx);
                page.map(|p| tab_rects(p, cx.measure, section.y).get(n).copied()).flatten().unwrap_or(section)
            }
            _ => self.focus_rect(cx, k, section),
        }
    }

    fn plain_group(&self, _cx: &Cx<'_, H>, k: Sec, id: GroupId, extent: Rect) -> GroupSpec {
        let len = self.plain_count(k).max(1);
        let (kind, elem) = match k {
            Sec::Tabs => (GroupKind::Row { wrap: false }, ElemKind::Bare),
            _ => (GroupKind::Free, ElemKind::Bare),
        };
        GroupSpec {
            id,
            kind,
            seat: Seat::First,
            reachable: AxisMask::BOTH,
            edge: [EdgeRule::Geometric, EdgeRule::Geometric, EdgeRule::Stop, EdgeRule::Stop],
            extent,
            len,
            elem,
        }
    }

    fn shelf_foot(&self, cx: &Cx<'_, H>, k: Sec) -> f32 {
        let Some(page) = self.page(cx) else { return 0.0 };
        match k {
            Sec::Row(i) if i + 1 < page.sources.len() => UNDER_LABEL_AIR,
            _ => 0.0,
        }
    }

    fn custom_draw(&self, k: Sec, f: &mut DrawFrame<'_, '_, H>, r: Rect, scroll: f32) {
        let p = f.painter.alpha(f.page_alpha);
        let page = self.page(f.cx);
        let focused = f.focus.current.filter(|key| key.entry == self.entry).map(|key| key.elem);
        match k {
            Sec::Head => if let Some(page) = page {
                CollectionFolderScreen::draw_header(p, page, f.measure, scroll);
            },
            Sec::Tabs => if let Some(page) = page {
                CollectionFolderScreen::draw_tabs(p, page, focused, f.measure, r.y);
            },
            Sec::RowState(i) => if let Some(page) = page {
                if let Some(state) = page.sources.get(i) {
                    let elem = ROW_RETRY_BASE + i as u32;
                    CollectionFolderScreen::draw_row_state(p, i, state, focused == Some(elem), r, f.measure);
                }
            },
            Sec::Status => if let Some(view) = status_for(page, f.cx.tick.ms, f.measure) {
                let focused = focused == Some(RETRY_ELEM);
                view.overlay.focused(focused).draw_measured(&Env::inert(), p, f.measure);
            },
            Sec::Grid | Sec::Row(_) => {}
        }
    }

    fn draw_heading(&self, k: Sec, f: &mut DrawFrame<'_, '_, H>, r: Rect, lift: f32) {
        let Sec::Row(i) = k else { return };
        let Some(page) = self.page(f.cx) else { return };
        let Some(state) = page.sources.get(i) else { return };
        let label = cstring(&source_label(&state.label, i));
        plx_ui::cards::draw_heading_c(f.painter.alpha(f.page_alpha).translate(0.0, r.y), &label, c"", c"", MARGIN_X, -lift, 1.0, f.measure);
    }
}


plx_ui::focusable_via_view!(CollectionFolderScreen, H: [ContentLike + CollectionFoldersLike], view);

impl CollectionFolderScreen {
    fn view<H: ContentLike + CollectionFoldersLike>(&self) -> impl Focusable<H> + '_ {
        self.stack.view(&self.page)
    }
}

impl<H: ContentLike + CollectionFoldersLike> Machine<H> for CollectionFolderScreen {
    type Ev = ScreenEvent<H>;
    fn step(&mut self, ev: &Self::Ev, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) -> Handled {
        self.sync_policy(cx, fx);
        if let ScreenEvent::RestoreMemory(PageMemory::NuvioFolder(memory)) = ev {
            self.restore(memory);
        }
        let page = self.page.page(cx);
        self.page.sync(cx, page);
        let card = match self.stack.on(&self.page, ev, cx, fx) {
            Some(StackEvent::Card(sec, card)) => Some((sec, card)),
            _ => match ev {
                ScreenEvent::Activate(elem) => {
                    return self.activate_elem(*elem, cx, fx);
                }
                _ => None,
            },
        };
        match ev {
            ScreenEvent::RestoreMemory(PageMemory::NuvioFolder(_)) => Handled::Yes,
            ScreenEvent::Tick(t) if matches!(ev, ScreenEvent::Tick(_)) => {
                if let Some((sec, CardEvent::Want(_))) = card {
                    self.request_want(Some(sec), cx, fx);
                }
                self.tick(*t, cx, fx);
                Handled::Yes
            }
            ScreenEvent::Enter(_) | ScreenEvent::Uncover => {
                self.request_open(fx);
                fx.invalidate(Provenance::Nav);
                Handled::Yes
            }
            ScreenEvent::FocusMoved { to, by, .. } => {
                if matches!(by, By::Dir | By::Pointer | By::Script) { self.page.return_pending = false; }
                if matches!(by, By::Dir | By::Pointer | By::Script) {
                    self.page.focus_elem = Some(to.elem);
                    fx.invalidate(Provenance::Input);
                }
                Handled::Yes
            }
            ScreenEvent::PressCommit(_) => {
                if let Some((_, CardEvent::Activate(elem))) = card {
                    if let Some(item) = self.page.find_item(self.page.page(cx), elem) {
                        fx.push(plx_machine::machine::Fx::App(AppFx::Content(ContentReq::Push(
                            ContentArg::Detail { sid: item.sid, rk: item.rk.clone() }))));
                    }
                } else if let Some(key) = cx.focus.current.filter(|k| k.entry == self.entry()) {
                    return self.activate_elem(key.elem, cx, fx);
                }
                Handled::Yes
            }
            ScreenEvent::PressHold(_) => {
                if let Some((_, CardEvent::Hold(_))) = card {
                    fx.push(plx_machine::machine::Fx::App(AppFx::Content(ContentReq::ItemMenu)));
                    Handled::Yes
                } else { Handled::No }
            }
            ScreenEvent::Input(InputEvent { kind: InputKind::Key { key: Key::Back, edge: Edge::Down, .. }, .. }) => {
                fx.push(plx_machine::machine::Fx::App(AppFx::Content(ContentReq::Back)));
                Handled::Yes
            }
            ScreenEvent::StoreChanged(ord, _) if *ord == plx_data::stores::StoreId::CollectionFolders.ord() => {
                let page = self.page.page(cx);
                self.page.sync(cx, page);
                Handled::Yes
            }
            ScreenEvent::WillLeave(Leave::ForGood) | ScreenEvent::Unmount => {
                if !self.teardown_closed {
                    self.teardown_closed = true;
                    self.push_cmd(CollectionFoldersCmd::Close, fx);
                }
                Handled::Yes
            }
            _ => Handled::No,
        }
    }
}

impl<H: ContentLike + CollectionFoldersLike> Screen<H> for CollectionFolderScreen {
    fn focused_card<'a>(&self, cx: &Cx<'a, H>, focus: Option<FocusKey<u32>>, at: Option<plx_ui::screen::At>) -> Option<plx_ui::screen::FocusedCard<'a>> {
        let item = self.focused_item(focus, cx)?;
        let placed = focus.zip(at).and_then(|(key, at)| Focusable::<H>::place(self, &key.elem, cx, at));
        Some(plx_ui::screen::FocusedCard::new(item, placed))
    }
    fn redraw_focused(&self, f: &mut DrawFrame<'_, '_, H>, focus: Option<FocusKey<u32>>) {
        self.stack.view(&self.page).redraw_focused(f, focus);
    }
    fn glides(&self) -> bool { true }
    fn held_step_ms(&self) -> Option<u32> { Some(crate::registry::CARD_REPEAT_MS) }
    fn name(&self) -> &'static str { super::registry::word::NUVIO_FOLDER }
    fn state(&self) -> &dyn LogicalState { self }
    fn crumb(&self, cx: &Cx<'_, H>) -> Option<std::borrow::Cow<'_, str>> {
        H::folder_back_to(cx).map(|name| std::borrow::Cow::Owned(name.into_owned()))
    }
    fn prepare(&mut self, _budget: &mut plx_ui::frame::Budget, _cx: &Cx<'_, H>) {}
    fn draw(&mut self, f: &mut DrawFrame<'_, '_, H>) {
        let page = self.page.page(f.cx);
        self.page.sync(f.cx, page);
        let p = f.painter.alpha(f.page_alpha);
        self.ground.draw(p, Rect::FULL);
        self.stack.view(&self.page).paint(f);
    }
    fn render(&self) -> RenderStrategy { RenderStrategy::Page }
    fn focus_source(&self) -> FocusSource { FocusSource::Engine }
    fn hit_source(&self) -> HitSource { HitSource::Engine }
    fn links(&self, out: &mut Vec<Link>) { out.extend(self.page.links.iter().copied()); }
    fn memory_at(&self, focus: Option<FocusKey<u32>>) -> PageMemory {
        PageMemory::NuvioFolder(self.page.memory(focus))
    }
    fn as_any(&self) -> Option<&dyn std::any::Any> { Some(self) }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> { Some(self) }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use plx_machine::machine::{FocusRead, InputOwner, PressRead};
    use plx_ui::fixture::FixtureMeasure;

    struct FolderHost;
    impl Host for FolderHost {
        type Arg = crate::registry::SettingsPage;
        type Fx = AppFx;
        type Msg = crate::registry::AppMsg;
        type Elem = u32;
        type Views<'a> = plx_data::collection_folders::CollectionFolderView<'a>;
        type Init = crate::registry::NoInit;
        type Memory = PageMemory;
    }
    impl crate::registry::ScreenInputsLike for FolderHost {
        fn screen_inputs<'a>(_: &Cx<'a, Self>) -> &'a crate::registry::ScreenInputs { crate::registry::caption_fixture() }
    }
    impl CollectionFoldersLike for FolderHost {
        fn collection_folders<'a>(cx: &Cx<'a, Self>) -> CollectionFolderView<'a> { cx.views }
    }

    const ENTRY: EntryId = EntryId(9);

    fn item(rk: &str) -> PmsMovie {
        PmsMovie { rk: rk.into(), title: rk.into(), ..Default::default() }
    }

    fn seed_page(page: &mut FolderPage, has_more: bool) {
        page.header_ready = true;
        page.folder_title = "Folder".into();
        page.collection_title = "Collection".into();
        page.all_available = true;
        page.show_all_tab = true;
        page.view_mode = FolderViewMode::TabbedGrid;
        page.selection = FolderSelection::All;
        page.sources = vec![
            FolderSourceState { label: "Source A".into(), status: FolderSourceStatus::Ready,
                items: vec![item("a0"), item("a1")], has_more, page: 1, ..Default::default() },
            FolderSourceState { label: "Source B".into(), status: FolderSourceStatus::Ready,
                items: vec![item("b0"), item("b1")], has_more, page: 1, ..Default::default() },
        ];
        page.all = FolderSourceState { label: "All".into(), status: FolderSourceStatus::Ready,
            items: vec![item("a0"), item("b0"), item("a1"), item("b1")], has_more, page: 1, ..Default::default() };
    }

    fn seeded_store() -> plx_data::stores::collection_folders::CollectionFolderStore {
        let mut store = plx_data::stores::collection_folders::CollectionFolderStore::default();
        store.install_for_test("col", "folder", |page| seed_page(page, false));
        store
    }

    fn cx<'a>(view: CollectionFolderView<'a>, focus: Option<FocusKey<u32>>) -> Cx<'a, FolderHost> {
        Cx {
            views: view,
            tick: Tick { ms: 0, dt_us: 16_667 },
            measure: &FixtureMeasure,
            modal: Default::default(),
            page_image: Default::default(),
            hold_hint: Default::default(),
            press: PressRead::default(),
            focus: FocusRead { current: focus, ..Default::default() },
            owner: InputOwner::Entry(ENTRY),
        }
    }

    fn step(screen: &mut CollectionFolderScreen, ev: ScreenEvent<FolderHost>, cx: &Cx<'_, FolderHost>) -> Vec<plx_machine::machine::Stamped<FolderHost>> {
        let mut present = plx_machine::present::Present::new();
        let mut out = Vec::new();
        let mut fx = Effects::new(&mut out,
            plx_machine::machine::MachineId::Instance(plx_machine::machine::InstanceId(9)), &mut present);
        Machine::<FolderHost>::step(screen, &ev, cx, &mut fx);
        drop(fx);
        out
    }

    pub(crate) fn folder_conforms() -> plx_ui::a11y::Namespaces {
        use plx_ui::a11y::conform;
        let mut namespaces = Vec::new();
        let _guard = plx_base::testlock::serial();
        let _policy = crate::registry::captions::PolicyPin::default_setting();
        let store = seeded_store();
        let mut screen = CollectionFolderScreen::new(ENTRY, "col".into(), "folder".into());
        let context = cx(store.view(), None);
        let _ = step(&mut screen, ScreenEvent::Tick(Tick { ms: 0, dt_us: 16_667 }), &context);
        namespaces.push(conform::<FolderHost, _>(&screen, &cx(store.view(), None)));
        namespaces
    }

    #[test]
    fn the_page_answers_accessibility_ids() {
        assert!(!folder_conforms().is_empty());
    }

    fn store_cmd(out: &[plx_machine::machine::Stamped<FolderHost>]) -> Option<&CollectionFoldersCmd> {
        out.iter().find_map(|e| match &e.fx {
            plx_machine::machine::Fx::App(AppFx::Store(plx_data::stores::StoreId::CollectionFolders,
                plx_data::stores::StoreCmd::CollectionFolders(cmd))) => Some(cmd),
            _ => None,
        })
    }

    #[test]
    fn a_tab_commit_selects_its_source_and_a_tab_moves_along_the_strip() {
        let _guard = plx_base::testlock::serial();
        let _policy = crate::registry::captions::PolicyPin::default_setting();
        let store = seeded_store();
        let mut screen = CollectionFolderScreen::new(ENTRY, "col".into(), "folder".into());
        let context = cx(store.view(), None);
        let _ = step(&mut screen, ScreenEvent::Tick(Tick { ms: 0, dt_us: 16_667 }), &context);

        let out = step(&mut screen, ScreenEvent::Activate(TAB_ELEM_BASE + 1), &context);
        assert!(matches!(store_cmd(&out), Some(CollectionFoldersCmd::SelectSource(FolderSelection::Source(0)))));

        let out = step(&mut screen, ScreenEvent::Activate(TAB_ELEM_BASE + 2), &context);
        assert!(matches!(store_cmd(&out), Some(CollectionFoldersCmd::SelectSource(FolderSelection::Source(1)))));

        let focus = FocusKey { entry: ENTRY, elem: TAB_ELEM_BASE };
        let context = cx(store.view(), Some(focus));
        let right = Focusable::<FolderHost>::neighbour(&screen, focus, Dir::Right, &context);
        assert!(matches!(right, plx_ui::screen::Step::Move(FocusKey { entry: ENTRY, elem }) if elem == TAB_ELEM_BASE + 1));
        let left = Focusable::<FolderHost>::neighbour(&screen, focus, Dir::Left, &context);
        assert!(matches!(left, plx_ui::screen::Step::Edge));
        let mut links = Vec::new();
        Screen::<FolderHost>::links(&screen, &mut links);
        assert!(links.iter().any(|l| l.from == TABS_GROUP && l.dir == Dir::Down && l.to == GRID_GROUP));
        assert!(links.iter().any(|l| l.from == GRID_GROUP && l.dir == Dir::Up && l.to == TABS_GROUP));
    }

    #[test]
    fn a_focused_card_commits_detail_holds_the_menu_and_back_pops() {
        let _guard = plx_base::testlock::serial();
        let _policy = crate::registry::captions::PolicyPin::default_setting();
        let store = seeded_store();
        let mut screen = CollectionFolderScreen::new(ENTRY, "col".into(), "folder".into());
        let context = cx(store.view(), None);
        let _ = step(&mut screen, ScreenEvent::Tick(Tick { ms: 0, dt_us: 16_667 }), &context);
        let elem = screen.page.cards.elem_for(plx_plex::plex::ServerId::UNSET, "b0").expect("card key");
        let key = FocusKey { entry: ENTRY, elem };
        let context = cx(store.view(), Some(key));
        let _ = step(&mut screen, ScreenEvent::FocusMoved { from: None, to: key, by: By::Dir }, &context);

        let out = step(&mut screen, ScreenEvent::PressCommit(plx_machine::machine::PressId(1)), &context);
        assert!(out.iter().any(|e| matches!(&e.fx, plx_machine::machine::Fx::App(AppFx::Content(
            ContentReq::Push(ContentArg::Detail { rk, .. }))) if rk == "b0")));

        let out = step(&mut screen, ScreenEvent::PressHold(plx_machine::machine::PressId(1)), &context);
        assert!(out.iter().any(|e| matches!(e.fx, plx_machine::machine::Fx::App(AppFx::Content(ContentReq::ItemMenu)))));

        let back = ScreenEvent::Input(InputEvent {
            at: Tick { ms: 0, dt_us: 16_667 },
            source: plx_machine::machine::Source::Script,
            kind: InputKind::Key { key: Key::Back, sym: 0, wcode: 0, edge: Edge::Down, at_edge: false },
        });
        let out = step(&mut screen, back, &context);
        assert!(out.iter().any(|e| matches!(e.fx, plx_machine::machine::Fx::App(AppFx::Content(ContentReq::Back)))));
    }

    #[test]
    fn rows_show_each_ready_source_as_a_named_shelf_and_keep_a_failed_row_focusable() {
        let _guard = plx_base::testlock::serial();
        let _policy = crate::registry::captions::PolicyPin::default_setting();
        let mut store = seeded_store();
        store.install_for_test("col", "folder", |page| {
            seed_page(page, false);
            page.view_mode = FolderViewMode::Rows;
            page.sources[1].status = FolderSourceStatus::Error;
            page.sources[1].items.clear();
        });
        let mut screen = CollectionFolderScreen::new(ENTRY, "col".into(), "folder".into());
        let context = cx(store.view(), None);
        let _ = step(&mut screen, ScreenEvent::Tick(Tick { ms: 0, dt_us: 16_667 }), &context);
        let all = plx_ui::a11y::listing::<FolderHost, _>(&screen, &cx(store.view(), None));
        let paths: Vec<String> = all.iter().map(|a| a.path.to_string()).collect();
        assert!(paths.iter().any(|p| p == "source.0.card.0"), "{paths:?}");
        assert!(paths.iter().any(|p| p == "source_state.1.retry"), "{paths:?}");
        let mut links = Vec::new();
        Screen::<FolderHost>::links(&screen, &mut links);
        assert!(links.iter().any(|l| l.from == row_group(0) && l.dir == Dir::Down && l.to == row_state_group(1)));
        assert!(links.iter().any(|l| l.from == row_state_group(1) && l.dir == Dir::Up && l.to == row_group(0)));
        let out = step(&mut screen, ScreenEvent::Activate(ROW_RETRY_BASE + 1), &context);
        assert!(matches!(store_cmd(&out), Some(CollectionFoldersCmd::Retry)));
    }

    #[test]
    fn a_grid_at_its_tail_asks_the_store_for_the_next_page() {
        let _guard = plx_base::testlock::serial();
        let _policy = crate::registry::captions::PolicyPin::default_setting();
        let mut store = seeded_store();
        store.install_for_test("col", "folder", |page| seed_page(page, true));
        let mut screen = CollectionFolderScreen::new(ENTRY, "col".into(), "folder".into());
        let elem = {
            let context = cx(store.view(), None);
            let _ = step(&mut screen, ScreenEvent::Tick(Tick { ms: 0, dt_us: 16_667 }), &context);
            screen.page.cards.elem_for(plx_plex::plex::ServerId::UNSET, "a0").expect("card key")
        };
        let key = FocusKey { entry: ENTRY, elem };
        let context = cx(store.view(), Some(key));
        let _ = step(&mut screen, ScreenEvent::FocusMoved { from: None, to: key, by: By::Dir }, &context);
        let out = step(&mut screen, ScreenEvent::Tick(Tick { ms: 16, dt_us: 16_667 }), &context);
        assert!(matches!(store_cmd(&out), Some(CollectionFoldersCmd::LoadMore { source: None })));
    }

    #[test]
    fn a_failed_tab_offers_a_retry_command_and_restores_its_card_keys() {
        let _guard = plx_base::testlock::serial();
        let _policy = crate::registry::captions::PolicyPin::default_setting();
        let mut store = seeded_store();
        store.install_for_test("col", "folder", |page| {
            seed_page(page, false);
            page.selection = FolderSelection::Source(0);
            page.sources[0].status = FolderSourceStatus::Error;
            page.sources[0].items.clear();
        });
        let mut screen = CollectionFolderScreen::new(ENTRY, "col".into(), "folder".into());
        let context = cx(store.view(), None);
        let _ = step(&mut screen, ScreenEvent::Tick(Tick { ms: 0, dt_us: 16_667 }), &context);
        let out = step(&mut screen, ScreenEvent::Activate(RETRY_ELEM), &context);
        assert!(matches!(store_cmd(&out), Some(CollectionFoldersCmd::Retry)));

        let elem = screen.page.cards.elem_for(plx_plex::plex::ServerId::UNSET, "b0").expect("card key");
        let key = FocusKey { entry: ENTRY, elem };
        let context = cx(store.view(), Some(key));
        let memory = Screen::<FolderHost>::memory_at(&screen, Some(key));
        let PageMemory::NuvioFolder(memory) = memory else { panic!("folder memory") };
        assert_eq!(memory.focus_elem, Some(elem));
        assert!(memory.cards.elem_for(plx_plex::plex::ServerId::UNSET, "b0").is_some());
        let mut restored = CollectionFolderScreen::new(ENTRY, "col".into(), "folder".into());
        let _ = step(&mut restored, ScreenEvent::RestoreMemory(PageMemory::NuvioFolder(memory)), &context);
        assert_eq!(restored.page.restore_elem, Some(elem));
        assert!(restored.page.return_pending);
        assert_eq!(restored.page.cards.elem_for(plx_plex::plex::ServerId::UNSET, "b0"), Some(elem));
    }

    #[test]
    fn folder_header_facts_use_hero_precedence_and_keep_the_visible_name_rules() {
        let _guard = plx_base::testlock::serial();
        let _policy = crate::registry::captions::PolicyPin::default_setting();
        let mut store = plx_data::stores::collection_folders::CollectionFolderStore::default();
        store.install_for_test("col", "folder", |page| {
            seed_page(page, false);
            page.folder_title = "Folder".into();
            page.collection_title = "Collection".into();
            page.hide_title = false;
            page.cover_emoji = Some("🎯".into());
            page.cover_image_url = Some("/nuvio/collections/art/c/f/cover?v=1".into());
            page.hero_backdrop_url = Some("/nuvio/collections/art/c/f/hero?v=2".into());
            page.collection_backdrop_url = Some("/nuvio/collections/art/c/-/backdrop?v=3".into());
            page.tile_shape = "LANDSCAPE".into();
        });
        let page = store.view().current().expect("page");
        assert_eq!(visible_title(page), "🎯  Folder");
        assert_eq!(folder_facts(page, true, true).shape, FolderShape::Landscape);
        assert_eq!(folder_facts(page, true, true).art(), "/nuvio/collections/art/c/f/hero?v=2");
        assert_eq!(folder_facts(page, true, false).art(), "/nuvio/collections/art/c/f/cover?v=1",
            "a home card still uses cover-first precedence");
        let landscape = header_art_rect(FolderShape::Landscape, 0.0);
        assert!((landscape.w / landscape.h - 16.0 / 9.0).abs() < 0.01);
        assert!(landscape.y >= 0.0 && landscape.y + landscape.h <= ART_H);
    }

    #[test]
    fn tabs_are_named_and_copying_the_card_crosses_nothing() {
        let _guard = plx_base::testlock::serial();
        let _policy = crate::registry::captions::PolicyPin::default_setting();
        let store = seeded_store();
        let mut screen = CollectionFolderScreen::new(ENTRY, "col".into(), "folder".into());
        let context = cx(store.view(), None);
        let _ = step(&mut screen, ScreenEvent::Tick(Tick { ms: 0, dt_us: 16_667 }), &context);
        let all = plx_ui::a11y::listing::<FolderHost, _>(&screen, &cx(store.view(), None));
        let paths: Vec<String> = all.iter().map(|a| a.path.to_string()).collect();
        assert!(paths.iter().any(|p| p == "items.card.0"), "{paths:?}");
        assert!(paths.iter().any(|p| p == "tabs.0"), "{paths:?}");
        assert!(paths.iter().any(|p| p == "tabs.1"), "{paths:?}");
        assert!(paths.iter().any(|p| p == "tabs.2"), "{paths:?}");
        let card = all.iter().find(|a| a.path.to_string() == "items.card.0").expect("card a11y");
        assert_eq!(card.label.as_deref(), Some("a0"), "a card is named by its item title");
        let tab = all.iter().find(|a| a.path.to_string() == "tabs.1").expect("tab a11y");
        assert_eq!(tab.label.as_deref(), Some("Source A"));
        assert_eq!(tab.subject.as_deref(), Some("Folder"), "the tab names the hidden-title page");
    }
}
