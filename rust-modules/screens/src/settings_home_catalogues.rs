//! **Settings > Home catalogues**: which addon catalogues stand on Home, and in what
//! order. Modelled on Library order's page (`settings_library_order`): OK picks a
//! catalogue up, Up/Down carry it (the table glides the rows), OK puts it down (one
//! write, only when the order changed), Back puts it back and writes nothing, and
//! Reset asks once more before returning every catalogue to the addon order. What
//! Library order has no equivalent for — show/hide — rides the Addons page's switch:
//! Right on a catalogue flips whether it stands on Home (OK is the pick-up key, so
//! the switch cannot be OK's job), and a hidden catalogue keeps its place in the
//! list, dimmed, so showing it again puts it back where it was.
//!
//! The page reads and writes through the registered addon control
//! (`plx_plex::plex::nuvio::home_catalogs` / `set_home_catalogs`), whose cached view
//! the application keeps frame-safe; this screen performs no IO itself, exactly like
//! Settings > Addons. The durable record is the shim's per-profile Home catalogue
//! preferences, applied only to Home's shelf list — Library browsing keeps listing
//! hidden catalogues.
//!
//! One lifecycle, one enum ([`Mode`]), as on Library order's page: nothing held,
//! holding a catalogue, asking whether to reset, and the two sentences that follow a
//! finished action. The sentence beside the table is a pure function of the mode and
//! the focused row ([`PageState::description`]); the rows' move marks are a function
//! of the mode ([`move_of`]). A catalogue's focus key is assigned first-seen and
//! never moves ([`Keys`]), so the lift and the glide follow the catalogue, not its
//! position.

use super::*;
use plx_machine::machine::{Edge, InputEvent, InputKind};
use plx_plex::plex::nuvio::HomeCatalogRow;
use plx_ui::follow_copy::FollowCopy;
use plx_ui::table::RowMove;

// ---------------------------------------------------------------------------------------------
// the rows
// ---------------------------------------------------------------------------------------------

/// A row's identity: a catalogue by its stable key, or Reset.
#[derive(Clone, PartialEq, Eq, Debug)]
enum CatId {
    Cat(String),
    Reset,
}

/// The first focus key of a catalogue row: clear of Reset's.
const CAT_KEY_BASE: u32 = 100;

impl FormId for CatId {
    /// Reset's key; a catalogue's is assigned by [`Keys`] (`item_keyed`), so it moves with no row.
    fn key(&self) -> RowKey {
        match self {
            CatId::Reset => RowKey(1),
            CatId::Cat(_) => RowKey(CAT_KEY_BASE),
        }
    }
    fn a11y(&self) -> Option<&'static str> {
        match self {
            CatId::Reset => Some("reset"),
            // one row per catalogue: the position names each (`row.<i>`)
            CatId::Cat(_) => None,
        }
    }
}

/// **A catalogue's focus key, first seen first served** — Library order's rule: a key
/// must stay the same row's through a reorder (the table glides, and the lift
/// follows, by key), so it comes from the order catalogues were first listed in,
/// never from their position.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Keys(Vec<CatId>);

impl Keys {
    fn note(&mut self, rows: &[HomeCatalogRow]) {
        for row in rows {
            let id = CatId::Cat(row.key.clone());
            if !self.0.contains(&id) {
                self.0.push(id);
            }
        }
    }
    fn key_of(&self, id: &CatId) -> RowKey {
        match id {
            CatId::Reset => id.key(),
            _ => RowKey(CAT_KEY_BASE + self.0.iter().position(|seen| seen == id).unwrap_or(0) as u32),
        }
    }
}

/// The write a shown list sends: its catalogue keys in displayed order, and the keys
/// switched off among them. Pure, so the drop/toggle rule is graded without a seam.
fn order_and_hidden(shown: &[HomeCatalogRow]) -> (Vec<String>, Vec<String>) {
    let order = shown.iter().map(|row| row.key.clone()).collect();
    let hidden = shown.iter().filter(|row| !row.shown).map(|row| row.key.clone()).collect();
    (order, hidden)
}

/// **What the page is doing**: the one lifecycle (no flag beside it).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Mode {
    /// Nothing held: the rows read as pickable, the sentence is the focused row's.
    Idle,
    /// `lifted` is held; `before` is the shown list it was picked up from, which Back
    /// restores and a drop that changed nothing is compared with.
    Moving { lifted: String, before: Vec<HomeCatalogRow> },
    /// OK was pressed on Reset: a second OK resets, any other key (or a move of focus
    /// off it) keeps the order.
    ConfirmReset,
    /// A catalogue was just put down and the write sent: the page says so, until the next key.
    Dropped,
    /// The order was just reset: the page says so, until the next key.
    ResetDone,
}

/// A catalogue row's part in the reorder, from the mode ([`RowMove`] is the table's
/// one language for it).
fn move_of(mode: &Mode, rank: usize, named: usize) -> RowMove {
    let (can_up, can_down) = (rank > 0, rank + 1 < named);
    match mode {
        Mode::Moving { .. } => RowMove::Waiting,
        _ => RowMove::Pickable { can_up, can_down },
    }
}

fn lift_of(mode: &Mode, key: &str, rank: usize, named: usize) -> RowMove {
    match mode {
        Mode::Moving { lifted, .. } if lifted == key => {
            RowMove::Lifted { can_up: rank > 0, can_down: rank + 1 < named }
        }
        other => move_of(other, rank, named),
    }
}

/// The page's rows: every Home catalogue in effective order (hidden ones dimmed,
/// switch off, still movable), then Reset — inert while no preference is recorded
/// and while a catalogue is held, when it is no action at all.
fn catalog_form(
    shown: &[HomeCatalogRow],
    mode: &Mode,
    custom: bool,
    keys: &Keys,
) -> Form<CatId, (), SettingsPage> {
    use plx_os::i18n::msg;
    let mut catalogues = FormSection::new("").visible(!shown.is_empty());
    let named = shown.len();
    for (rank, row) in shown.iter().enumerate() {
        let id = CatId::Cat(row.key.clone());
        let key = keys.key_of(&id);
        // The addon the catalogue came from rides under its title — several addons
        // ship catalogues with the same name, and the shelf heading alone does not
        // always say which is which. Server text, like the title.
        let label = Row::new(&row.title)
            .server_label()
            .toggle(row.shown)
            .dim(!row.shown)
            .moving(lift_of(mode, &row.key, rank, named));
        let label = if row.addon.is_empty() {
            label
        } else {
            label.detail(row.addon.clone()).server_detail()
        };
        catalogues = catalogues.item_keyed(id, key, RowKind::Button, (), label);
    }
    let reset = FormSection::new("")
        .item(CatId::Reset, RowKind::Button, (), Row::new(msg::settings_home_catalogues_reset()))
        .inert(!custom || matches!(mode, Mode::Moving { .. }));
    Form::new().section(catalogues).section(reset)
}

// ---------------------------------------------------------------------------------------------
// the page state
// ---------------------------------------------------------------------------------------------

/// The seam's word, in one place: the rows in effective order and whether a
/// preference is recorded (Reset is offered while one is), under one lock in the
/// control so a worker landing mid-read cannot hand back a mismatched pair.
fn read_seam() -> (Vec<HomeCatalogRow>, bool) {
    plx_plex::plex::nuvio::home_catalog_snapshot()
}

#[derive(Clone)]
struct PageState {
    mode: Mode,
    /// The focused row's identity.
    sel: CatId,
    /// The order the page SHOWS (the held catalogue's moving order while one is held).
    shown: Vec<HomeCatalogRow>,
    /// Whether a preference is recorded: Reset is offered while one is.
    custom: bool,
    /// Every catalogue's focus key ([`Keys`]).
    keys: Keys,
}

impl PageState {
    fn position(&self, key: &str) -> Option<usize> {
        self.shown.iter().position(|row| row.key == key)
    }

    /// Move the held catalogue one place (`-1` up, `1` down); at either end nothing
    /// moves.
    fn carry(&mut self, delta: isize) {
        let Mode::Moving { lifted, .. } = &self.mode else { return };
        let lifted = lifted.clone();
        let Some(rank) = self.position(&lifted) else { return };
        let Some(to) = rank.checked_add_signed(delta).filter(|to| *to < self.shown.len()) else { return };
        self.shown.swap(rank, to);
    }

    /// **The sentence beside the table**: a pure function of the mode and the focused
    /// row, as on Library order's page.
    fn description(&self) -> String {
        use plx_os::i18n::msg;
        match &self.mode {
            Mode::ConfirmReset => msg::settings_home_catalogues_state_confirm().to_string(),
            Mode::Moving { .. } => msg::settings_home_catalogues_state_moving().to_string(),
            Mode::ResetDone => msg::settings_home_catalogues_state_reset_done().to_string(),
            // A hidden catalogue was put down too — it has no place on Home to
            // stand in, so its sentence is the idle one, not the dropped one's.
            Mode::Dropped => {
                let hidden = matches!(&self.sel, CatId::Cat(key)
                    if self.shown.iter().any(|row| &row.key == key && !row.shown));
                if hidden {
                    msg::settings_home_catalogues_state_idle().to_string()
                } else {
                    msg::settings_home_catalogues_state_dropped().to_string()
                }
            }
            Mode::Idle => match &self.sel {
                CatId::Reset if self.shown.is_empty() => msg::settings_home_catalogues_empty().to_string(),
                CatId::Reset => msg::settings_home_catalogues_state_reset().to_string(),
                CatId::Cat(_) => msg::settings_home_catalogues_state_idle().to_string(),
            },
        }
    }
}

fn write_id(w: &mut Canon, id: &CatId) {
    match id {
        CatId::Cat(key) => { w.u8(0); w.str(key); }
        CatId::Reset => { w.u8(1); }
    }
}

fn write_rows(w: &mut Canon, rows: &[HomeCatalogRow]) {
    w.seq(rows.len());
    for row in rows {
        w.str(&row.key).bool(row.shown);
    }
}

impl LogicalState for PageState {
    fn write(&self, w: &mut Canon) {
        write_id(w, &self.sel);
        match &self.mode {
            Mode::Idle => { w.u8(0); }
            Mode::Moving { lifted, before } => {
                w.u8(1);
                w.str(lifted);
                write_rows(w, before);
            }
            Mode::ConfirmReset => { w.u8(2); }
            Mode::Dropped => { w.u8(3); }
            Mode::ResetDone => { w.u8(4); }
        }
        write_rows(w, &self.shown);
        w.bool(self.custom);
        w.seq(self.keys.0.len());
        for id in &self.keys.0 {
            write_id(w, id);
        }
    }
    fn probe(&self, out: &mut String) {
        let order: Vec<String> = self.shown.iter().map(|row| row.key.clone()).collect();
        out.push_str(&format!(
            "home_catalogues sel={:?} mode={} order={order:?} custom={}",
            self.sel,
            match &self.mode {
                Mode::Idle => "idle".to_string(),
                Mode::Moving { lifted, .. } => format!("moving({lifted})"),
                Mode::ConfirmReset => "confirm-reset".to_string(),
                Mode::Dropped => "dropped".to_string(),
                Mode::ResetDone => "reset-done".to_string(),
            },
            self.custom,
        ));
    }
}

// ---------------------------------------------------------------------------------------------
// the page
// ---------------------------------------------------------------------------------------------

pub(super) struct HomeCataloguesPage {
    entry: EntryId,
    form: FormTable<CatId, (), SettingsPage>,
    state: PageState,
    /// The sentence beside the table, which fades to the mode's and the focused row's.
    follow: FollowCopy,
}

impl HomeCataloguesPage {
    pub(super) fn new(entry: EntryId) -> Self {
        let (shown, custom) = read_seam();
        let mut keys = Keys::default();
        keys.note(&shown);
        let initial = shown.first().map_or(CatId::Reset, |row| CatId::Cat(row.key.clone()));
        let mut page = Self {
            entry,
            form: FormTable::page(super::super::registry::BAND),
            state: PageState { mode: Mode::Idle, sel: initial.clone(), shown, custom, keys },
            follow: FollowCopy::new(""),
        };
        let form = catalog_form(&page.state.shown, &page.state.mode, page.state.custom, &page.state.keys);
        page.form.open(form, Some(&initial));
        page.form.table.list_focused = true;
        page.follow = FollowCopy::new(&page.state.description());
        page
    }

    /// The focus key of the focused row.
    fn sel_key(&self) -> RowKey {
        self.state.keys.key_of(&self.state.sel)
    }

    /// Re-derive the rows from the mode and the shown order, keeping the cursor on
    /// its row by identity (the held catalogue's while it is held), and the sentence
    /// with them.
    fn rebuild(&mut self) {
        let keep = match &self.state.mode {
            Mode::Moving { lifted, .. } => Some(CatId::Cat(lifted.clone())),
            _ => self.form.selected_id().cloned(),
        };
        self.state.keys.note(&self.state.shown);
        let form = catalog_form(&self.state.shown, &self.state.mode, self.state.custom, &self.state.keys);
        // whether the list or the band holds focus is the engine's to say (a pointer
        // over the band moved it off the list): a rebuild keeps it as it was
        let list_focused = self.form.table.list_focused;
        self.form.set_sliding(form, keep.as_ref());
        self.form.table.list_focused = list_focused;
        if let Some(id) = self.form.selected_id() {
            self.state.sel = id.clone();
        }
        self.follow.follow(&self.state.description());
    }

    fn view(&self) -> TableScreen<'_> {
        use plx_os::i18n::msg;
        TableScreen::new(
            Header::new(
                RouteLayout::screen(),
                Some(msg::settings_title()),
                msg::settings_home_catalogues_title(),
                msg::settings_home_catalogues_detail(),
            )
            .with_follow(&self.follow),
            &self.form.table,
            GroupId(0),
            self.entry,
        )
        .keyed(&self.form)
        .uncommitted(matches!(self.state.mode, Mode::Moving { .. }))
    }

    fn set_mode(&mut self, mode: Mode) {
        self.state.mode = mode;
        self.rebuild();
    }

    /// Take the seam's word back in after a write: the control's cached view flipped
    /// optimistically on the write, so this reads the press back at once.
    fn refresh_read(&mut self) {
        let (shown, custom) = read_seam();
        self.state.shown = shown;
        self.state.custom = custom;
    }

    /// One write of the shown order and hidden set.
    fn write_now(&mut self) {
        let (order, hidden) = order_and_hidden(&self.state.shown);
        plx_plex::plex::nuvio::set_home_catalogs(order, hidden);
        self.refresh_read();
    }

    /// OK (or a click) on a row, by what the page is doing.
    fn activate(&mut self, key: u32, fx: &mut Effects<'_, InnerHost>) {
        // an inert Reset (nothing recorded, or a catalogue held) answers nothing
        if form_activate(&self.form, key, fx).is_none() {
            return;
        }
        let Some(id) = self.form.index_of_key(RowKey(key)).and_then(|i| self.form.id_at(i)).cloned() else {
            return;
        };
        match (&self.state.mode, id) {
            (Mode::Moving { .. }, _) => self.drop_held(),
            (Mode::ConfirmReset, CatId::Reset) => self.reset(),
            (Mode::ConfirmReset, _) => self.set_mode(Mode::Idle),
            (_, CatId::Cat(lifted)) => {
                let before = self.state.shown.clone();
                self.set_mode(Mode::Moving { lifted, before });
            }
            (_, CatId::Reset) => self.set_mode(Mode::ConfirmReset),
        }
    }

    /// Put the held catalogue down: one write, and only when the order changed.
    fn drop_held(&mut self) {
        let Mode::Moving { before, .. } = std::mem::replace(&mut self.state.mode, Mode::Idle) else {
            return;
        };
        let unchanged = before.iter().map(|r| &r.key).eq(self.state.shown.iter().map(|r| &r.key));
        if unchanged {
            self.state.shown = before;
            self.rebuild();
        } else {
            self.write_now();
            self.set_mode(Mode::Dropped);
        }
    }

    /// Put the held catalogue back where it was picked up from and write nothing.
    fn restore_held(&mut self) {
        let Mode::Moving { before, .. } = std::mem::replace(&mut self.state.mode, Mode::Idle) else {
            return;
        };
        self.state.shown = before;
        self.rebuild();
    }

    /// Reset: one empty write, which stores the default record (addon order, all
    /// shown). The done sentence is only claimed when the control took the write;
    /// a refused write re-reads the held view and stays idle, saying nothing it
    /// cannot stand behind.
    fn reset(&mut self) {
        let taken = plx_plex::plex::nuvio::set_home_catalogs(Vec::new(), Vec::new());
        self.refresh_read();
        self.set_mode(if taken { Mode::ResetDone } else { Mode::Idle });
    }

    /// Right on a catalogue (nothing held): flip whether it stands on Home, write it.
    fn toggle_focused(&mut self) {
        let key = match &self.state.sel {
            CatId::Cat(key) => key.clone(),
            CatId::Reset => return,
        };
        let Some(row) = self.state.shown.iter_mut().find(|row| row.key == key) else {
            return;
        };
        row.shown = !row.shown;
        self.write_now();
        self.rebuild();
    }

    /// **The page's own answer to a key**, before the focus engine sees it:
    /// `Handled::Yes` keeps the engine (and the surface's Back) from acting on it.
    /// Library order's routing, plus Right's toggle while nothing is held.
    fn on_key(&mut self, key: Key, edge: Edge) -> Handled {
        match &self.state.mode {
            Mode::Moving { .. } => match key {
                Key::Up => { self.state.carry(-1); self.rebuild(); Handled::Yes }
                Key::Down => { self.state.carry(1); self.rebuild(); Handled::Yes }
                Key::Left | Key::Right => Handled::Yes,
                Key::Back if edge == Edge::Down => { self.restore_held(); Handled::Yes }
                Key::Back => Handled::Yes,
                _ => Handled::No,
            },
            // OK goes on to the press that activates Reset (the second OK); anything
            // else keeps the order — Right here withdraws the question, it does not toggle.
            Mode::ConfirmReset if key == Key::Ok => Handled::No,
            Mode::ConfirmReset => {
                self.set_mode(Mode::Idle);
                if matches!(key, Key::Up | Key::Down | Key::Left | Key::Right | Key::Back) { Handled::Yes } else { Handled::No }
            }
            // The sentence about what just happened lasts until the next key; a
            // Right on that same press still toggles (the mode clears first, then
            // the toggle applies — only the Down edge, see Idle below).
            Mode::Dropped | Mode::ResetDone => {
                self.set_mode(Mode::Idle);
                if key == Key::Right && edge == Edge::Down {
                    self.toggle_focused();
                    Handled::Yes
                } else {
                    Handled::No
                }
            }
            // Only the Down edge toggles: the step admits auto-repeat, and a held
            // Right must flip once, not once per repeat (the Addons page's guard).
            Mode::Idle if key == Key::Right && edge == Edge::Down => {
                self.toggle_focused();
                Handled::Yes
            }
            Mode::Idle => Handled::No,
        }
    }

    /// **Focus moved** (a key through the engine, or a pointer over a row): focus
    /// leaving the held catalogue (a pointer over the band) puts it back, as Back
    /// does, and focus leaving Reset withdraws the question.
    fn focus_moved(&mut self, elem: u32) {
        form_focus(&mut self.form, elem);
        if let Some(id) = self.form.selected_id() {
            self.state.sel = id.clone();
        }
        let away = match &self.state.mode {
            // a row of the table that waits is no place focus lands (the form
            // ignored it); only focus OFF the table's rows (the band) leaves the
            // held catalogue
            Mode::Moving { .. } => self.form.index_of_key(RowKey(elem)).is_none(),
            Mode::ConfirmReset => RowKey(elem) != CatId::Reset.key(),
            _ => false,
        };
        if away && matches!(self.state.mode, Mode::Moving { .. }) {
            self.restore_held();
        } else if away {
            self.set_mode(Mode::Idle);
        } else {
            self.follow.follow(&self.state.description());
        }
    }
}

impl Machine<InnerHost> for HomeCataloguesPage {
    type Ev = ScreenEvent<InnerHost>;
    fn step(&mut self, ev: &Self::Ev, _cx: &Cx<'_, InnerHost>, fx: &mut Effects<'_, InnerHost>) -> Handled {
        match ev {
            ScreenEvent::Mount => {
                fx.push(Fx::Deliver(
                    MachineId::Instance(InstanceId(0)),
                    Delivery::Screen(ScreenEvent::Enter(Enter::Fresh {
                        focus: FocusTarget::Elem(FocusKey { entry: self.entry, elem: self.sel_key().0 }),
                    })),
                ));
                Handled::Yes
            }
            ScreenEvent::Tick(t) => {
                // Adopt the control's word when it moves under the page (a worker's
                // authoritative re-lay-out, a background addon-set replacement):
                // never while a catalogue is held or the reset question is up —
                // those own the rows on screen, as on Library order's page.
                if !matches!(self.state.mode, Mode::Moving { .. } | Mode::ConfirmReset) {
                    let (rows, custom) = read_seam();
                    if rows != self.state.shown || custom != self.state.custom {
                        self.state.shown = rows;
                        self.state.custom = custom;
                        self.rebuild();
                        fx.invalidate(Provenance::Input);
                    }
                }
                self.form.table.update(t.dt(), RouteLayout::screen().sectioned_table().h);
                self.follow.update(t.dt());
                Handled::Yes
            }
            ScreenEvent::FocusMoved { to, .. } => {
                self.focus_moved(to.elem);
                Handled::Yes
            }
            ScreenEvent::Activate(key) => {
                self.activate(*key, fx);
                fx.invalidate(Provenance::Input);
                Handled::Yes
            }
            ScreenEvent::Input(InputEvent { kind: InputKind::Key { key, edge, .. }, .. }) if *edge != Edge::Up => {
                let handled = self.on_key(*key, *edge);
                fx.invalidate(Provenance::Input);
                handled
            }
            _ => Handled::No,
        }
    }
}

plx_ui::focusable_via_view!(HomeCataloguesPage, InnerHost, view);

impl Screen<InnerHost> for HomeCataloguesPage {
    fn name(&self) -> &'static str {
        crate::registry::word::HOME_CATALOGUES
    }
    fn state(&self) -> &dyn LogicalState {
        &self.state
    }
    fn crumb(&self, _cx: &Cx<'_, InnerHost>) -> Option<Cow<'_, str>> {
        Some(Cow::Borrowed(plx_os::i18n::msg::settings_title()))
    }
    fn prepare(&mut self, _b: &mut Budget, _cx: &Cx<'_, InnerHost>) {}
    fn draw(&mut self, f: &mut DrawFrame<'_, '_, InnerHost>) {
        plx_ui::screen::Part::<InnerHost>::draw(&mut self.view(), f, Rect::FULL);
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
}

/// The `(focus key, destination)` of every `Nav` row the page lists (the structural
/// navigation test's expectation, built by the page's own form builder): none.
#[cfg(test)]
pub(super) fn nav_items_for_test() -> Vec<(u32, SettingsPage)> {
    let rows = [
        HomeCatalogRow { key: "a/movie/top".into(), title: "Top Movies".into(), addon: "Example".into(), shown: true },
        HomeCatalogRow { key: "a/series/top".into(), title: "Top Series".into(), addon: "Example".into(), shown: false },
    ];
    let mut keys = Keys::default();
    keys.note(&rows);
    let mut form: FormTable<CatId, (), SettingsPage> = FormTable::page(super::super::registry::BAND);
    form.set(catalog_form(&rows, &Mode::Idle, true, &keys), None);
    (0..form.table.n_rows() as usize)
        .filter_map(|i| match form.binding_at(i)?.kind.clone() {
            RowKind::Nav(dest) => Some((form.key_at(i)?.0, dest)),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use plx_os::i18n::{language_on_this_thread_for_test, SHIPPED};

    fn row(key: &str, shown: bool) -> HomeCatalogRow {
        HomeCatalogRow { key: key.into(), title: key.into(), addon: "Example Addon".into(), shown }
    }

    /// The real builder over a representative catalogue list fits in every shipped
    /// language (the catalogue titles are server text, exempt; the Reset row and
    /// section furniture are the app's own).
    #[test]
    fn catalog_form_fits_in_every_language() {
        let rows = vec![
            row("com.example.movie/top", true),
            row("com.example.series/top", true),
            row("com.other.movie/discover", false),
        ];
        let mut keys = Keys::default();
        keys.note(&rows);
        let mut form: FormTable<CatId, (), SettingsPage> = FormTable::page(crate::registry::BAND);
        form.set(catalog_form(&rows, &Mode::Idle, true, &keys), None);
        let mut failures = Vec::new();
        for language in SHIPPED {
            let _guard = language_on_this_thread_for_test(language);
            failures.extend(form.table.app_fit_failures(RouteLayout::screen().sectioned_table().w, language.tag()));
        }
        plx_ui::table::assert_no_fit_failures(&failures);
    }

    #[test]
    fn a_write_names_the_shown_order_and_the_switched_off() {
        let rows = vec![row("b", true), row("a", false), row("c", true)];
        let (order, hidden) = order_and_hidden(&rows);
        assert_eq!(order, vec!["b".to_string(), "a".into(), "c".into()]);
        assert_eq!(hidden, vec!["a".to_string()]);
    }

    #[test]
    fn carrying_swaps_the_held_catalogue_and_stops_at_the_ends() {
        let mut state = PageState {
            mode: Mode::Moving { lifted: "b".into(), before: Vec::new() },
            sel: CatId::Cat("b".into()),
            shown: vec![row("a", true), row("b", true), row("c", false)],
            custom: true,
            keys: Keys::default(),
        };
        state.carry(-1);
        assert_eq!(state.shown.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(), vec!["b", "a", "c"]);
        state.carry(-1);
        assert_eq!(state.shown[0].key, "b", "at the top nothing moves");
        state.carry(1);
        state.carry(1);
        state.carry(1);
        assert_eq!(state.shown.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(), vec!["a", "c", "b"]);
        assert!(!state.shown[1].shown, "a hidden catalogue carries its switch with it");
    }

    #[test]
    fn the_sentence_is_the_modes() {
        use plx_os::i18n::msg;
        let base = PageState {
            mode: Mode::Idle,
            sel: CatId::Cat("a".into()),
            shown: vec![row("a", true)],
            custom: true,
            keys: Keys::default(),
        };
        assert_eq!(base.description(), msg::settings_home_catalogues_state_idle());
        let moving = PageState { mode: Mode::Moving { lifted: "a".into(), before: Vec::new() }, ..base.clone() };
        assert_eq!(moving.description(), msg::settings_home_catalogues_state_moving());
        let confirm = PageState { mode: Mode::ConfirmReset, ..base.clone() };
        assert_eq!(confirm.description(), msg::settings_home_catalogues_state_confirm());
        let reset = PageState { mode: Mode::ResetDone, ..base.clone() };
        assert_eq!(reset.description(), msg::settings_home_catalogues_state_reset_done());
        let dropped = PageState { mode: Mode::Dropped, ..base.clone() };
        assert_eq!(dropped.description(), msg::settings_home_catalogues_state_dropped());
        // A hidden catalogue put down has no place on Home to stand in: idle words.
        let dropped_hidden = PageState {
            mode: Mode::Dropped,
            sel: CatId::Cat("b".into()),
            shown: vec![row("a", true), row("b", false)],
            ..base.clone()
        };
        assert_eq!(dropped_hidden.description(), msg::settings_home_catalogues_state_idle());
        let on_reset = PageState { sel: CatId::Reset, ..base.clone() };
        assert_eq!(on_reset.description(), msg::settings_home_catalogues_state_reset());
        let empty = PageState { sel: CatId::Reset, shown: Vec::new(), custom: false, ..base };
        assert_eq!(empty.description(), msg::settings_home_catalogues_empty());
    }
}

#[cfg(test)]
mod state_machine_tests {
    use super::*;

    fn row(key: &str, shown: bool) -> HomeCatalogRow {
        HomeCatalogRow { key: key.into(), title: key.into(), addon: "Example".into(), shown }
    }

    fn page(shown: Vec<HomeCatalogRow>, mode: Mode, sel: CatId) -> HomeCataloguesPage {
        let mut keys = Keys::default();
        keys.note(&shown);
        let mut form: FormTable<CatId, (), SettingsPage> = FormTable::page(crate::registry::BAND);
        form.open(catalog_form(&shown, &mode, true, &keys), Some(&sel));
        HomeCataloguesPage {
            entry: EntryId(0),
            form,
            state: PageState { mode, sel, shown, custom: true, keys },
            follow: FollowCopy::new(""),
        }
    }

    #[test]
    fn moving_keys_carry_and_back_restores_without_writing() {
        let rows = vec![row("a", true), row("b", true), row("c", true)];
        let before = rows.clone();
        let mut p = page(
            rows,
            Mode::Moving { lifted: "b".into(), before: before.clone() },
            CatId::Cat("b".into()),
        );
        assert_eq!(p.on_key(Key::Up, Edge::Down), Handled::Yes);
        assert_eq!(p.state.shown.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(), vec!["b", "a", "c"]);
        assert_eq!(p.on_key(Key::Left, Edge::Down), Handled::Yes, "left is swallowed, no move");
        assert_eq!(p.state.shown.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(), vec!["b", "a", "c"]);
        assert_eq!(p.on_key(Key::Back, Edge::Up), Handled::Yes, "back up is swallowed");
        assert!(matches!(p.state.mode, Mode::Moving { .. }));
        assert_eq!(p.on_key(Key::Back, Edge::Down), Handled::Yes);
        assert_eq!(p.state.shown.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(), vec!["a", "b", "c"]);
        assert!(matches!(p.state.mode, Mode::Idle), "back restores and returns to idle");
    }

    #[test]
    fn confirm_reset_ok_goes_on_and_any_other_key_withdraws() {
        let rows = vec![row("a", true), row("b", true)];
        let mut p = page(rows, Mode::ConfirmReset, CatId::Reset);
        assert_eq!(p.on_key(Key::Ok, Edge::Down), Handled::No, "OK reaches the Reset activation");
        assert!(matches!(p.state.mode, Mode::ConfirmReset));
        assert_eq!(p.on_key(Key::Right, Edge::Down), Handled::Yes);
        assert!(matches!(p.state.mode, Mode::Idle), "right withdraws the question");
    }

    #[test]
    fn a_done_sentence_clears_on_the_next_key() {
        let rows = vec![row("a", true)];
        for mode in [Mode::Dropped, Mode::ResetDone] {
            let mut p = page(rows.clone(), mode, CatId::Cat("a".into()));
            assert_eq!(p.on_key(Key::Left, Edge::Down), Handled::No);
            assert!(matches!(p.state.mode, Mode::Idle));
        }
    }

    #[test]
    fn drop_held_writes_nothing_when_the_order_did_not_change() {
        let rows = vec![row("a", true), row("b", false)];
        let mut p = page(
            rows.clone(),
            Mode::Moving { lifted: "b".into(), before: rows.clone() },
            CatId::Cat("b".into()),
        );
        p.drop_held();
        assert!(matches!(p.state.mode, Mode::Idle));
        assert_eq!(p.state.shown.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
        assert!(!p.state.shown[1].shown);
    }

    #[test]
    fn a_refused_reset_stays_idle_instead_of_claiming_done() {
        let rows = vec![row("a", true), row("b", true)];
        let mut p = page(rows, Mode::ConfirmReset, CatId::Reset);
        p.reset();
        assert!(matches!(p.state.mode, Mode::Idle), "only a taken write earns the done sentence");
    }
}
