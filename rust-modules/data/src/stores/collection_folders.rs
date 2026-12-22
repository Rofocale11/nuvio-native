//! Physically owned Nuvio collection-folder model and its landing adapter. Shape follows
//! `stores/collection.rs`; the model and reasoning live in `crate::collection_folders`.
//!
//! Its jobs are `Admission::Direct` (never on the replay tape), and land through
//! [`take_landing_owed`](super::take_landing_owed), the dump-mode-aware take.

use crate::collection_folders::{
    CollectionFolderAdapter, CollectionFolderPort, CollectionFolderState, CollectionFolderView,
    FolderSelection,
};
use plx_machine::machine::{Cx, Effects, Handled, Host, Machine};
use plx_plex::plex::ClientKeys;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use super::StoreEv;

#[derive(Clone, Debug)]
pub enum CollectionFoldersCmd {
    Open { collection: String, folder: String },
    /// Re-read the open page (collections changed): resets the fetch and keeps the chosen tab.
    Reload,
    SelectSource(FolderSelection),
    LoadMore { source: Option<usize> },
    Retry,
    Close,
    Reset,
    ApplyView { at: crate::viewstate::ViewAt, edit: crate::viewstate::ViewEdit },
}

pub struct CollectionFolderStore {
    state: CollectionFolderState,
    adapter: Arc<CollectionFolderAdapter>,
    notice_gen: AtomicU32,
    notice_dirty: AtomicBool,
}

impl Default for CollectionFolderStore {
    fn default() -> Self {
        Self {
            state: Default::default(),
            adapter: Arc::new(Default::default()),
            notice_gen: AtomicU32::new(0),
            notice_dirty: AtomicBool::new(false),
        }
    }
}

impl CollectionFolderStore {
    pub(crate) fn share_ledger(&mut self, ledger: &crate::viewledger::ViewLedger) {
        self.state.share_ledger(ledger);
    }

    fn bump(&self) {
        self.notice_dirty.store(true, Ordering::Relaxed);
        self.notice_gen.fetch_add(1, Ordering::Relaxed);
    }
    pub fn gen(&self) -> u32 { self.notice_gen.load(Ordering::Relaxed) }
    pub fn take_notice(&self) -> Option<u32> {
        self.notice_dirty.swap(false, Ordering::Relaxed).then(|| self.gen())
    }
    pub fn view(&self) -> CollectionFolderView<'_> { self.state.view() }

    /// The item rows this page holds (for view-state read-back).
    pub fn held_keys(&self, collection: &str, folder: &str) -> super::HeldKeys {
        let mut keys = super::HeldKeys::new();
        let Some(page) = self.state.view().current().filter(|p| p.matches(collection, folder)) else {
            return keys;
        };
        for item in page.all.items.iter().chain(page.sources.iter().flat_map(|s| s.items.iter())) {
            super::push_held(&mut keys, item.sid, &item.rk);
        }
        keys
    }

    pub fn run(&mut self, cmd: CollectionFoldersCmd, keys: &ClientKeys) -> bool {
        if matches!(cmd, CollectionFoldersCmd::Reset) {
            self.adapter = Arc::new(Default::default());
        }
        let changed = self.state.run(&self.adapter, cmd, keys);
        if changed { self.bump(); }
        changed
    }

    pub fn run_local(&mut self, cmd: CollectionFoldersCmd) -> bool {
        self.run(cmd, &ClientKeys::default())
    }

    pub fn pump(&mut self, gate: &plx_machine::landgate::Gate, keys: &ClientKeys) -> bool {
        let changed = self.state.pump_with_gate(&self.adapter, gate, keys);
        if changed { self.bump(); }
        changed
    }

    #[must_use]
    pub fn take_jobs(&mut self) -> Vec<super::StoreJob> {
        std::mem::take(&mut self.state.jobs)
    }

    pub fn has_jobs(&self) -> bool { !self.state.jobs.is_empty() }

    pub fn port(&self) -> CollectionFolderPort { CollectionFolderPort::of(&self.adapter) }

    #[cfg(any(test, feature = "test-support"))]
    pub fn install_for_test(&mut self, collection: &str, folder: &str, edit: impl FnOnce(&mut crate::collection_folders::FolderPage)) {
        self.state.install_for_test(collection, folder, edit);
        self.bump();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn adapter_for_test(&self) -> Arc<CollectionFolderAdapter> { Arc::clone(&self.adapter) }
}

impl<H: Host> Machine<H> for CollectionFolderStore {
    type Ev = StoreEv<CollectionFoldersCmd>;
    fn step(&mut self, ev: &Self::Ev, _cx: &Cx<'_, H>, _fx: &mut Effects<'_, H>) -> Handled {
        let keys = ClientKeys::default();
        match ev {
            StoreEv::Cmd(cmd) => { self.run(cmd.clone(), &keys); }
            StoreEv::Pump { .. } => { self.pump(&plx_machine::landgate::Gate::default(), &keys); }
        }
        Handled::Yes
    }
}
