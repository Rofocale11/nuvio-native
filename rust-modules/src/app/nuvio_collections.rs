//! App-side registration of the Nuvio collections manager/editor control.
//!
//! The screens crate may not name `pmsshim`; this fork-owned module implements the
//! `plx_plex::plex::nuvio_collections::CollectionsControl` trait over the running shim. All
//! methods run on control/refresh workers, never on the frame thread.

use std::sync::Arc;

use plx_plex::plex::nuvio_collections::{
    CollectionsControl, CollectionsSnapshot, LookupRow,
};
use plx_pmsshim::shim_pms::Shim;
use serde_json::Value;

struct Ctl {
    shim: Arc<Shim>,
}

impl CollectionsControl for Ctl {
    fn snapshot(&self) -> CollectionsSnapshot {
        let value = self.shim.collections_manager_snapshot();
        serde_json::from_value(value).unwrap_or_default()
    }

    fn save(&self, index: Option<usize>, collection: Value) -> Result<(), String> {
        self.shim.collections_manager_save(index, collection)
    }

    fn delete(&self, index: usize) -> Result<(), String> {
        self.shim.collections_manager_delete(index)
    }

    fn reorder(&self, from: usize, to: usize) -> Result<(), String> {
        self.shim.collections_manager_reorder(from, to)
    }

    fn import_json(&self, json: &str) -> Result<(), String> {
        self.shim.collections_manager_import_json(json)
    }

    fn lookup(&self, kind: String, query: String) -> Result<Vec<LookupRow>, String> {
        let rows = self.shim.collections_manager_lookup(&kind, &query)?;
        serde_json::from_value(Value::Array(rows)).map_err(|e| e.to_string())
    }

    fn edit_open(&self) {
        self.shim.collections_manager_edit_open();
    }
}

/// Register the control and kick off the first snapshot refresh on a worker.
pub(crate) fn register(shim: Arc<Shim>) {
    plx_plex::plex::nuvio_collections::register_control(Arc::new(Ctl { shim }));
    plx_plex::plex::nuvio_collections::refresh();
}
