//! Settings > Profiles — manage the Nuvio account's profile slots 1–6.
//!
//! Ported from the `settings_addons.rs` pattern: a `FormTable` page over the shared family
//! plumbing, with the pure builder separated from the registered control so a fit test can drive
//! the real form without touching the shim. Every account write sends the COMPLETE roster: the
//! public API fully replaces slots 1..6 and deletes anything omitted.
//!
//! The account's `pin_enabled` is read-only and advisory. A tile is locked on this TV only when
//! a local verifier exists, created here and checked by the shim before a profile switch.
//!
//! Until a roster has actually loaded the page is a read-out, not a form: every write here is a
//! full-roster replacement, so acting on an empty snapshot could delete slots the account still
//! holds. The seated profile is marked "In use" (distinct from the edit target, which defaults
//! to it), and a write the control refused is reported on the page instead of silently
//! reverting. Delete goes through the shared decision alert, like Privacy's.

use std::borrow::Cow;
use std::cell::Cell;

use plx_machine::machine::{
    Canon, Cx, Delivery, Edge, Effects, EntryId, FocusKey, Fx, GroupId, Handled, InputKind,
    InputOwner, InstanceId, Key, LogicalState, Machine, MachineId, NavOp, ScreenEvent, TextEdit,
};
use plx_machine::present::Provenance;
use plx_plex::plex::nuvio_profiles as control;
use plx_ui::a11y::{A11y, A11yPath};
use plx_ui::decision_alert::{AlertAnswers, Choice as AlertChoice, DecisionAlert};
use plx_ui::follow_copy::PictureSlot;
use plx_ui::form::{Form, FormId, FormSection, FormTable, RowKey, RowKeys, RowKind};
use plx_ui::frame::Budget;
use plx_ui::route_screen::RouteLayout;
use plx_ui::screen::{
    At, AxisMask, Dir, DrawFrame, EdgeRule, ElemKind, Enter, FocusSource, FocusTarget, Focusable,
    GroupKind, GroupSpec, HitSource, Placed, RenderStrategy, Screen, Seat, Step, Stop,
};
use plx_ui::table::Row;
use plx_ui::table_screen::{Header, TableScreen};
use plx_ui::text_buffer::TextBuffer;
use plx_ui::widgets::{Art, Spinner};
use plx_ui::{theme, Env, Painter, Rect, View};

use super::super::family::{form_activate, form_focus, InnerHost, SettingsPage, ALERT_GROUP};
use super::super::registry::{alert_index, AppFx, ALERT};

#[derive(Clone, PartialEq, Eq, Debug)]
enum ProfId {
    Slot(u32),
    Add,
    Rename,
    Avatar,
    Primary,
    PinSet,
    PinClear,
    ForgotPin,
    Delete,
    Retry,
}

impl FormId for ProfId {
    fn key(&self) -> RowKey {
        RowKey(match self {
            ProfId::Slot(i) => *i,
            ProfId::Add => 100,
            ProfId::Rename => 101,
            ProfId::Avatar => 102,
            ProfId::Primary => 103,
            ProfId::PinSet => 104,
            ProfId::PinClear => 105,
            ProfId::ForgotPin => 107,
            ProfId::Delete => 106,
            ProfId::Retry => 108,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum ProfAction {
    Select(u32),
    Add,
    Rename,
    /// The Avatar row is a `Nav` row into the picker page; this action value is never
    /// dispatched (the family stack pushes the page instead).
    Avatar,
    Primary,
    PinSet,
    PinClear,
    ForgotPin,
    Delete,
    Retry,
}

/// What a failed write is called on the page. A wrong current PIN says so; every other refusal
/// (a rejected roster, an unreachable backend) gets the plain "couldn't be saved".
fn error_text(kind: control::WriteKind) -> String {
    match kind {
        control::WriteKind::Pin => plx_os::i18n::msg::nuvio_profiles_pin_wrong().to_string(),
        control::WriteKind::PinMismatch => plx_os::i18n::msg::nuvio_profiles_pin_mismatch().to_string(),
        _ => plx_os::i18n::msg::nuvio_profiles_write_failed().to_string(),
    }
}

/// The real form from supplied values, so the text-fit suite drives the same builder the page
/// draws. A profile's own name and avatar name are user text; every other label is app-owned.
/// `ready` is false while no roster has loaded — the page then offers only the read-out and a
/// retry, because every write from here replaces the whole roster.
fn profiles_form(
    profiles: &[control::ProfileView],
    target: u32,
    seated: Option<u32>,
    ready: bool,
    error: Option<control::WriteKind>,
    draft: &str,
    editing_name: bool,
    pin_draft: &str,
    avatar_label: &str,
) -> Form<ProfId, ProfAction, SettingsPage> {
    let mut form = Form::new();
    if let Some(kind) = error {
        form = form.section(FormSection::new("").note(error_text(kind)));
    }
    if !ready {
        // placeholder-exempt: the loading read-out is a form note row, not a painted
        // placeholder — the row itself states the roster has not arrived, with a Retry.
        let list = FormSection::new(plx_os::i18n::msg::nuvio_profiles_section_profiles())
            .note(plx_os::i18n::msg::nuvio_profiles_loading())
            .item(ProfId::Retry, RowKind::Button, ProfAction::Retry,
                Row::new(plx_os::i18n::msg::nuvio_profiles_retry()));
        return form.section(list);
    }
    // Rows that raise the television keyboard come FIRST. The LG keyboard paints over the lower
    // half of the screen, so a PIN or name field left at the bottom is hidden the moment it is
    // actually needed — the field appeared to do nothing while the digits went somewhere unseen.
    let locked = profiles.iter().find(|p| p.profile_index == target).is_some_and(|p| p.tv_locked);
    let no_pin = plx_os::i18n::msg::nuvio_profiles_no_pin().to_string();
    let mut keys = FormSection::new(plx_os::i18n::msg::nuvio_profiles_section_edit());
    keys = keys.item(ProfId::Rename, RowKind::Button, ProfAction::Rename,
        Row::new(plx_os::i18n::msg::nuvio_profiles_rename()).value(if editing_name { draft } else { "" }));
    keys = keys.item(ProfId::PinSet, RowKind::Button, ProfAction::PinSet,
        Row::new(plx_os::i18n::msg::nuvio_profiles_pin_set()).value(pin_draft));
    keys = keys.item(ProfId::PinClear, RowKind::Button, ProfAction::PinClear,
        Row::new(plx_os::i18n::msg::nuvio_profiles_pin_clear())
            .value(if locked { "" } else { &no_pin }))
        .disabled(!locked);

    let mut list = FormSection::new(plx_os::i18n::msg::nuvio_profiles_section_profiles());
    for p in profiles {
        // The seated profile is marked "In use" — a fact about the TV, distinct from the edit
        // target below (which the keyboard rows act on). It used to be a `•` on the target,
        // which everybody read as "current" while meaning "being edited".
        let mut suffix = String::new();
        if seated == Some(p.profile_index) {
            suffix.push_str(plx_os::i18n::msg::nuvio_profiles_in_use());
        }
        if p.tv_locked {
            if !suffix.is_empty() { suffix.push_str(" · "); }
            suffix.push_str("PIN");
        }
        list = list.item(
            ProfId::Slot(p.profile_index),
            RowKind::Button,
            ProfAction::Select(p.profile_index),
            Row::new(&p.name).server_label().value(suffix),
        );
    }
    let mut actions = FormSection::new(plx_os::i18n::msg::nuvio_profiles_section_manage());
    actions = actions.item(ProfId::Add, RowKind::Button, ProfAction::Add,
        Row::new(plx_os::i18n::msg::nuvio_profiles_add())).disabled(profiles.len() >= 6);
    actions = actions.item(ProfId::Avatar, RowKind::Nav(SettingsPage::NuvioAvatarPicker(target)),
        ProfAction::Avatar,
        Row::new(plx_os::i18n::msg::nuvio_profiles_avatar()).server_value().value(avatar_label));
    actions = actions.item(ProfId::Primary, RowKind::Toggle, ProfAction::Primary,
        Row::new(plx_os::i18n::msg::nuvio_profiles_primary())
            .detail(plx_os::i18n::msg::nuvio_profiles_primary_detail())
            .toggle(profiles.iter().find(|p| p.profile_index == target).is_some_and(|p| p.uses_primary_addons)));
    actions = actions.item(ProfId::ForgotPin, RowKind::Button, ProfAction::ForgotPin,
        Row::new(plx_os::i18n::msg::nuvio_profiles_forgot_pin())
            .value(if locked { "" } else { &no_pin }))
        .disabled(!locked);
    // Slot 1 is the account's main profile (the API refuses to delete it), and the seated
    // profile is in use on this TV right now (the device would go on answering as a deleted
    // uuid). Both are the row's own DISABLED state with the reason as its read-out — per-row,
    // not the whole section's, so the other manage rows stay live for slot 1.
    let delete_blocked = target == 1 || seated == Some(target);
    let delete_value = if seated == Some(target) && target != 1 {
        plx_os::i18n::msg::nuvio_profiles_delete_seated().to_string()
    } else {
        String::new()
    };
    actions = actions.item(ProfId::Delete, RowKind::Button, ProfAction::Delete,
        Row::new(plx_os::i18n::msg::settings_delete())
            .value(delete_value)
            .destructive(true))
        .disabled(delete_blocked);
    form.section(keys).section(list).section(actions)
}

/// The slot a stored profile uuid names, or `None` for any other identity.
fn slot_of_uuid(uuid: &str) -> Option<u32> {
    uuid.strip_prefix("nuvio-profile-")?.parse().ok().filter(|n| (1..=6).contains(n))
}

/// The edit target a fresh page seats: the profile actually in use on this TV when it is in
/// the roster, else the first row, else slot 1's number for the empty page.
fn default_target(profiles: &[control::ProfileView], seated: Option<u32>) -> u32 {
    seated
        .filter(|s| profiles.iter().any(|p| p.profile_index == *s))
        .or_else(|| profiles.first().map(|p| p.profile_index))
        .unwrap_or(1)
}

/// The slot seated on this TV, read from the profile snapshot the host hands the page at
/// mount (`ScreenInputs.profile` — captured at the app boundary, never a registry read from
/// the machine). `None` while nobody is seated (the boot picker, a dev token). A profile
/// switch cannot happen under this page: the picker is a different surface, and Settings
/// closes before it opens, so the mount capture stays true for the page's life.
fn seated_of(inputs: &crate::registry::ScreenInputs) -> Option<u32> {
    inputs.profile.user.as_ref().and_then(|u| slot_of_uuid(&u.uuid))
}

struct ProfilesState {
    sel: RowKey,
    profiles: Vec<control::ProfileView>,
    avatars: Vec<control::AvatarView>,
    target: u32,
    name: TextBuffer,
    editing_name: bool,
    /// True while the television keyboard is up for this page; text edits arrive only then.
    editing: bool,
    pin: String,
    /// 0 idle, 1 proving the current PIN, 2 new PIN, 3 confirming the new PIN.
    pin_step: u8,
    pin_first: Option<String>,
    current_pin: String,
    clearing: bool,
    /// The delete confirmation alert is up (the alert itself is the page's `DecisionAlert`).
    alert: bool,
    /// The last write the control refused (or a PIN mismatch decided locally), shown as the
    /// page's first row until the next write is attempted.
    error: Option<control::WriteKind>,
    /// The row whose write is still in flight on a worker. Drawn as a small inline spinner so a
    /// press is acknowledged before the refreshed snapshot lands; cleared on the next generation.
    pending: Option<ProfId>,
}

impl LogicalState for ProfilesState {
    fn write(&self, w: &mut Canon) {
        w.u32(self.sel.0);
        w.u32(self.target);
        w.u32(self.profiles.len() as u32);
        w.bool(self.editing_name);
        w.bool(self.editing);
        w.str(self.name.text());
        // A PIN is a secret: the recorded logical state holds only how many digits are typed.
        w.u32(self.pin.len() as u32);
        w.bool(self.alert);
        w.u8(match self.error {
            None => 0,
            Some(control::WriteKind::Save) => 1,
            Some(control::WriteKind::Delete) => 2,
            Some(control::WriteKind::Pin) => 3,
            Some(control::WriteKind::ForgotPin) => 4,
            Some(control::WriteKind::PinMismatch) => 5,
        });
    }
    fn probe(&self, out: &mut String) {
        out.push_str(&format!("profiles sel={} target={} n={} edit={} alert={}",
            self.sel.0, self.target, self.profiles.len(), self.editing_name, self.alert));
    }
}

/// The delete alert's two answers as an accessibility id names them: `alert.cancel`,
/// `alert.delete` (the same ids Privacy's delete alert answers to).
const DELETE_ANSWERS: AlertAnswers = AlertAnswers::new(ALERT_GROUP, ALERT, ALERT + 1, "cancel", "delete");

pub struct ProfilesPage {
    entry: EntryId,
    form: FormTable<ProfId, ProfAction, SettingsPage>,
    state: ProfilesState,
    /// The slot in use on this TV, captured at mount (see [`seated_of`]).
    seated: Option<u32>,
    /// The snapshot generation this form was last built from; a worker refresh shows up as a
    /// change on the next tick, with no IO in `step`.
    last_gen: u64,
    /// The last write outcome this page consumed, by the control's sequence.
    last_write_seq: u64,
    /// The delete confirmation, the shared decision alert Privacy's page uses.
    alert: DecisionAlert,
    /// The alert's two answers as drawn last (the map is the last DRAWN frame's, §7.6).
    alert_frames: Cell<Option<(Rect, Rect)>>,
}

impl ProfilesPage {
    pub fn new(entry: EntryId, inputs: &crate::registry::ScreenInputs) -> Self {
        // Read the CACHED snapshot. The application refreshes it once at launch, after the PMS
        // client is installed, and again after each write. A mount is a pure read — except that
        // an empty, never-published snapshot asks the worker for one now, so the page's
        // read-out is a moment rather than a permanent state.
        let profiles = control::profiles();
        let avatars = control::avatars();
        let seated = seated_of(inputs);
        let target = default_target(&profiles, seated);
        let name = profiles.iter().find(|p| p.profile_index == target)
            .map_or_else(|| "Profile 1".to_string(), |p| p.name.clone());
        if profiles.is_empty() {
            control::refresh();
        }
        let mut page = Self {
            entry,
            seated,
            form: FormTable::page(super::super::registry::BAND),
            last_gen: control::generation(),
            last_write_seq: control::write_outcome().0,
            alert: DecisionAlert::new(),
            alert_frames: Cell::new(None),
            state: ProfilesState {
                sel: RowKey(0), profiles, avatars, target,
                name: TextBuffer::new(name.clone(), name.len()), editing_name: false, editing: false,
                pin: String::new(), pin_step: 0, pin_first: None,
                current_pin: String::new(), clearing: false, alert: false, error: None, pending: None,
            },
        };
        page.rebuild(None, false);
        page
    }

    fn avatar_label(&self) -> String {
        let Some(p) = self.state.profiles.iter().find(|p| p.profile_index == self.state.target) else {
            return String::new();
        };
        if let Some(id) = &p.avatar_id {
            if let Some(a) = self.state.avatars.iter().find(|a| a.id == *id) {
                return a.display_name.clone();
            }
        }
        String::new()
    }

    /// `refresh` keeps the pill and the scroll where the viewer left them: a worker snapshot that
    /// lands under the cursor must not move ground. An explicit press still snaps to its own row.
    fn rebuild(&mut self, keep: Option<ProfId>, refresh: bool) {
        let avatar_label = self.avatar_label();
        // Never draw the digits themselves: the pad is a secret even while it is being typed.
        // Before the first digit, say WHICH PIN is wanted — the clear row asks for the current
        // one first, and showing only an empty value made the keyboard look like a dead end.
        let pin_value = if self.state.pin_step > 0 && self.state.pin.is_empty() {
            match self.state.pin_step {
                1 => plx_os::i18n::msg::nuvio_profiles_pin_current().to_string(),
                2 => plx_os::i18n::msg::nuvio_profiles_pin_set().to_string(),
                _ => plx_os::i18n::msg::nuvio_profiles_pin_confirm().to_string(),
            }
        } else {
            "•".repeat(self.state.pin.len())
        };
        let s = &self.state;
        // A non-empty snapshot IS a loaded roster (the account always holds slot 1), so
        // readiness follows the snapshot the page holds rather than the publish counter.
        let ready = !s.profiles.is_empty();
        let form = profiles_form(&s.profiles, s.target, self.seated, ready, s.error,
            s.name.text(), s.editing_name, &pin_value, &avatar_label);
        if refresh {
            self.form.refresh_with(form, keep.as_ref(), None);
        } else {
            self.form.set(form, keep.as_ref());
        }
        self.state.sel = self.form.key_at(self.form.table.sel.max(0) as usize).map_or(RowKey(0), |k| k);
    }

    fn reload(&mut self, keep: Option<ProfId>) {
        let keep = keep.or_else(|| self.form.selected_id().cloned());
        self.apply_snapshot(control::profiles(), control::avatars(), keep);
    }

    /// The snapshot seam the worker's answer lands on. `keep == None` means "whoever the engine
    /// is on keeps their row", which is what makes a late answer harmless under the cursor.
    fn apply_snapshot(&mut self, profiles: Vec<control::ProfileView>, avatars: Vec<control::AvatarView>, keep: Option<ProfId>) {
        self.state.profiles = profiles;
        self.state.avatars = avatars;
        if !self.state.profiles.iter().any(|p| p.profile_index == self.state.target) {
            self.state.target = self.state.profiles.first().map_or(1, |p| p.profile_index);
        }
        if self.alert.is_open() {
            self.alert.dismiss();
        }
        self.state.alert = false;
        self.rebuild(keep, true);
    }

    /// The profile to seat after a delete: the survivor next to the removed row in the roster's
    /// order, else the one before it. Picking the first non-target slot landed on profile 1 from
    /// any other row, which read as the page throwing the viewer back to the top.
    fn neighbour_after_delete(&self, target: u32) -> u32 {
        let order: Vec<u32> = self.state.profiles.iter().map(|p| p.profile_index).collect();
        let Some(at) = order.iter().position(|i| *i == target) else { return 1; };
        order.get(at + 1)
            .or_else(|| at.checked_sub(1).and_then(|i| order.get(i)))
            .copied()
            .unwrap_or(1)
    }

    /// The full roster as editable rows. PIN fields are never included: the server owns them.
    /// `avatar_url` stays absent here (the account keeps the profile's custom URL); the avatar
    /// picker page sends the explicit empty clear when it chooses a catalog avatar.
    fn edits(&self) -> Vec<control::ProfileEditView> {
        self.state.profiles.iter().map(|p| {
            let name = if self.state.editing_name && p.profile_index == self.state.target {
                self.state.name.text().trim().to_string()
            } else { p.name.clone() };
            control::ProfileEditView {
                profile_index: p.profile_index,
                name: if name.is_empty() { p.name.clone() } else { name },
                uses_primary_addons: p.uses_primary_addons,
                avatar_id: p.avatar_id.clone(),
                avatar_url: None,
                avatar_color_hex: p.avatar_color_hex.clone(),
            }
        }).collect()
    }

    /// A roster write keeps the row that triggered it. Hardcoding Rename here used to yank focus
    /// from Avatar / Share main addons back to the first row on every press. The press is
    /// acknowledged with the row's spinner until the refreshed snapshot lands; a refusal comes
    /// back as the page's error row (`write_outcome`), never as a silent revert.
    fn save(&mut self, fx: &mut Effects<'_, InnerHost>, keep: ProfId) {
        let edits = self.edits();
        self.state.error = None;
        if control::save(&edits) {
            self.state.pending = Some(keep.clone());
        }
        if self.state.editing_name { self.keyboard(false, fx); }
        self.state.editing_name = false;
        self.reload(Some(keep));
    }

    fn reset_pin(&mut self) {
        self.state.pin_step = 0;
        self.state.pin.clear();
        self.state.pin_first = None;
        self.state.current_pin.clear();
        self.state.clearing = false;
    }

    /// Raise or lower the television keyboard. Without `Delivery::Keyboard` the LG sends no
    /// `InputKind::Text` at all: this was why the Set TV PIN row appeared to do nothing.
    fn keyboard(&mut self, up: bool, fx: &mut Effects<'_, InnerHost>) {
        if self.state.editing == up { return; }
        self.state.editing = up;
        fx.push(Fx::Deliver(MachineId::Instance(InstanceId(0)), Delivery::Keyboard { up }));
        fx.invalidate(Provenance::Input);
    }

    /// A four-digit draft advances one PIN step. The shim verifies the current PIN on the
    /// worker before it changes or clears a lock; this screen never checks it locally (that
    /// would be another frame-thread request) and never claims a wrong PIN worked — the
    /// control's refusal comes back as the page's error row.
    fn commit_pin_digits(&mut self, fx: &mut Effects<'_, InnerHost>) {
        if self.state.pin.len() != 4 { return; }
        let terminal = self.state.pin_step == 1 && self.state.clearing || self.state.pin_step == 3;
        let digits = self.state.pin.clone();
        let target = self.state.target;
        match self.state.pin_step {
            1 => {
                self.state.current_pin = digits;
                self.state.pin.clear();
                if self.state.clearing {
                    let current = self.state.current_pin.clone();
                    self.state.error = None;
                    if control::set_pin(target, None, Some(&current)) {
                        self.state.pending = Some(ProfId::PinClear);
                    }
                    self.reset_pin();
                } else {
                    self.state.pin_step = 2;
                }
            },
            2 => {
                self.state.pin_first = Some(digits);
                self.state.pin.clear();
                self.state.pin_step = 3;
            },
            3 => {
                if self.state.pin_first.as_deref() == Some(digits.as_str()) {
                    let current = if self.state.current_pin.is_empty() { None }
                        else { Some(self.state.current_pin.clone()) };
                    self.state.error = None;
                    if control::set_pin(target, Some(&digits), current.as_deref()) {
                        self.state.pending = Some(ProfId::PinSet);
                    }
                } else {
                    self.state.error = Some(control::WriteKind::PinMismatch);
                }
                self.reset_pin();
                self.reload(Some(ProfId::PinSet));
            },
            _ => {},
        }
        if terminal { self.keyboard(false, fx); }
    }

    /// The delete alert was answered. Destructive runs the delete exactly as the armed row did;
    /// either way focus returns to the table group (the alert had trapped it).
    fn alert_answer(&mut self, destructive: bool, fx: &mut Effects<'_, InnerHost>) {
        self.alert.dismiss();
        self.state.alert = false;
        if destructive {
            self.state.error = None;
            if control::delete(self.state.target) {
                self.state.pending = Some(ProfId::Delete);
                let next = self.neighbour_after_delete(self.state.target);
                self.state.target = next;
                if let Some(p) = self.state.profiles.iter().find(|p| p.profile_index == next) {
                    self.state.name = TextBuffer::new(p.name.clone(), p.name.len());
                }
            }
            self.reload(Some(ProfId::Slot(self.state.target)));
        }
        fx.push(Fx::Deliver(
            MachineId::Instance(InstanceId(0)),
            Delivery::Screen(ScreenEvent::Enter(Enter::Fresh {
                focus: FocusTarget::ContainerGroup(GroupId(0)),
            })),
        ));
        fx.invalidate(Provenance::Input);
    }

    fn view(&self) -> ProfilesView<'_> {
        ProfilesView {
            table: &self.form.table,
            keys: &self.form,
            entry: self.entry,
            alert_open: self.alert.is_open(),
            alert_frames: self.alert_frames.get(),
            alert_choice: self.alert.choice(),
        }
    }

    fn activate(&mut self, key: u32, fx: &mut Effects<'_, InnerHost>) {
        let Some(action) = form_activate(&self.form, key, fx) else { return };
        match action {
            ProfAction::Select(index) => {
                self.state.target = index;
                self.state.editing_name = false;
                self.reset_pin();
                if let Some(p) = self.state.profiles.iter().find(|p| p.profile_index == index) {
                    self.state.name = TextBuffer::new(p.name.clone(), p.name.len());
                }
                self.rebuild(Some(ProfId::Slot(index)), false);
            },
            ProfAction::Add => {
                let free = (1..=6).find(|n| !self.state.profiles.iter().any(|p| p.profile_index == *n));
                if let Some(index) = free {
                    let name = format!("Profile {index}");
                    let mut edits = self.edits();
                    edits.push(control::ProfileEditView {
                        profile_index: index, name: name.clone(), uses_primary_addons: false,
                        avatar_id: None, avatar_url: None, avatar_color_hex: None,
                    });
                    self.state.error = None;
                    if control::save(&edits) {
                        self.state.target = index;
                        self.state.name = TextBuffer::new(name.clone(), name.len());
                        // Acknowledge the press on the NEW profile's name row. Seat it locally so
                        // the row exists for the spinner; the worker's answer replaces it shortly.
                        self.state.profiles.push(control::ProfileView {
                            profile_index: index, name, ..Default::default()
                        });
                        self.state.pending = Some(ProfId::Slot(index));
                        self.rebuild(Some(ProfId::Slot(index)), false);
                    } else {
                        self.reload(None);
                    }
                }
            },
            ProfAction::Rename => {
                if self.state.editing_name {
                    self.save(fx, ProfId::Rename);
                } else {
                    self.state.editing_name = true;
                    self.keyboard(true, fx);
                }
                self.rebuild(Some(ProfId::Rename), false);
            },
            ProfAction::Avatar => {
                // Unreachable: the row is `RowKind::Nav`, which the family stack pushes
                // instead of dispatching. Kept so the action vocabulary stays exhaustive.
            },
            ProfAction::Primary => {
                for p in self.state.profiles.iter_mut().filter(|p| p.profile_index == self.state.target) {
                    p.uses_primary_addons = !p.uses_primary_addons;
                }
                self.save(fx, ProfId::Primary);
            },
            ProfAction::PinSet => {
                if self.state.pin_step == 0 {
                    self.state.clearing = false;
                    self.state.pin_step = if self.state.profiles.iter()
                        .any(|p| p.profile_index == self.state.target && p.tv_locked) { 1 } else { 2 };
                    self.keyboard(true, fx);
                }
                self.rebuild(Some(ProfId::PinSet), false);
            },
            ProfAction::PinClear => {
                if self.state.pin_step == 0 {
                    self.state.clearing = true;
                    let locked = self.state.profiles.iter()
                        .any(|p| p.profile_index == self.state.target && p.tv_locked);
                    if locked {
                        self.state.pin_step = 1;
                        self.keyboard(true, fx);
                    } else {
                        self.state.error = None;
                        if control::set_pin(self.state.target, None, None) {
                            self.state.pending = Some(ProfId::PinClear);
                        }
                        self.reset_pin();
                        self.reload(Some(ProfId::PinClear));
                        fx.invalidate(Provenance::Input);
                        return;
                    }
                }
                self.rebuild(Some(ProfId::PinClear), false);
            },
            ProfAction::ForgotPin => {
                // Arm on a worker, then open the QR sign-in the app already has. The shim clears
                // this slot's verifier only when that QR is approved as the same account.
                self.state.error = None;
                if control::forgot_pin(self.state.target) {
                    self.state.pending = Some(ProfId::ForgotPin);
                }
                fx.push(Fx::App(AppFx::Session(plx_session::auth::SessionCmd::StartLogin)));
                fx.invalidate(Provenance::Input);
            },
            ProfAction::Delete => {
                // The shared decision alert (Privacy's delete uses the same one): focus opens
                // on Cancel, and the alert traps it until answered.
                self.alert.open_with_body(
                    plx_os::i18n::msg::nuvio_profiles_delete_question_c(),
                    plx_os::i18n::msg::nuvio_profiles_delete_body());
                self.state.alert = true;
                fx.push(Fx::Deliver(
                    MachineId::Instance(InstanceId(0)),
                    Delivery::Screen(ScreenEvent::Enter(Enter::Fresh {
                        focus: FocusTarget::ContainerGroup(ALERT_GROUP),
                    })),
                ));
            },
            ProfAction::Retry => {
                control::refresh();
            },
        }
        fx.invalidate(Provenance::Input);
    }

    fn edit(&mut self, edit: TextEdit, fx: &mut Effects<'_, InnerHost>) {
        let pin_key = if self.state.clearing { ProfId::PinClear } else { ProfId::PinSet };
        if self.state.editing_name {
            self.state.name.edit(&edit);
        } else if self.state.pin_step > 0 {
            match edit {
                TextEdit::Commit(text) => {
                    for b in text.bytes().filter(|b| b.is_ascii_digit()) {
                        if self.state.pin.len() < 4 { self.state.pin.push(b as char); }
                    }
                },
                TextEdit::Backspace => { self.state.pin.pop(); },
                TextEdit::Clear => { self.state.pin.clear(); },
                TextEdit::Left | TextEdit::Right => {},
            }
            if self.state.pin.len() == 4 { self.commit_pin_digits(fx); }
        }
        self.rebuild(Some(if self.state.editing_name { ProfId::Rename } else { pin_key }), false);
        fx.invalidate(Provenance::Input);
    }

    /// Text/keys only while this page owns the television keyboard. The remote's number keys
    /// arrive as `Text` commits once `Delivery::Keyboard{up:true}` has been emitted.
    fn typing(&mut self, kind: &InputKind<u32>, cx: &Cx<'_, InnerHost>, fx: &mut Effects<'_, InnerHost>) -> Handled {
        match kind {
            InputKind::SystemKeyboard(up) => {
                if !up && self.state.editing {
                    self.state.editing = false;
                    self.state.pin_step = 0;
                    self.state.pin.clear();
                    self.state.editing_name = false;
                    self.rebuild(None, false);
                    fx.invalidate(Provenance::Input);
                }
                Handled::Yes
            },
            InputKind::Text(edit) if self.state.editing || matches!(cx.owner, InputOwner::System(_)) => {
                self.edit(edit.clone(), fx);
                Handled::Yes
            },
            InputKind::Key { key, sym, edge, .. } if self.state.editing => {
                if *edge == Edge::Up { return Handled::Yes; }
                let edit = match (*key, *sym) {
                    (Key::Left, _) => Some(TextEdit::Left),
                    (Key::Right, _) => Some(TextEdit::Right),
                    (_, plx_ui::consts::SDLK_BACKSPACE) => Some(TextEdit::Backspace),
                    (_, plx_ui::consts::SDLK_CLEAR) => Some(TextEdit::Clear),
                    _ => None,
                };
                match (edit, *key) {
                    (Some(edit), _) => self.edit(edit, fx),
                    (None, Key::Back) => {
                        self.keyboard(false, fx);
                        self.state.pin_step = 0;
                        self.state.pin.clear();
                        self.state.editing_name = false;
                        self.rebuild(None, false);
                    },
                    (None, Key::Ok) => {
                        if self.state.editing_name { self.save(fx, ProfId::Rename); }
                        else if self.state.pin.len() == 4 { self.commit_pin_digits(fx); }
                    },
                    _ => {},
                }
                Handled::Yes
            },
            _ => Handled::No,
        }
    }
}

/// The page's focus composition: the table, and — while the delete alert is open — the alert's
/// two answers ALONE (a modal traps focus, §7.3 step 7), the same shape Privacy's page uses.
struct ProfilesView<'a> {
    table: &'a plx_ui::table::TableView,
    keys: &'a dyn RowKeys,
    entry: EntryId,
    alert_open: bool,
    alert_frames: Option<(Rect, Rect)>,
    alert_choice: AlertChoice,
}

impl<'a> ProfilesView<'a> {
    fn screen(&'a self) -> TableScreen<'a> {
        TableScreen::new(
            Header::new(RouteLayout::screen(), Some(plx_os::i18n::msg::settings_title()),
                plx_os::i18n::msg::settings_profiles_title(), plx_os::i18n::msg::nuvio_profiles_detail()),
            self.table, GroupId(0), self.entry,
        ).keyed(self.keys)
    }
    fn alert_key(&self, i: usize) -> FocusKey<u32> {
        FocusKey { entry: self.entry, elem: ALERT + i as u32 }
    }
    fn alert_rect(&self, i: usize) -> Rect {
        match (self.alert_frames, i) {
            (Some((c, _)), 0) => c,
            (Some((_, d)), _) => d,
            (None, _) => Rect::new(0.0, 0.0, 0.0, 0.0),
        }
    }
}

impl Focusable<InnerHost> for ProfilesView<'_> {
    fn groups(&self, cx: &Cx<'_, InnerHost>, out: &mut Vec<GroupSpec>) {
        if self.alert_open {
            out.push(GroupSpec {
                id: ALERT_GROUP,
                kind: GroupKind::Row { wrap: false },
                seat: Seat::First,
                reachable: AxisMask::BOTH,
                edge: [EdgeRule::Stop; 4],
                extent: self.alert_rect(0).union(self.alert_rect(1)),
                len: 2,
                elem: ElemKind::Control,
            });
            return;
        }
        Focusable::<InnerHost>::groups(&self.screen(), cx, out);
    }
    fn group_of(&self, key: &u32, cx: &Cx<'_, InnerHost>) -> Option<GroupId> {
        if self.alert_open {
            return alert_index(*key).map(|_| ALERT_GROUP);
        }
        Focusable::<InnerHost>::group_of(&self.screen(), key, cx)
    }
    fn neighbour(&self, key: FocusKey<u32>, dir: Dir, cx: &Cx<'_, InnerHost>) -> Step<u32> {
        if self.alert_open {
            return match (alert_index(key.elem), dir) {
                (Some(0), Dir::Right) => Step::Move(self.alert_key(1)),
                (Some(1), Dir::Left) => Step::Move(self.alert_key(0)),
                _ => Step::Edge,
            };
        }
        Focusable::<InnerHost>::neighbour(&self.screen(), key, dir, cx)
    }
    fn place(&self, key: &u32, cx: &Cx<'_, InnerHost>, at: At) -> Option<Placed> {
        if self.alert_open {
            let i = alert_index(*key)?;
            let r = self.alert_rect(i);
            return Some(Placed {
                rect: r,
                rest_rect: r,
                clip: Rect::FULL,
                index: Some(i as u32),
            });
        }
        Focusable::<InnerHost>::place(&self.screen(), key, cx, at)
    }
    fn reconcile(&self, want: FocusKey<u32>, cx: &Cx<'_, InnerHost>) -> FocusKey<u32> {
        if self.alert_open {
            // A stray focus (a hover over the page under the scrim) bounces back to whichever
            // answer the alert already stands on — never a hardcoded default (Privacy's rule).
            return self.alert_key(match alert_index(want.elem) {
                Some(i) => i,
                None => match self.alert_choice {
                    AlertChoice::Cancel => 0,
                    AlertChoice::Destructive => 1,
                },
            });
        }
        if alert_index(want.elem).is_some() {
            return FocusKey {
                entry: self.entry,
                elem: self.keys.key_at(self.table.sel.max(0) as usize).map_or(0, |k| k.0),
            };
        }
        Focusable::<InnerHost>::reconcile(&self.screen(), want, cx)
    }
    fn seat(&self, g: GroupId, from: Placed, cx: &Cx<'_, InnerHost>) -> FocusKey<u32> {
        if self.alert_open {
            return self.alert_key(0);
        }
        Focusable::<InnerHost>::seat(&self.screen(), g, from, cx)
    }
    fn a11y(&self, key: &u32, cx: &Cx<'_, InnerHost>) -> Option<A11y<'_>> {
        if self.alert_open {
            return DELETE_ANSWERS.a11y(*key);
        }
        Focusable::<InnerHost>::a11y(&self.screen(), key, cx).map(A11y::into_owned)
    }
    fn a11y_elems(&self, g: GroupId, cx: &Cx<'_, InnerHost>, out: &mut Vec<u32>) {
        if self.alert_open {
            DELETE_ANSWERS.elems(g, out);
            return;
        }
        Focusable::<InnerHost>::a11y_elems(&self.screen(), g, cx, out)
    }
    fn a11y_find(&self, path: &A11yPath, cx: &Cx<'_, InnerHost>) -> Option<u32> {
        if self.alert_open {
            return DELETE_ANSWERS.find(path);
        }
        Focusable::<InnerHost>::a11y_find(&self.screen(), path, cx)
    }
}

impl Machine<InnerHost> for ProfilesPage {
    type Ev = ScreenEvent<InnerHost>;
    fn step(&mut self, ev: &Self::Ev, cx: &Cx<'_, InnerHost>, fx: &mut Effects<'_, InnerHost>) -> Handled {
        match ev {
            ScreenEvent::Mount => {
                fx.push(Fx::Deliver(MachineId::Instance(InstanceId(0)),
                    Delivery::Screen(ScreenEvent::Enter(Enter::Fresh {
                        focus: FocusTarget::Elem(FocusKey { entry: self.entry, elem: self.state.sel.0 }),
                    }))));
                Handled::Yes
            },
            ScreenEvent::Tick(t) => {
                let gen = control::generation();
                if gen != self.last_gen {
                    self.last_gen = gen;
                    self.state.pending = None;
                    // The write this refresh belongs to, consumed exactly once by sequence —
                    // a second publish for the same write must not re-show or clear it.
                    let (seq, outcome) = control::write_outcome();
                    if seq != self.last_write_seq {
                        self.last_write_seq = seq;
                        self.state.error = outcome;
                    }
                    // `reload` keeps the row the engine is on: a worker answer arriving under the
                    // cursor must never re-seat focus on the first profile.
                    self.reload(None);
                    // A landed roster changed what the page draws (a rename, a new avatar):
                    // damage the page or the old face stays on screen — the keepalive would
                    // rescue it seconds later, and a viewer who backs straight out never sees
                    // the change land at all.
                    fx.invalidate(Provenance::Landing(MachineId::Session));
                }
                self.alert.update(t.dt());
                self.form.table.update(t.dt(), RouteLayout::screen().sectioned_table().h);
                Handled::Yes
            },
            ScreenEvent::FocusMoved { to, .. } => {
                if let Some(i) = alert_index(to.elem) {
                    self.alert.set_choice(if i == 1 { AlertChoice::Destructive } else { AlertChoice::Cancel });
                } else {
                    form_focus(&mut self.form, to.elem);
                    if let Some(key) = self.form.key_at(self.form.table.sel.max(0) as usize) { self.state.sel = key; }
                }
                Handled::Yes
            },
            ScreenEvent::Activate(e) => {
                // The alert traps the pointer: a click on the table under its scrim still
                // resolves a hit, so refuse it here while the alert is visible (Privacy's
                // rule). The answers themselves arrive as `PressCommit`, below.
                if self.alert.visible() {
                    return Handled::Yes;
                }
                if alert_index(*e).is_none() {
                    self.activate(*e, fx);
                }
                Handled::Yes
            },
            ScreenEvent::PressCommit(_) => {
                let Some(k) = cx.focus.current else { return Handled::Yes };
                if let Some(i) = alert_index(k.elem) {
                    if self.alert.is_open() {
                        self.alert_answer(i == 1, fx);
                    }
                }
                Handled::Yes
            },
            ScreenEvent::Input(ev) => {
                if self.alert.is_open() {
                    // The alert answers its own keys: BACK dismisses, LEFT/RIGHT travel
                    // between the answers (the engine/neighbour above), OK is the press.
                    if matches!(ev.kind, InputKind::Key { key: Key::Back, edge: Edge::Down, .. }) {
                        self.alert_answer(false, fx);
                        return Handled::Yes;
                    }
                    return Handled::No;
                }
                if self.alert.visible() {
                    // Swallow the dismissal fade too: the page underneath must not act while
                    // its predecessor is still dissolving on screen.
                    return Handled::Yes;
                }
                self.typing(&ev.kind, cx, fx)
            },
            _ => Handled::No,
        }
    }
}

plx_ui::focusable_via_view!(ProfilesPage, InnerHost, view);

impl Screen<InnerHost> for ProfilesPage {
    fn name(&self) -> &'static str { super::super::registry::word::NUVIO_PROFILES }
    fn state(&self) -> &dyn LogicalState { &self.state }
    fn crumb(&self, _cx: &Cx<'_, InnerHost>) -> Option<Cow<'_, str>> {
        Some(Cow::Borrowed(plx_os::i18n::msg::settings_title()))
    }
    fn prepare(&mut self, _b: &mut Budget, _cx: &Cx<'_, InnerHost>) {}
    fn draw(&mut self, f: &mut DrawFrame<'_, '_, InnerHost>) {
        let v = self.view();
        plx_ui::screen::Part::<InnerHost>::draw(&mut v.screen(), f, Rect::FULL);
        // A write is still on its worker. Acknowledge the press at the row's trailing edge instead
        // of leaving the viewer to wonder whether OK registered at all.
        if let Some(id) = self.state.pending.clone() {
            if let Some(i) = self.form.index_of(&id) {
                // The table is drawn in the route's SECTIONED frame, not the whole screen: measuring
                // against FULL put the spinner two rows above the pressed one.
                let frame = RouteLayout::screen().sectioned_table();
                if let Some(r) = self.form.table.row_rect(frame, i as i32) {
                    // placeholder-exempt: an inline R_INLINE spinner marks one busy row; it is not
                    // a stand-in for content that has not arrived.
                    let env = Env::inert();
                    Spinner::new(r.x + r.w - Spinner::inline_extent() * 0.5 - theme::space::XS,
                        r.y + r.h * 0.5, Spinner::R_INLINE)
                        .phase(f.cx.tick.ms)
                        .tint(theme::TEXT_SECONDARY)
                        .draw(&env, f.painter.alpha(f.page_alpha));
                }
            }
        }
        // The delete alert over everything, its own scrim first; its answers are the stops the
        // engine seats on while it is open.
        if self.alert.visible() {
            self.alert.draw_scrim(f);
            self.alert.draw(plx_os::i18n::msg::settings_cancel_c(), plx_os::i18n::msg::settings_delete_c(), f.measure, f.route_navigation(), f.press);
            let frames = self.alert.frames(f.measure);
            self.alert_frames.set(Some(frames));
            // Register the answer stops only once the entrance has arrived: `frames()` is the
            // FINAL layout while the panel still draws displaced through its appear spring, and
            // a stop at the final rect on frame one would let a click land on "Delete" before
            // the panel visually arrived (Privacy's gate, rule 11).
            if self.alert.is_open() && self.alert.settled() {
                for (i, r) in [frames.0, frames.1].into_iter().enumerate() {
                    f.stop(
                        Painter::root(),
                        Stop {
                            key: FocusKey {
                                entry: self.entry,
                                elem: ALERT + i as u32,
                            },
                            rect: r,
                            rest_rect: r,
                            clip: Rect::FULL,
                            hover: plx_ui::screen::Hover::Focus,
                            activate: plx_ui::screen::Activate::Press,
                        },
                    );
                }
            }
        }
    }
    fn render(&self) -> RenderStrategy { RenderStrategy::Page }
    fn focus_source(&self) -> FocusSource { FocusSource::Engine }
    fn hit_source(&self) -> HitSource { HitSource::Engine }
}

// ---------------------------------------------------------------------------------------------
// the avatar picker
// ---------------------------------------------------------------------------------------------

/// An avatar row's identity: its place in the catalog snapshot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct AvId(u32);

impl FormId for AvId {
    fn key(&self) -> RowKey { RowKey(self.0) }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AvAction {
    Pick(u32),
}

/// The avatar choice list as a `Form`, from plain inputs — one checked `Choice` row per catalog
/// avatar (display names are the catalog's own words, marked server text), or the empty
/// read-out while the catalog has not loaded.
fn avatar_form(
    avatars: &[control::AvatarView],
    checked: Option<u32>,
    enabled: bool,
) -> Form<AvId, AvAction, SettingsPage> {
    let mut section = FormSection::new(plx_os::i18n::msg::nuvio_profiles_avatar());
    if avatars.is_empty() {
        section = section.note(plx_os::i18n::msg::nuvio_profiles_avatar_none());
        return Form::new().section(section);
    }
    for (i, a) in avatars.iter().enumerate() {
        let idx = i as u32;
        section = section.item(AvId(idx), RowKind::Choice, AvAction::Pick(idx),
            Row::new(&a.display_name).server_label().checked(checked == Some(idx)))
            .disabled(!enabled);
    }
    Form::new().section(section)
}

/// The focused avatar's picture, drawn into the route's picture slot: the real catalog art as a
/// circle (the picker row's own shape), so choosing an avatar is seeing it — not cycling blind
/// names and checking at the who's-watching list afterwards.
struct AvatarPicture {
    sid: u16,
    url: Option<String>,
}

impl PictureSlot for AvatarPicture {
    fn draw(&self, p: Painter, slot: Rect, _measure: &dyn plx_machine::machine::Measure) {
        let Some(url) = self.url.as_ref().filter(|u| !u.is_empty()) else { return };
        let side = slot.w.min(slot.h);
        if side <= 0.0 { return; }
        let rect = Rect::new(slot.x + (slot.w - side) * 0.5, slot.y + (slot.h - side) * 0.5, side, side);
        plx_ui::widgets::card(p, rect,
            Art::Thumb { sid: self.sid, key: url, res: (300, 300) },
            side * 0.5, false, 1.0, 0.0);
    }
}

struct AvatarPickerState {
    slot: u32,
    profiles: Vec<control::ProfileView>,
    avatars: Vec<control::AvatarView>,
    checked: Option<u32>,
}

impl LogicalState for AvatarPickerState {
    fn write(&self, w: &mut Canon) {
        w.u32(self.slot);
        w.u32(self.checked.unwrap_or(u32::MAX));
        w.u32(self.avatars.len() as u32);
        w.u32(self.profiles.len() as u32);
    }
    fn probe(&self, out: &mut String) {
        out.push_str(&format!("avatar-picker slot={} checked={:?} n={}",
            self.slot, self.checked, self.avatars.len()));
    }
}

pub struct AvatarPickerPage {
    entry: EntryId,
    form: FormTable<AvId, AvAction, SettingsPage>,
    state: AvatarPickerState,
    last_gen: u64,
    server: u16,
}

impl AvatarPickerPage {
    pub fn new(entry: EntryId, slot: u32, inputs: &crate::registry::ScreenInputs) -> Self {
        let profiles = control::profiles();
        let avatars = control::avatars();
        let checked = avatar_checked(&profiles, &avatars, slot);
        let mut page = Self {
            entry,
            form: FormTable::page(super::super::registry::BAND),
            last_gen: control::generation(),
            server: inputs.current_server.raw(),
            state: AvatarPickerState { slot, profiles, avatars, checked },
        };
        page.rebuild(None);
        page
    }

    fn enabled(&self) -> bool {
        self.state.profiles.iter().any(|p| p.profile_index == self.state.slot)
    }

    fn rebuild(&mut self, keep: Option<AvId>) {
        let form = avatar_form(&self.state.avatars, self.state.checked, self.enabled());
        // Open on the checked avatar: the viewer starts from what the profile wears now.
        let keep = keep.or_else(|| self.state.checked.map(AvId));
        self.form.set(form, keep.as_ref());
    }

    /// The focused row's catalog index, for the picture.
    fn focused_avatar(&self) -> Option<u32> {
        let idx = self.form.table.sel.max(0) as usize;
        self.form.id_at(idx).map(|id| id.0)
    }

    fn view(&self) -> TableScreen<'_> {
        TableScreen::new(
            Header::new(RouteLayout::screen(), Some(plx_os::i18n::msg::settings_profiles_title()),
                plx_os::i18n::msg::nuvio_profiles_avatar(), plx_os::i18n::msg::nuvio_profiles_detail()),
            &self.form.table, GroupId(0), self.entry,
        ).keyed(&self.form)
    }

    fn activate(&mut self, key: u32, fx: &mut Effects<'_, InnerHost>) {
        let Some(AvAction::Pick(idx)) = form_activate(&self.form, key, fx) else { return };
        if self.state.checked == Some(idx) {
            // Already wearing it: pop without a write, like every other picker.
            fx.push(Fx::Nav(NavOp::Pop));
            fx.invalidate(Provenance::Input);
            return;
        }
        let Some(avatar) = self.state.avatars.get(idx as usize) else { return };
        let id = avatar.id.clone();
        let slot = self.state.slot;
        let edits: Vec<control::ProfileEditView> = self.state.profiles.iter().map(|p| {
            let is_target = p.profile_index == slot;
            control::ProfileEditView {
                profile_index: p.profile_index,
                name: p.name.clone(),
                uses_primary_addons: p.uses_primary_addons,
                avatar_id: if is_target { Some(id.clone()) } else { p.avatar_id.clone() },
                // Choosing a catalog avatar clears any custom URL on the slot: the explicit
                // empty string is the clear command (absent would mean "keep").
                avatar_url: if is_target { Some(String::new()) } else { None },
                avatar_color_hex: p.avatar_color_hex.clone(),
            }
        }).collect();
        // The write's outcome (refusal included) is reported by the profiles page this picker
        // pops back to, through the control's write outcome.
        let _ = control::save(&edits);
        fx.push(Fx::Nav(NavOp::Pop));
        fx.invalidate(Provenance::Input);
    }
}

/// Which catalog row the slot's profile currently wears, if any.
fn avatar_checked(
    profiles: &[control::ProfileView],
    avatars: &[control::AvatarView],
    slot: u32,
) -> Option<u32> {
    let id = profiles.iter().find(|p| p.profile_index == slot)?.avatar_id.as_ref()?;
    avatars.iter().position(|a| a.id == *id).map(|i| i as u32)
}

impl Machine<InnerHost> for AvatarPickerPage {
    type Ev = ScreenEvent<InnerHost>;
    fn step(&mut self, ev: &Self::Ev, _cx: &Cx<'_, InnerHost>, fx: &mut Effects<'_, InnerHost>) -> Handled {
        match ev {
            ScreenEvent::Mount => {
                let elem = self.form.key_at(self.form.table.sel.max(0) as usize).map_or(0, |k| k.0);
                fx.push(Fx::Deliver(MachineId::Instance(InstanceId(0)),
                    Delivery::Screen(ScreenEvent::Enter(Enter::Fresh {
                        focus: FocusTarget::Elem(FocusKey { entry: self.entry, elem }),
                    }))));
                Handled::Yes
            },
            ScreenEvent::Tick(t) => {
                let gen = control::generation();
                if gen != self.last_gen {
                    self.last_gen = gen;
                    self.state.profiles = control::profiles();
                    self.state.avatars = control::avatars();
                    self.state.checked = avatar_checked(&self.state.profiles, &self.state.avatars, self.state.slot);
                    self.rebuild(self.form.selected_id().cloned());
                    // The landing changed the checked row: present it (the profiles page's rule).
                    fx.invalidate(Provenance::Landing(MachineId::Session));
                }
                self.form.table.update(t.dt(), RouteLayout::screen().sectioned_table().h);
                Handled::Yes
            },
            ScreenEvent::FocusMoved { to, .. } => {
                form_focus(&mut self.form, to.elem);
                Handled::Yes
            },
            ScreenEvent::Activate(key) => { self.activate(*key, fx); Handled::Yes },
            _ => Handled::No,
        }
    }
}

plx_ui::focusable_via_view!(AvatarPickerPage, InnerHost, view);

impl Screen<InnerHost> for AvatarPickerPage {
    fn name(&self) -> &'static str { super::super::registry::word::NUVIO_AVATAR_PICKER }
    fn state(&self) -> &dyn LogicalState { &self.state }
    fn crumb(&self, _cx: &Cx<'_, InnerHost>) -> Option<Cow<'_, str>> {
        Some(Cow::Borrowed(plx_os::i18n::msg::settings_profiles_title()))
    }
    fn prepare(&mut self, _b: &mut Budget, _cx: &Cx<'_, InnerHost>) {}
    fn draw(&mut self, f: &mut DrawFrame<'_, '_, InnerHost>) {
        let picture = AvatarPicture {
            sid: self.server,
            url: self.focused_avatar()
                .and_then(|i| self.state.avatars.get(i as usize))
                .map(|a| a.url.clone()),
        };
        let mut v = self.view();
        v.header.picture = Some(&picture);
        plx_ui::screen::Part::<InnerHost>::draw(&mut v, f, Rect::FULL);
    }
    fn render(&self) -> RenderStrategy { RenderStrategy::Page }
    fn focus_source(&self) -> FocusSource { FocusSource::Engine }
    fn hit_source(&self) -> HitSource { HitSource::Engine }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plx_os::i18n::{language_on_this_thread_for_test, SHIPPED};

    fn profile(index: u32, name: &str, locked: bool) -> control::ProfileView {
        control::ProfileView { profile_index: index, name: name.into(), tv_locked: locked,
            ..Default::default() }
    }

    fn state(profiles: Vec<control::ProfileView>) -> ProfilesState {
        let target = profiles.first().map_or(1, |p| p.profile_index);
        let name = profiles.first().map_or_else(|| "Profile 1".to_string(), |p| p.name.clone());
        ProfilesState {
            sel: RowKey(0), profiles, avatars: vec![], target,
            name: TextBuffer::new(name.clone(), name.len()), editing_name: false, editing: false,
            pin: String::new(), pin_step: 0, pin_first: None,
            current_pin: String::new(), clearing: false, alert: false, error: None, pending: None,
        }
    }

    fn page(state: ProfilesState) -> ProfilesPage {
        let mut page = ProfilesPage {
            entry: EntryId(1), seated: None, form: FormTable::page(crate::registry::BAND), state, last_gen: 0,
            last_write_seq: 0, alert: DecisionAlert::new(), alert_frames: Cell::new(None),
        };
        page.rebuild(None, false);
        page
    }

    fn fx() -> (Vec<plx_machine::machine::Stamped<InnerHost>>, plx_machine::present::Present) {
        (Vec::new(), plx_machine::present::Present::new())
    }

    #[test]
    fn the_real_form_fits_every_shipped_language() {
        let profiles = vec![profile(1, "Main", false), profile(2, "Kids", true)];
        let mut out = Vec::new();
        for language in SHIPPED {
            let _guard = language_on_this_thread_for_test(language);
            let mut form: FormTable<ProfId, ProfAction, SettingsPage> =
                FormTable::page(crate::registry::BAND);
            form.set(profiles_form(&profiles, 1, Some(1), true, None, "Kids", false, "", "Bram"), None);
            out.extend(form.table.app_fit_failures(
                RouteLayout::screen().sectioned_table().w, language.tag()));
            // The error row and the Primary detail ride the same columns.
            form.set(profiles_form(&profiles, 2, Some(1), true,
                Some(control::WriteKind::Pin), "Kids", false, "", "Bram"), None);
            out.extend(form.table.app_fit_failures(
                RouteLayout::screen().sectioned_table().w, language.tag()));
        }
        plx_ui::table::assert_no_fit_failures(&out);
    }

    #[test]
    fn the_avatar_picker_form_fits_every_shipped_language() {
        let avatars = vec![
            control::AvatarView { id: "a".into(), display_name: "Bram".into(), ..Default::default() },
            control::AvatarView { id: "b".into(), display_name: "A very long catalog name".into(), ..Default::default() },
        ];
        let mut out = Vec::new();
        for language in SHIPPED {
            let _guard = language_on_this_thread_for_test(language);
            let mut form: FormTable<AvId, AvAction, SettingsPage> =
                FormTable::page(crate::registry::BAND);
            form.set(avatar_form(&avatars, Some(0), true), None);
            out.extend(form.table.app_fit_failures(
                RouteLayout::screen().sectioned_table().w, language.tag()));
        }
        plx_ui::table::assert_no_fit_failures(&out);
    }

    #[test]
    fn keyboard_rows_come_before_the_profile_list() {
        let profiles = vec![profile(1, "Main", false), profile(2, "Kids", true)];
        let form = profiles_form(&profiles, 1, None, true, None, "", false, "", "");
        let ids: Vec<ProfId> = form.slots().into_iter().flatten().map(|b| b.id.clone()).collect();
        assert_eq!(&ids[..3], &[ProfId::Rename, ProfId::PinSet, ProfId::PinClear],
            "the keyboard rows must stay in the band the LG keyboard does not cover");
        assert_eq!(ids[3], ProfId::Slot(1));
    }

    #[test]
    fn an_unloaded_roster_offers_only_the_retry() {
        let form = profiles_form(&[], 1, None, false, None, "", false, "", "");
        let ids: Vec<ProfId> = form.slots().into_iter().flatten().map(|b| b.id.clone()).collect();
        assert_eq!(ids, vec![ProfId::Retry],
            "no write may be offered on an empty snapshot — every write replaces the whole roster");
    }

    #[test]
    fn the_target_defaults_to_the_seated_profile() {
        let profiles = vec![profile(1, "Main", false), profile(2, "Kids", false), profile(3, "Extra", false)];
        assert_eq!(default_target(&profiles, Some(2)), 2);
        assert_eq!(default_target(&profiles, Some(9)), 1, "a seat outside the roster falls back to the first row");
        assert_eq!(default_target(&profiles, None), 1);
        assert_eq!(default_target(&[], Some(2)), 1);
        assert_eq!(slot_of_uuid("nuvio-profile-3"), Some(3));
        assert_eq!(slot_of_uuid("nuvio-profile-9"), None);
        assert_eq!(slot_of_uuid(""), None);
    }

    #[test]
    fn the_avatar_row_pushes_the_picker_page() {
        let mut page = page(state(vec![profile(1, "Main", false)]));
        page.state.avatars = vec![
            control::AvatarView { id: "a".into(), display_name: "A".into(), ..Default::default() },
            control::AvatarView { id: "b".into(), display_name: "B".into(), ..Default::default() },
        ];
        let (mut out, mut present) = fx();
        let mut fx = Effects::new(&mut out, MachineId::Instance(InstanceId(0)), &mut present);
        page.activate(102, &mut fx); // ProfId::Avatar
        assert!(out.iter().any(|s| matches!(&s.fx,
            Fx::Nav(NavOp::Push(SettingsPage::NuvioAvatarPicker(1))))),
            "the avatar row opens the picker page for the target slot, it does not cycle blind");
    }

    #[test]
    fn deleting_a_later_profile_seats_its_neighbour_not_profile_one() {
        let page = page(state(vec![profile(1, "Main", false), profile(2, "Kids", false),
            profile(3, "Extra", false)]));
        assert_eq!(page.neighbour_after_delete(3), 2, "the row above the deleted one keeps the seat");
        assert_eq!(page.neighbour_after_delete(2), 3, "the row below when there is no above");
    }

    #[test]
    fn slot_one_and_the_seated_profile_cannot_be_deleted() {
        let profiles = vec![profile(1, "Main", false), profile(2, "Kids", false)];
        let delete_disabled = |target: u32, seated: Option<u32>| {
            let form = profiles_form(&profiles, target, seated, true, None, "", false, "", "");
            form.slots().into_iter().flatten().find(|b| b.id == ProfId::Delete).unwrap().disabled
        };
        assert!(delete_disabled(1, None), "the API refuses to delete slot 1");
        assert!(delete_disabled(2, Some(2)), "the seated profile is in use on this TV");
        assert!(!delete_disabled(2, Some(1)), "a seated slot 1 does not protect slot 2");
        assert!(!delete_disabled(2, None));
    }

    #[test]
    fn delete_asks_through_the_alert_and_cancel_deletes_nothing() {
        let mut page = page(state(vec![profile(1, "Main", false), profile(2, "Kids", false)]));
        page.state.target = 2;
        page.rebuild(Some(ProfId::Delete), false);
        let (mut out, mut present) = fx();
        let mut fx = Effects::new(&mut out, MachineId::Instance(InstanceId(0)), &mut present);
        page.activate(106, &mut fx); // ProfId::Delete
        assert!(page.state.alert && page.alert.is_open(),
            "the delete row raises the confirmation alert, it does not arm itself");
        assert_eq!(page.state.pending, None, "nothing is in flight before the answer");
        page.alert_answer(false, &mut fx);
        assert!(!page.state.alert && !page.alert.is_open());
        assert_eq!(page.state.profiles.len(), 2, "cancel leaves the roster alone");
        assert_eq!(page.state.pending, None, "cancel starts no write");
    }

    #[test]
    fn forgot_pin_raises_the_qr_sign_in() {
        let mut page = page(state(vec![profile(1, "Main", true)]));
        let (mut out, mut present) = fx();
        let mut fx = Effects::new(&mut out, MachineId::Instance(InstanceId(0)), &mut present);
        page.activate(107, &mut fx); // ProfId::ForgotPin
        assert!(out.iter().any(|s| matches!(&s.fx,
            Fx::App(AppFx::Session(plx_session::auth::SessionCmd::StartLogin)))),
            "the reset row must open the QR sign-in, not just arm the shim");
    }

    #[test]
    fn a_worker_snapshot_keeps_the_row_under_the_cursor() {
        let profiles = vec![profile(1, "Main", false), profile(2, "Kids", false)];
        let mut page = page(state(profiles.clone()));
        page.rebuild(Some(ProfId::Slot(2)), false);
        assert_eq!(page.form.selected_id(), Some(&ProfId::Slot(2)));
        // A worker refresh lands with no explicit `keep`: it must not re-seat focus on profile 1.
        page.apply_snapshot(profiles, vec![], None);
        assert_eq!(page.form.selected_id(), Some(&ProfId::Slot(2)));
    }

    #[test]
    fn a_wrong_current_pin_never_clears_a_lock() {
        let mut page = page(state(vec![profile(2, "Parent", true)]));
        page.state.target = 2;
        page.state.pin = "0000".into();
        page.state.pin_step = 1;
        page.state.clearing = true;
        // With no control registered the write is refused, which must fail CLOSED: a wrong
        // or uncheckable PIN leaves the lock exactly as it was.
        let (mut out, mut present) = fx();
        let mut fx = Effects::new(&mut out, MachineId::Instance(InstanceId(0)), &mut present);
        page.commit_pin_digits(&mut fx);
        assert!(page.state.profiles[0].tv_locked);
        assert_eq!(page.state.pin_step, 0);
        assert!(page.state.pin.is_empty());
        assert_eq!(page.state.pending, None, "an unspawned write shows no spinner");
    }

    #[test]
    fn a_mismatched_new_pin_changes_nothing_and_says_so() {
        let mut page = page(state(vec![profile(1, "Main", false)]));
        page.state.pin = "4822".into();
        page.state.pin_step = 3;
        page.state.pin_first = Some("4821".into());
        let (mut out, mut present) = fx();
        let mut fx = Effects::new(&mut out, MachineId::Instance(InstanceId(0)), &mut present);
        page.commit_pin_digits(&mut fx);
        assert_eq!(page.state.error, Some(control::WriteKind::PinMismatch));
        assert_eq!(page.state.pending, None);
    }

    #[test]
    fn set_tv_pin_raises_the_keyboard() {
        let mut page = page(state(vec![profile(1, "Main", false)]));
        let (mut out, mut present) = fx();
        let mut fx = Effects::new(&mut out, MachineId::Instance(InstanceId(0)), &mut present);
        page.activate(104, &mut fx);
        assert!(out.iter().any(|s| matches!(s.fx, Fx::Deliver(_, Delivery::Keyboard { up: true }))),
            "the LG sends no text edits until the page raises its keyboard");
        assert!(page.state.editing);
        assert_eq!(page.state.pin_step, 2);
    }

    #[test]
    fn a_locked_profile_editor_never_sends_pin_fields() {
        let mut page = page(state(vec![profile(2, "Parent", true)]));
        page.state.target = 2;
        page.state.editing_name = true;
        let edits = page.edits();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].name, "Parent");
        assert_eq!(edits[0].profile_index, 2);
    }

    /// A write lands on the worker (`control::save` → refresh → publish). The tick that sees
    /// the new generation must rebuild from it AND present a frame: reloading the form without
    /// damage left the old name/avatar on screen until the app restarted.
    #[test]
    fn a_worker_refresh_after_a_write_rebuilds_the_page_and_presents_it() {
        use plx_machine::machine::Tick;
        let _serial = plx_base::testlock::serial();
        // The snapshot is process-global: restore it on exit or later tests inherit this roster.
        let saved_profiles = control::profiles();
        let saved_avatars = control::avatars();
        let avatars = vec![
            control::AvatarView { id: "a".into(), display_name: "Alpha".into(), ..Default::default() },
            control::AvatarView { id: "b".into(), display_name: "Beta".into(), ..Default::default() },
        ];
        let mut page = page(state(vec![profile(1, "Main", false), profile(2, "Kids", false)]));
        page.state.avatars = avatars.clone();
        let mut renamed = profile(1, "Renamed", false);
        renamed.avatar_id = Some("b".into());
        control::publish_for_test(vec![renamed, profile(2, "Kids", false)], avatars);
        page.last_gen = control::generation().wrapping_sub(1);
        let (mut out, mut present) = fx();
        let mut fx = Effects::new(&mut out, MachineId::Instance(InstanceId(0)), &mut present);
        let c = super::super::test_support::cx(None);
        <ProfilesPage as Machine<InnerHost>>::step(&mut page, &ScreenEvent::Tick(Tick::default()), &c, &mut fx);
        assert_eq!(page.state.profiles[0].name, "Renamed", "the tick reloads the landed roster");
        assert_eq!(page.avatar_label(), "Beta", "the avatar row follows the landed roster too");
        assert!(present.page_damaged(), "the landed rename must present a frame, or the old name stays on screen");
        control::publish_for_test(saved_profiles, saved_avatars);
    }

    #[test]
    fn picking_the_checked_avatar_pops_without_a_write() {
        let mut picker = AvatarPickerPage {
            entry: EntryId(1),
            form: FormTable::page(crate::registry::BAND),
            last_gen: 0,
            server: 0,
            state: AvatarPickerState {
                slot: 1,
                profiles: vec![profile(1, "Main", false)],
                avatars: vec![
                    control::AvatarView { id: "a".into(), display_name: "A".into(), ..Default::default() },
                    control::AvatarView { id: "b".into(), display_name: "B".into(), ..Default::default() },
                ],
                checked: Some(0),
            },
        };
        picker.rebuild(None);
        assert_eq!(picker.form.selected_id(), Some(&AvId(0)),
            "the picker opens on the avatar the profile already wears");
        let (mut out, mut present) = fx();
        let mut fx = Effects::new(&mut out, MachineId::Instance(InstanceId(0)), &mut present);
        picker.activate(0, &mut fx); // AvId(0), already checked
        assert!(out.iter().any(|s| matches!(s.fx, Fx::Nav(NavOp::Pop))),
            "picking the current avatar just pops, like every other picker");
    }
}
