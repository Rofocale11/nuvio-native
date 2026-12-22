//! Nuvio collection folder-page model: one physically owned state machine, a single-flight
//! mailbox and per-source paging/error state.
//!
//! The folder route (`/nuvio/collections/{collection}/{folder}`) answers one source (`source=<i>`)
//! or the merged All tab (`source=all`, only when the collection enables it and has at least two
//! sources). The store starts no worker: its pump emits the next request as a
//! [`StoreJob::CollectionFolders`](crate::stores::StoreJob::CollectionFolders) that the app runner
//! executes off the frame thread, and the landing returns through the store gate. It reads no
//! registry: the server's client key arrives through [`ClientKeys`] captured by the host.
//!
//! `TABBED_GRID` loads the selected source (or the All tab) lazily. `ROWS` and `FOLLOW_LAYOUT`
//! load every source in order, so each row can show its own loading/error state without blanking
//! the folder. A source failure is isolated; paging appends de-duplicated by item identity.

use std::panic::catch_unwind;
use std::sync::Arc;

use plx_machine::job::{Job, Port};
use plx_machine::machine::{Addr, MachineId, RequestId};
use plx_plex::plex::{ClientKey, ClientKeys, ServerId};
use plx_plex::plex::nuvio::{CollectionFolderPage, CollectionFolderSourceMeta};
use crate::pms::{parse_item, PmsMovie};

const RETRY_FRAMES: u32 = 120;

/// The folder page's layout mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FolderViewMode {
    #[default]
    TabbedGrid,
    Rows,
    FollowLayout,
}

impl FolderViewMode {
    pub fn from_wire(raw: &str) -> Self {
        match raw.trim().to_ascii_uppercase().as_str() {
            "ROWS" => Self::Rows,
            "FOLLOW_LAYOUT" => Self::FollowLayout,
            _ => Self::TabbedGrid,
        }
    }
    pub fn is_rows(self) -> bool { matches!(self, Self::Rows | Self::FollowLayout) }
}

/// One selectable source: a source index, or the merged All tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FolderSelection {
    #[default]
    All,
    Source(usize),
}

impl FolderSelection {
    /// The shim route's `source` query value.
    pub fn wire(self) -> String {
        match self { Self::All => "all".into(), Self::Source(i) => i.to_string() }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FolderSourceStatus {
    #[default]
    Idle,
    Loading,
    Ready,
    Error,
}

/// One source's loaded page state (also used for the merged All tab).
#[derive(Clone, Default)]
pub struct FolderSourceState {
    pub label: String,
    pub provider: String,
    pub status: FolderSourceStatus,
    pub error: Option<String>,
    pub items: Vec<PmsMovie>,
    pub has_more: bool,
    pub page: u32,
    /// True after a `LoadMore` asked for this source's next page.
    pub want_more: bool,
}

impl FolderSourceState {
    fn from_meta(meta: &CollectionFolderSourceMeta) -> Self {
        Self {
            label: meta.label.clone(),
            provider: meta.provider.clone(),
            status: FolderSourceStatus::Idle,
            error: None,
            items: Vec::new(),
            has_more: false,
            page: 0,
            want_more: false,
        }
    }
}

/// The current folder page. Public fields are read by the screen through
/// [`CollectionFolderView`](crate::collection_folders::CollectionFolderView).
pub struct FolderPage {
    pub sid: ServerId,
    pub collection_id: String,
    pub folder_id: String,
    pub collection_title: String,
    pub folder_title: String,
    /// The folder's visible title (`hideTitle` may leave this empty while `folder_title` names it).
    pub visible_title: String,
    pub subtitle: String,
    pub cover_image_url: Option<String>,
    pub hero_backdrop_url: Option<String>,
    pub title_logo_url: Option<String>,
    pub cover_emoji: Option<String>,
    pub hide_title: bool,
    pub tile_shape: String,
    pub focus_gif_url: Option<String>,
    pub focus_gif_enabled: bool,
    pub hero_video_url: Option<String>,
    pub collection_backdrop_url: Option<String>,
    pub focus_glow_enabled: bool,
    pub view_mode: FolderViewMode,
    pub show_all_tab: bool,
    pub all_available: bool,
    pub selection: FolderSelection,
    selection_chosen: bool,
    pub sources: Vec<FolderSourceState>,
    /// The merged All tab's state.
    pub all: FolderSourceState,
    pub header_ready: bool,
    /// A fatal open/transport error that leaves the whole page unable to load.
    pub open_error: Option<String>,
    client_key: Option<ClientKey>,
}

impl FolderPage {
    fn loading(sid: ServerId, collection: String, folder: String, client_key: Option<ClientKey>) -> Self {
        Self {
            sid,
            collection_id: collection,
            folder_id: folder.clone(),
            collection_title: String::new(),
            folder_title: String::new(),
            visible_title: String::new(),
            subtitle: String::new(),
            cover_image_url: None,
            hero_backdrop_url: None,
            title_logo_url: None,
            cover_emoji: None,
            hide_title: false,
            tile_shape: "SQUARE".into(),
            focus_gif_url: None,
            focus_gif_enabled: true,
            hero_video_url: None,
            collection_backdrop_url: None,
            focus_glow_enabled: false,
            view_mode: FolderViewMode::TabbedGrid,
            show_all_tab: false,
            all_available: false,
            selection: FolderSelection::Source(0),
            selection_chosen: false,
            sources: Vec::new(),
            all: FolderSourceState::default(),
            header_ready: false,
            open_error: None,
            client_key,
        }
    }

    pub fn matches(&self, collection: &str, folder: &str) -> bool {
        self.collection_id == collection && self.folder_id == folder
    }

    pub fn active_state(&self) -> Option<&FolderSourceState> {
        match self.selection {
            FolderSelection::All => self.all_available.then_some(&self.all),
            FolderSelection::Source(i) => self.sources.get(i),
        }
    }

    pub fn state_for(&self, selection: FolderSelection) -> Option<&FolderSourceState> {
        match selection {
            FolderSelection::All => self.all_available.then_some(&self.all),
            FolderSelection::Source(i) => self.sources.get(i),
        }
    }

    pub fn items(&self) -> &[PmsMovie] {
        self.active_state().map_or(&[], |s| s.items.as_slice())
    }

    pub fn rows(&self) -> bool { self.view_mode.is_rows() }

    fn sync_sources(&mut self, metas: &[CollectionFolderSourceMeta]) {
        if self.sources.len() < metas.len() {
            for meta in metas.iter().skip(self.sources.len()) {
                self.sources.push(FolderSourceState::from_meta(meta));
            }
        }
        for (i, meta) in metas.iter().enumerate() {
            let Some(state) = self.sources.get_mut(i) else { continue };
            if !meta.label.is_empty() { state.label = meta.label.clone(); }
            if !meta.provider.is_empty() { state.provider = meta.provider.clone(); }
        }
        self.all_available = self.show_all_tab && self.sources.len() >= 2;
        if self.all_available && !self.selection_chosen && self.selection == FolderSelection::Source(0) {
            self.selection = FolderSelection::All;
        }
        if matches!(self.selection, FolderSelection::All) && !self.all_available {
            self.selection = FolderSelection::Source(0);
        }
        if let FolderSelection::Source(i) = self.selection {
            if i >= self.sources.len() && !self.sources.is_empty() {
                self.selection = FolderSelection::Source(0);
            }
        }
    }

    fn apply_header(&mut self, page: &CollectionFolderPage) {
        if !page.collection.id.is_empty() {
            self.collection_id = page.collection.id.clone();
        }
        if !page.collection.title.is_empty() {
            self.collection_title = page.collection.title.clone();
        }
        if !page.folder.id.is_empty() {
            self.folder_id = page.folder.id.clone();
        }
        if !page.folder.title.is_empty() {
            self.folder_title = page.folder.title.clone();
        }
        self.visible_title = if page.folder.hide_title { String::new() } else { self.folder_title.clone() };
        self.subtitle = if page.folder.hide_title { String::new() } else { self.collection_title.clone() };
        self.cover_image_url = page.folder.cover_image_url.clone().filter(|s| !s.trim().is_empty());
        self.hero_backdrop_url = page.folder.hero_backdrop_url.clone().filter(|s| !s.trim().is_empty());
        self.title_logo_url = page.folder.title_logo_url.clone().filter(|s| !s.trim().is_empty());
        self.cover_emoji = page.folder.cover_emoji.clone().filter(|s| !s.trim().is_empty());
        self.hide_title = page.folder.hide_title;
        if !page.folder.tile_shape.is_empty() {
            self.tile_shape = page.folder.tile_shape.clone();
        }
        self.focus_gif_url = page.folder.focus_gif_url.clone().filter(|s| !s.trim().is_empty());
        self.focus_gif_enabled = page.folder.focus_gif_enabled;
        self.hero_video_url = page.folder.hero_video_url.clone().filter(|s| !s.trim().is_empty());
        self.collection_backdrop_url = page.collection.backdrop_image_url.clone().filter(|s| !s.trim().is_empty());
        self.focus_glow_enabled = page.collection.focus_glow_enabled;
        let wire_mode = if !page.view_mode.is_empty() { &page.view_mode } else { &page.collection.view_mode };
        if !wire_mode.is_empty() {
            self.view_mode = FolderViewMode::from_wire(wire_mode);
        }
        self.show_all_tab = page.show_all_tab || page.collection.show_all_tab;
        self.header_ready = true;
    }
}

#[derive(Clone, Copy, Default)]
pub struct CollectionFolderView<'a> {
    current: Option<&'a FolderPage>,
    revision: u64,
}

impl<'a> CollectionFolderView<'a> {
    pub fn current(self) -> Option<&'a FolderPage> { self.current }
    pub fn revision(self) -> u64 { self.revision }
}

pub struct CollectionFolderState {
    current: Option<FolderPage>,
    generation: u32,
    revision: u64,
    retry_cd: u32,
    ledger: crate::viewledger::ViewLedger,
    stamp: crate::viewledger::Stamp,
    pub(crate) jobs: Vec<crate::stores::StoreJob>,
}

impl Default for CollectionFolderState {
    fn default() -> Self {
        Self { current: None, generation: 0, revision: 0, retry_cd: 0, ledger: Default::default(), stamp: 0, jobs: Vec::new() }
    }
}

impl CollectionFolderState {
    pub fn view(&self) -> CollectionFolderView<'_> {
        CollectionFolderView { current: self.current.as_ref(), revision: self.revision }
    }

    fn supersede(&mut self, adapter: &Arc<CollectionFolderAdapter>) {
        self.generation = self.generation.checked_add(1).expect("collection folder generation exhausted");
        adapter.fetch.clear();
        self.retry_cd = 0;
    }

    /// Join the owner's view-state publish order (`Stores::view_ledger`).
    pub(crate) fn share_ledger(&mut self, ledger: &crate::viewledger::ViewLedger) {
        self.ledger = ledger.clone();
    }

    /// Run one command. `keys` is the registry's answer as of this call.
    pub fn run(&mut self, adapter: &Arc<CollectionFolderAdapter>,
               cmd: crate::stores::collection_folders::CollectionFoldersCmd,
               keys: &ClientKeys) -> bool {
        let changed = self.run_cmd(adapter, cmd, keys);
        self.revision += u64::from(changed);
        changed
    }

    fn run_cmd(&mut self, adapter: &Arc<CollectionFolderAdapter>,
               cmd: crate::stores::collection_folders::CollectionFoldersCmd,
               keys: &ClientKeys) -> bool {
        use crate::stores::collection_folders::CollectionFoldersCmd;
        match cmd {
            CollectionFoldersCmd::Open { collection, folder } => {
                if let Some(page) = self.current.as_mut().filter(|p| p.matches(&collection, &folder)) {
                    // Re-opening the page already open keeps its rows (returning from Detail) and
                    // only retries a failed open/active source.
                    let retry = page.open_error.is_some()
                        || page.active_state().is_some_and(|s| s.status == FolderSourceStatus::Error);
                    if retry {
                        page.open_error = None;
                        for state in page.sources.iter_mut() {
                            if state.status == FolderSourceStatus::Error {
                                state.status = FolderSourceStatus::Idle;
                                state.error = None;
                            }
                        }
                        if page.all.status == FolderSourceStatus::Error {
                            page.all.status = FolderSourceStatus::Idle;
                            page.all.error = None;
                        }
                        self.retry_cd = 0;
                    }
                    return retry;
                }
                self.supersede(adapter);
                let sid = keys.current();
                self.current = Some(FolderPage::loading(sid, collection, folder, keys.key(sid)));
                true
            }
            CollectionFoldersCmd::Reload => {
                let Some(page) = self.current.as_ref() else { return false };
                let (sid, collection, folder, selection, chosen, client_key) = (
                    page.sid,
                    page.collection_id.clone(),
                    page.folder_id.clone(),
                    page.selection,
                    page.selection_chosen,
                    page.client_key.clone(),
                );
                self.supersede(adapter);
                let mut fresh = FolderPage::loading(sid, collection, folder, client_key);
                fresh.selection = selection;
                fresh.selection_chosen = chosen;
                self.current = Some(fresh);
                true
            }
            CollectionFoldersCmd::SelectSource(selection) => {
                let Some(page) = self.current.as_mut() else { return false };
                if page.selection == selection || page.open_error.is_some() { return false; }
                if matches!(selection, FolderSelection::All) && !page.all_available { return false; }
                if let FolderSelection::Source(i) = selection {
                    if i >= page.sources.len() && !page.sources.is_empty() { return false; }
                }
                page.selection = selection;
                page.selection_chosen = true;
                if let Some(state) = match selection {
                    FolderSelection::All => Some(&mut page.all),
                    FolderSelection::Source(i) => page.sources.get_mut(i),
                } {
                    if state.status == FolderSourceStatus::Error {
                        // Selecting a failed tab retries it.
                        state.status = FolderSourceStatus::Idle;
                        state.error = None;
                        state.want_more = false;
                        self.retry_cd = 0;
                    }
                }
                true
            }
            CollectionFoldersCmd::LoadMore { source } => {
                let Some(page) = self.current.as_mut() else { return false };
                if page.open_error.is_some() { return false; }
                let mut changed = false;
                if let Some(i) = source {
                    if let Some(state) = page.sources.get_mut(i) {
                        if state.status == FolderSourceStatus::Ready && state.has_more && !state.want_more {
                            state.want_more = true;
                            changed = true;
                        }
                    }
                } else if page.rows() {
                    for state in page.sources.iter_mut() {
                        if state.status == FolderSourceStatus::Ready && state.has_more && !state.want_more {
                            state.want_more = true;
                            changed = true;
                        }
                    }
                } else {
                    let sel = page.selection;
                    if matches!(sel, FolderSelection::All) && !page.all_available {
                        return false;
                    }
                    let state = match sel {
                        FolderSelection::All => Some(&mut page.all),
                        FolderSelection::Source(i) => page.sources.get_mut(i),
                    };
                    if let Some(state) = state {
                        if state.status == FolderSourceStatus::Ready && state.has_more && !state.want_more {
                            state.want_more = true;
                            changed = true;
                        }
                    }
                }
                changed
            }
            CollectionFoldersCmd::Retry => {
                let Some(page) = self.current.as_mut() else { return false };
                if page.open_error.is_some() {
                    page.open_error = None;
                    page.header_ready = false;
                    page.sources.clear();
                    page.all = FolderSourceState::default();
                    page.selection = FolderSelection::Source(0);
                    page.selection_chosen = false;
                    self.retry_cd = 0;
                    return true;
                }
                let mut changed = false;
                for state in page.sources.iter_mut() {
                    if state.status == FolderSourceStatus::Error {
                        state.status = FolderSourceStatus::Idle;
                        state.error = None;
                        state.want_more = false;
                        changed = true;
                    }
                }
                if page.all.status == FolderSourceStatus::Error {
                    page.all.status = FolderSourceStatus::Idle;
                    page.all.error = None;
                    page.all.want_more = false;
                    changed = true;
                }
                if changed { self.retry_cd = 0; }
                changed
            }
            CollectionFoldersCmd::Close | CollectionFoldersCmd::Reset => {
                self.supersede(adapter);
                self.current.take().is_some()
            }
            CollectionFoldersCmd::ApplyView { at, edit } => {
                if let crate::viewstate::ViewEdit::LeftDeck = edit { return false; }
                let Some(page) = self.current.as_mut() else { return false };
                let mut hit = false;
                let mut apply = |items: &mut Vec<PmsMovie>| {
                    for item in items.iter_mut() {
                        if at.covers(item) && edit.changes(item) {
                            edit.apply(item);
                            hit = true;
                        }
                    }
                };
                apply(&mut page.all.items);
                for state in page.sources.iter_mut() {
                    apply(&mut state.items);
                }
                hit
            }
        }
    }

    fn refresh_if_client_changed(&mut self, adapter: &Arc<CollectionFolderAdapter>, keys: &ClientKeys) -> bool {
        let Some((sid, collection, folder, selection, chosen, view_mode)) = self.current.as_ref().and_then(|page| {
            (keys.key(page.sid) != page.client_key).then(|| {
                (page.sid, page.collection_id.clone(), page.folder_id.clone(), page.selection, page.selection_chosen, page.view_mode)
            })
        }) else { return false };
        let now = keys.key(sid);
        self.supersede(adapter);
        let mut fresh = FolderPage::loading(sid, collection, folder, now);
        fresh.selection = selection;
        fresh.selection_chosen = chosen;
        fresh.view_mode = view_mode;
        self.current = Some(fresh);
        self.revision += 1;
        true
    }

    pub fn pump_with_gate(&mut self, adapter: &Arc<CollectionFolderAdapter>,
                          gate: &plx_machine::landgate::Gate, keys: &ClientKeys) -> bool {
        let mut changed = self.refresh_if_client_changed(adapter, keys);
        if self.retry_cd > 0 { self.retry_cd -= 1; }
        let mail = crate::stores::take_landing_owed(
            gate, crate::stores::StoreId::CollectionFolders,
            || adapter.fetch.busy(), || adapter.fetch.take_current(|m| m.gen),
        );
        if let Some(mail) = mail {
            if mail.gen == self.generation {
                changed |= self.apply(mail.request, mail.result);
            }
        }
        if adapter.fetch.take_refused(self.generation) {
            self.retry_cd = RETRY_FRAMES;
        }
        changed |= self.maybe_spawn(adapter, keys);
        if changed { self.revision += 1; }
        changed
    }

    fn next_work(&self) -> Option<(FolderSelection, u32)> {
        let page = self.current.as_ref()?;
        if page.open_error.is_some() { return None; }
        if !page.header_ready {
            if page.sources.is_empty() {
                return Some((FolderSelection::Source(0), 1));
            }
            let first = &page.sources[0];
            return match first.status {
                FolderSourceStatus::Idle => Some((FolderSelection::Source(0), 1)),
                FolderSourceStatus::Ready if first.want_more && first.has_more => {
                    Some((FolderSelection::Source(0), first.page + 1))
                }
                _ => None,
            };
        }
        if page.rows() {
            for (i, state) in page.sources.iter().enumerate() {
                match state.status {
                    FolderSourceStatus::Idle => return Some((FolderSelection::Source(i), 1)),
                    FolderSourceStatus::Ready if state.want_more && state.has_more => {
                        return Some((FolderSelection::Source(i), state.page + 1));
                    }
                    _ => {}
                }
            }
            return None;
        }
        let sel = page.selection;
        if matches!(sel, FolderSelection::All) && !page.all_available { return None; }
        let state = page.state_for(sel)?;
        match state.status {
            FolderSourceStatus::Idle => Some((sel, 1)),
            FolderSourceStatus::Ready if state.want_more && state.has_more => Some((sel, state.page + 1)),
            _ => None,
        }
    }

    /// Claim the next work and emit its job. Returns whether it changed the page (a missing
    /// client turns the open or that source into an error).
    fn maybe_spawn(&mut self, adapter: &Arc<CollectionFolderAdapter>, keys: &ClientKeys) -> bool {
        if adapter.fetch.busy() || self.retry_cd > 0 { return false; }
        let Some((selection, page_num)) = self.next_work() else { return false };
        let Some(page) = self.current.as_ref() else { return false };
        let sid = page.sid;
        let Some(key) = keys.key(sid) else {
            self.retry_cd = RETRY_FRAMES;
            let mut changed = false;
            if let Some(page) = self.current.as_mut() {
                if !page.header_ready && page.sources.is_empty() {
                    page.open_error = Some("Could not load folder".into());
                    changed = true;
                } else if let Some(state) = match selection {
                    FolderSelection::All => Some(&mut page.all),
                    FolderSelection::Source(i) => page.sources.get_mut(i),
                } {
                    state.status = FolderSourceStatus::Error;
                    state.error = Some("Could not load folder".into());
                    state.want_more = false;
                    changed = true;
                }
            }
            return changed;
        };
        let collection = page.collection_id.clone();
        let folder = page.folder_id.clone();
        if let Some(page) = self.current.as_mut() {
            match selection {
                FolderSelection::All => {
                    page.all.status = FolderSourceStatus::Loading;
                    page.all.want_more = false;
                    page.all.error = None;
                }
                FolderSelection::Source(i) => {
                    if let Some(state) = page.sources.get_mut(i) {
                        state.status = FolderSourceStatus::Loading;
                        state.want_more = false;
                        state.error = None;
                    }
                }
            }
        }
        let generation = self.generation;
        self.stamp = self.ledger.stamp();
        adapter.fetch.claim(generation);
        self.jobs.push(crate::stores::StoreJob::CollectionFolders(
            Job {
                addr: folder_addr(generation),
                req: CollectionFolderReq { sid, key, collection, folder, selection, page: page_num },
            },
            CollectionFolderPort::of(adapter),
        ));
        false
    }

    fn apply(&mut self, request: RequestInfo, result: Result<CollectionFolderPage, String>) -> bool {
        let Some(page) = self.current.as_mut() else { return false };
        match result {
            Err(error) => {
                if !page.header_ready && page.sources.is_empty() {
                    page.open_error = Some(error);
                } else {
                    let state = match request.selection {
                        FolderSelection::All => Some(&mut page.all),
                        FolderSelection::Source(i) => page.sources.get_mut(i),
                    };
                    if let Some(state) = state {
                        state.status = FolderSourceStatus::Error;
                        state.error = Some(error);
                        state.has_more = false;
                        state.want_more = false;
                    }
                }
            }
            Ok(response) => {
                page.apply_header(&response);
                page.sync_sources(&response.sources);
                let mut items: Vec<PmsMovie> = response.metadata.iter()
                    .filter(|row| crate::pms::listable(&row.kind))
                    .map(|row| parse_item(row, page.sid))
                    .collect();
                // The read describes the server from when it was issued: edits published since
                // are made again on its rows (`crate::viewledger`).
                self.ledger.patch(self.stamp, items.iter_mut());
                match request.selection {
                    FolderSelection::All => {
                        // The All tab answers the full merged prefix through `page`, de-duplicated
                        // by the shim; replace to keep the round-robin order and avoid repeats.
                        page.all.items = dedup(items);
                        page.all.page = request.page;
                        page.all.has_more = response.has_more && response.error.is_none();
                        page.all.status = if let Some(error) = response.error {
                            page.all.error = Some(error);
                            FolderSourceStatus::Error
                        } else {
                            page.all.error = None;
                            FolderSourceStatus::Ready
                        };
                        page.all.want_more = false;
                        if page.all.label.is_empty() { page.all.label = "All".into(); }
                    }
                    FolderSelection::Source(index) => {
                        if index >= page.sources.len() {
                            // A synthetic reply without a sources list: make the slot exist.
                            while page.sources.len() <= index {
                                page.sources.push(FolderSourceState::default());
                            }
                        }
                        if let Some(state) = page.sources.get_mut(index) {
                            append_dedup(&mut state.items, items);
                            state.page = request.page;
                            state.has_more = response.has_more && response.error.is_none();
                            state.status = if let Some(error) = response.error {
                                state.error = Some(error);
                                FolderSourceStatus::Error
                            } else {
                                state.error = None;
                                FolderSourceStatus::Ready
                            };
                            state.want_more = false;
                        }
                    }
                }
            }
        }
        true
    }

    /// Test support: install a page directly.
    #[cfg(any(test, feature = "test-support"))]
    pub fn install_for_test(&mut self, collection: &str, folder: &str, edit: impl FnOnce(&mut FolderPage)) {
        let mut page = FolderPage::loading(ServerId::UNSET, collection.into(), folder.into(), None);
        page.header_ready = true;
        edit(&mut page);
        self.current = Some(page);
        self.revision += 1;
    }
}

fn dedup(items: Vec<PmsMovie>) -> Vec<PmsMovie> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if !out.iter().any(|existing: &PmsMovie| item_identity(existing) == item_identity(&item)) {
            out.push(item);
        }
    }
    out
}

fn append_dedup(existing: &mut Vec<PmsMovie>, items: Vec<PmsMovie>) {
    for item in items {
        if !existing.iter().any(|e| item_identity(e) == item_identity(&item)) {
            existing.push(item);
        }
    }
}

/// The paging de-duplication identity: the same `kind:ratingKey` pair the shim interns for one
/// `type:id` preview.
pub fn item_identity(item: &PmsMovie) -> (i32, &str) {
    (item.kind, item.rk.as_str())
}

#[derive(Clone, Debug, PartialEq)]
pub struct RequestInfo {
    pub selection: FolderSelection,
    pub page: u32,
}

/// One request the store's pump emits.
#[derive(Clone, Debug, PartialEq)]
pub struct CollectionFolderReq {
    sid: ServerId,
    key: ClientKey,
    collection: String,
    folder: String,
    selection: FolderSelection,
    page: u32,
}

impl CollectionFolderReq {
    pub fn server(&self) -> (ServerId, ClientKey) { (self.sid, self.key) }
}

pub struct CollectionFolderAnswer {
    info: RequestInfo,
    result: Result<CollectionFolderPage, String>,
}

#[derive(Clone)]
pub struct CollectionFolderPort(Arc<CollectionFolderAdapter>);

impl CollectionFolderPort {
    pub(crate) fn of(adapter: &Arc<CollectionFolderAdapter>) -> Self { Self(Arc::clone(adapter)) }
}

impl PartialEq for CollectionFolderPort {
    fn eq(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
}

impl std::fmt::Debug for CollectionFolderPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CollectionFolderPort({:p})", Arc::as_ptr(&self.0))
    }
}

impl Port<CollectionFolderAnswer> for CollectionFolderPort {
    fn done(&self, addr: Addr, out: CollectionFolderAnswer) {
        self.0.land(addr.req.0, out.info, out.result);
    }
    fn refused(&self, addr: Addr) {
        self.0.fetch.refuse_for(addr.req.0);
    }
}

fn folder_addr(generation: u32) -> Addr {
    Addr { to: MachineId::Store(crate::stores::StoreId::CollectionFolders.ord()), req: RequestId(generation) }
}

struct Mail {
    gen: u32,
    request: RequestInfo,
    result: Result<CollectionFolderPage, String>,
}

#[derive(Default)]
pub struct CollectionFolderAdapter {
    fetch: crate::stores::Fetch<Mail>,
}

impl CollectionFolderAdapter {
    fn land(&self, generation: u32, request: RequestInfo, result: Result<CollectionFolderPage, String>) {
        self.fetch.post(Mail { gen: generation, request, result }, |old| old.gen < generation);
    }
}

pub fn finish_collection_folder_job(
    port: &CollectionFolderPort,
    addr: Addr,
    client: &'static plx_plex::plex::Client,
    req: CollectionFolderReq,
) {
    let info = RequestInfo { selection: req.selection, page: req.page };
    let result = catch_unwind(|| {
        let source = req.selection.wire();
        client.nuvio_collection_folder(&req.collection, &req.folder, &source, req.page)
            .ok_or_else(|| "Could not load folder".to_string())
    })
    .unwrap_or_else(|_| Err("Could not load folder".into()));
    port.done(addr, CollectionFolderAnswer { info, result });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stores::collection_folders::CollectionFoldersCmd;
    use crate::viewstate::{ViewAt, ViewEdit};
    use plx_plex::plex::nuvio::{CollectionFolderCollection, CollectionFolderInfo};
    use plx_plex::plex::Metadata;

    fn keyed(_collection: &str, _folder: &str) -> ClientKeys {
        ClientKeys::from_keys([(ServerId::UNSET, ClientKey { instance: 1, token: 1, grant: 1 })])
    }

    fn meta(index: usize, label: &str) -> CollectionFolderSourceMeta {
        CollectionFolderSourceMeta {
            index,
            provider: "addon".into(),
            label: label.into(),
            state: "ready".into(),
            ..Default::default()
        }
    }

    fn row(rk: &str, title: &str, watched: bool) -> Metadata {
        Metadata {
            kind: "movie".into(),
            rating_key: rk.into(),
            title: title.into(),
            view_count: i64::from(watched),
            ..Default::default()
        }
    }

    fn answer(
        collection: &str,
        folder: &str,
        view_mode: FolderViewMode,
        titles: &[(&str, &str)],
        sources: Vec<CollectionFolderSourceMeta>,
        has_more: bool,
        error: Option<&str>,
    ) -> CollectionFolderPage {
        CollectionFolderPage {
            view_mode: match view_mode {
                FolderViewMode::TabbedGrid => "TABBED_GRID",
                FolderViewMode::Rows => "ROWS",
                FolderViewMode::FollowLayout => "FOLLOW_LAYOUT",
            }.into(),
            show_all_tab: sources.len() >= 2,
            page: 1,
            has_more,
            error: error.map(str::to_string),
            merged: false,
            metadata: titles.iter().map(|(rk, title)| row(rk, title, false)).collect(),
            folder: CollectionFolderInfo {
                id: folder.into(), title: "Folder".into(), ..Default::default()
            },
            collection: CollectionFolderCollection {
                id: collection.into(), title: "Collection".into(),
                show_all_tab: sources.len() >= 2, view_mode: match view_mode {
                    FolderViewMode::TabbedGrid => "TABBED_GRID",
                    FolderViewMode::Rows => "ROWS",
                    FolderViewMode::FollowLayout => "FOLLOW_LAYOUT",
                }.into(), ..Default::default()
            },
            sources,
        }
    }

    fn pump(
        state: &mut CollectionFolderState,
        adapter: &Arc<CollectionFolderAdapter>,
        keys: &ClientKeys,
    ) -> bool {
        state.pump_with_gate(adapter, &plx_machine::landgate::Gate::default(), keys)
    }

    /// Pulls the requested selection/page out of the next emitted job without consuming the job's
    /// port; the tests use the default adapter directly for landings.
    fn next_job(state: &mut CollectionFolderState) -> (FolderSelection, u32) {
        let job = state.jobs.remove(0);
        let crate::stores::StoreJob::CollectionFolders(job, _) = job else { panic!("expected folder job") };
        (job.req.selection, job.req.page)
    }

    #[test]
    fn tabbed_open_defaults_to_all_then_loads_sources_and_merges_paging() {
        let adapter = Arc::new(CollectionFolderAdapter::default());
        let keys = keyed("c1", "f1");
        let mut state = CollectionFolderState::default();
        assert!(state.run(&adapter, CollectionFoldersCmd::Open {
            collection: "c1".into(), folder: "f1".into() }, &keys));
        assert!(!pump(&mut state, &adapter, &keys), "the first pump claims and spawns");
        let (first, page) = next_job(&mut state);
        assert_eq!((first, page), (FolderSelection::Source(0), 1), "header probe reads source 0");
        let generation = state.generation;
        let revision = state.view().revision();

        adapter.land(generation, RequestInfo { selection: first, page }, Ok(answer(
            "c1", "f1", FolderViewMode::TabbedGrid, &[("a0", "A0")],
            vec![meta(0, "A"), meta(1, "B")], true, None)));
        assert!(pump(&mut state, &adapter, &keys));
        assert!(state.view().revision() > revision, "a landed page bumps the view revision");
        let page = state.view().current().unwrap();
        assert!(page.header_ready);
        assert!(page.all_available);
        assert_eq!(page.selection, FolderSelection::All, "two sources and showAll default to All");
        assert_eq!(page.sources.len(), 2);
        assert_eq!(page.sources[0].items.len(), 1);

        assert!(!pump(&mut state, &adapter, &keys));
        let (selection, page_num) = next_job(&mut state);
        assert_eq!((selection, page_num), (FolderSelection::All, 1));

        adapter.land(generation, RequestInfo { selection: FolderSelection::All, page: 1 },
            Ok(CollectionFolderPage {
                page: 1, merged: true, has_more: true,
                metadata: vec![row("a0", "A0", false), row("b0", "B0", false), row("a1", "A1", false)],
                ..answer("c1", "f1", FolderViewMode::TabbedGrid, &[],
                    vec![meta(0, "A"), meta(1, "B")], true, None)
            }));
        assert!(pump(&mut state, &adapter, &keys));
        let page = state.view().current().unwrap();
        assert_eq!(page.all.items.iter().map(|m| m.rk.as_str()).collect::<Vec<_>>(), ["a0", "b0", "a1"]);

        assert!(state.run(&adapter, CollectionFoldersCmd::LoadMore { source: None }, &keys));
        assert!(!pump(&mut state, &adapter, &keys));
        let (selection, page_num) = next_job(&mut state);
        assert_eq!((selection, page_num), (FolderSelection::All, 2));
        adapter.land(generation, RequestInfo { selection: FolderSelection::All, page: 2 },
            Ok(CollectionFolderPage {
                page: 2, merged: true, has_more: false,
                metadata: vec![row("a0", "A0", false), row("b0", "B0", false), row("a1", "A1", false),
                    row("b2", "B2", false), row("a0", "A0", false)],
                ..answer("c1", "f1", FolderViewMode::TabbedGrid, &[],
                    vec![meta(0, "A"), meta(1, "B")], false, None)
            }));
        assert!(pump(&mut state, &adapter, &keys));
        let page = state.view().current().unwrap();
        assert_eq!(page.all.items.iter().map(|m| m.rk.as_str()).collect::<Vec<_>>(),
            ["a0", "b0", "a1", "b2"], "All replaces with the merged prefix and dedups its identities");

        assert!(state.run(&adapter, CollectionFoldersCmd::SelectSource(FolderSelection::Source(1)), &keys));
        assert!(!pump(&mut state, &adapter, &keys));
        let (selection, page_num) = next_job(&mut state);
        assert_eq!((selection, page_num), (FolderSelection::Source(1), 1));
        adapter.land(generation, RequestInfo { selection, page: page_num },
            Ok(answer("c1", "f1", FolderViewMode::TabbedGrid,
                &[("b0", "B0"), ("b1", "B1")], vec![meta(0, "A"), meta(1, "B")], false, None)));
        assert!(pump(&mut state, &adapter, &keys));
        let page = state.view().current().unwrap();
        assert_eq!(page.selection, FolderSelection::Source(1));
        assert_eq!(page.sources[1].items.iter().map(|m| m.rk.as_str()).collect::<Vec<_>>(), ["b0", "b1"]);
    }

    #[test]
    fn reload_rebuilds_the_open_page_and_keeps_the_chosen_tab() {
        let adapter = Arc::new(CollectionFolderAdapter::default());
        let keys = keyed("c1", "f1");
        let mut state = CollectionFolderState::default();
        state.run(&adapter, CollectionFoldersCmd::Open { collection: "c1".into(), folder: "f1".into() }, &keys);
        pump(&mut state, &adapter, &keys);
        let (first, first_page) = next_job(&mut state);
        let generation = state.generation;
        adapter.land(generation, RequestInfo { selection: first, page: first_page }, Ok(answer(
            "c1", "f1", FolderViewMode::TabbedGrid, &[("a0", "A0")],
            vec![meta(0, "A"), meta(1, "B")], false, None)));
        assert!(pump(&mut state, &adapter, &keys));
        let _ = next_job(&mut state); // the header's follow-up job the runner would have drained
        assert!(state.run(&adapter, CollectionFoldersCmd::SelectSource(FolderSelection::Source(1)), &keys));
        assert!(state.view().current().unwrap().selection_chosen);

        let revision = state.view().revision();
        assert!(state.run(&adapter, CollectionFoldersCmd::Reload, &keys));
        let page = state.view().current().unwrap();
        assert!(!page.header_ready, "reload clears the old page for a fresh read");
        assert!(page.sources.is_empty());
        assert_eq!(page.selection, FolderSelection::Source(1), "the chosen tab survives the reload");
        assert!(state.generation > generation);
        assert!(state.view().revision() > revision);

        // A stale landing from the superseded generation is dropped, and the fresh header probe
        // runs again before the chosen source is fetched.
        let stale_generation = generation;
        adapter.land(stale_generation, RequestInfo { selection: first, page: first_page }, Ok(answer(
            "c1", "f1", FolderViewMode::TabbedGrid, &[("old", "Old")],
            vec![meta(0, "A")], false, None)));
        assert!(!pump(&mut state, &adapter, &keys));
        let (fresh_selection, fresh_page) = next_job(&mut state);
        assert_eq!((fresh_selection, fresh_page), (FolderSelection::Source(0), 1));

        // Reload with no open page is a no-op.
        let mut empty = CollectionFolderState::default();
        assert!(!empty.run(&adapter, CollectionFoldersCmd::Reload, &keys));
    }

    #[test]
    fn rows_load_each_source_in_order_and_a_failed_row_isolates_and_retries() {
        let adapter = Arc::new(CollectionFolderAdapter::default());
        let keys = keyed("c1", "f1");
        let mut state = CollectionFolderState::default();
        state.run(&adapter, CollectionFoldersCmd::Open { collection: "c1".into(), folder: "f1".into() }, &keys);
        pump(&mut state, &adapter, &keys);
        let (first, page) = next_job(&mut state);
        assert_eq!((first, page), (FolderSelection::Source(0), 1));
        let generation = state.generation;
        adapter.land(generation, RequestInfo { selection: first, page }, Ok(answer(
            "c1", "f1", FolderViewMode::Rows, &[("a0", "A0")],
            vec![meta(0, "A"), meta(1, "B")], false, None)));
        assert!(pump(&mut state, &adapter, &keys));
        assert!(!pump(&mut state, &adapter, &keys), "rows asks for the next source on the next pump");
        let (selection, page_num) = next_job(&mut state);
        assert_eq!((selection, page_num), (FolderSelection::Source(1), 1));

        adapter.land(generation, RequestInfo { selection, page: page_num }, Err("boom".into()));
        assert!(pump(&mut state, &adapter, &keys));
        let page = state.view().current().unwrap();
        assert_eq!(page.sources[0].status, FolderSourceStatus::Ready);
        assert_eq!(page.sources[1].status, FolderSourceStatus::Error);
        assert!(page.open_error.is_none(), "one failed row never blanks the folder");
        assert_eq!(page.sources[0].items.len(), 1);

        assert!(state.run(&adapter, CollectionFoldersCmd::Retry, &keys));
        assert!(!pump(&mut state, &adapter, &keys));
        let (selection, page_num) = next_job(&mut state);
        assert_eq!((selection, page_num), (FolderSelection::Source(1), 1));
        adapter.land(generation, RequestInfo { selection, page: page_num }, Ok(answer(
            "c1", "f1", FolderViewMode::Rows, &[("b0", "B0")],
            vec![meta(0, "A"), meta(1, "B")], false, None)));
        assert!(pump(&mut state, &adapter, &keys));
        let page = state.view().current().unwrap();
        assert_eq!(page.sources[1].status, FolderSourceStatus::Ready);
        assert_eq!(page.sources[1].items.iter().map(|m| m.rk.as_str()).collect::<Vec<_>>(), ["b0"]);
    }

    #[test]
    fn an_edit_updates_every_copy_in_place_and_survives_a_read_that_overtook_it() {
        let adapter = Arc::new(CollectionFolderAdapter::default());
        let ledger = crate::viewledger::ViewLedger::default();
        let mut state = CollectionFolderState::default();
        state.share_ledger(&ledger);
        let keys = keyed("c1", "f1");
        state.run(&adapter, CollectionFoldersCmd::Open { collection: "c1".into(), folder: "f1".into() }, &keys);
        pump(&mut state, &adapter, &keys);
        let (first, page) = next_job(&mut state);
        let generation = state.generation;

        let at = ViewAt::leaf(ServerId::UNSET, "a0");
        ledger.record(&at, ViewEdit::Watched(true));
        adapter.land(generation, RequestInfo { selection: first, page }, Ok(CollectionFolderPage {
            page: 1, metadata: vec![row("a0", "A0", false)],
            ..answer("c1", "f1", FolderViewMode::TabbedGrid, &[],
                vec![meta(0, "A"), meta(1, "B")], false, None)
        }));
        assert!(pump(&mut state, &adapter, &keys));
        let page = state.view().current().unwrap();
        assert!(page.sources[0].items[0].watched, "the read issued before the edit replays it");

        // A direct edit reaches the merged All copy and every source copy.
        state.install_for_test("c1", "f1", |page| {
            page.all_available = true;
            page.all.items = vec![PmsMovie { rk: "x".into(), unwatched: true, ..Default::default() }];
            page.sources = vec![FolderSourceState {
                items: vec![PmsMovie { rk: "x".into(), unwatched: true, ..Default::default() }],
                ..Default::default()
            }];
        });
        assert!(state.run(&adapter, CollectionFoldersCmd::ApplyView {
            at: ViewAt::leaf(ServerId::UNSET, "x"), edit: ViewEdit::Watched(true) }, &keys));
        let page = state.view().current().unwrap();
        assert!(page.all.items[0].watched);
        assert!(page.sources[0].items[0].watched);
        assert!(!state.run(&adapter, CollectionFoldersCmd::ApplyView {
            at: ViewAt::leaf(ServerId::UNSET, "x"), edit: ViewEdit::LeftDeck }, &keys));
        assert!(!state.run(&adapter, CollectionFoldersCmd::ApplyView {
            at: ViewAt::leaf(ServerId::UNSET, "missing"), edit: ViewEdit::Watched(true) }, &keys));
    }
}
