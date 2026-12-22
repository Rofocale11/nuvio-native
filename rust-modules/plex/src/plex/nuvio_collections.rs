//! Nuvio collections manager/editor control seam.
//!
//! The screens crate may not name `pmsshim` or `plx_stremio` (module layering), so this module owns
//! the frame-safe cached snapshot, the editor draft, picker lookups and the registered control,
//! mirroring [`super::nuvio_profiles`]. Every IO operation (durable save, delete, reorder, import,
//! metadata lookup and the editor-open fresh pull) runs on an application worker; the screen only
//! reads the snapshot and mutates its local draft.
//!
//! A draft is isolated from incoming snapshot publishes: a background pull landing while the
//! editor is open updates the manager rows underneath but never replaces the collection being
//! edited. Back discards the draft; Save validates and writes it through the control seam.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CatalogChoice {
    pub addon_id: String,
    pub addon_name: String,
    pub addon_base_url: String,
    #[serde(rename = "type")]
    pub type_: String,
    pub catalog_id: String,
    pub catalog_name: String,
    pub genres: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LookupRow {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub image_url: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CollectionsSnapshot {
    pub profile: u32,
    pub revision: u64,
    pub pending_push: bool,
    pub pulled_at: Option<i64>,
    pub collections: Vec<Value>,
    pub catalogs: Vec<CatalogChoice>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteKind {
    Save,
    Delete,
    Reorder,
    Import,
}

/// The outcome of the last completed editor write: `error == None` means it landed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteOutcome {
    pub seq: u64,
    pub kind: WriteKind,
    pub error: Option<String>,
}

/// The control the app registers at boot.
pub trait CollectionsControl: Send + Sync {
    fn snapshot(&self) -> CollectionsSnapshot;
    fn save(&self, index: Option<usize>, collection: Value) -> Result<(), String>;
    fn delete(&self, index: usize) -> Result<(), String>;
    fn reorder(&self, from: usize, to: usize) -> Result<(), String>;
    fn import_json(&self, json: &str) -> Result<(), String>;
    fn lookup(&self, kind: String, query: String) -> Result<Vec<LookupRow>, String>;
    /// Opening the editor: replay a due outbox push and force a fresh pull when signed in.
    fn edit_open(&self);
}

static CONTROL: OnceLock<Arc<dyn CollectionsControl>> = OnceLock::new();

static SNAPSHOT: RwLock<Option<CollectionsSnapshot>> = RwLock::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);
static REFRESHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static REFRESH_DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn publish(snapshot: CollectionsSnapshot) {
    if let Ok(mut slot) = SNAPSHOT.write() {
        *slot = Some(snapshot);
    }
    GENERATION.fetch_add(1, Ordering::Release);
}

pub fn register_control(control: Arc<dyn CollectionsControl>) {
    let _ = CONTROL.set(control);
}

pub fn snapshot() -> CollectionsSnapshot {
    SNAPSHOT.read().ok().and_then(|slot| slot.clone()).unwrap_or_default()
}

pub fn collections() -> Vec<Value> {
    snapshot().collections
}

pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// Whether any snapshot has ever been published (distinguishes "still loading" from "empty").
pub fn loaded() -> bool {
    generation() > 0
}

/// Spawn a snapshot refresh on a worker. At most one runs at a time; asks arriving meanwhile set
/// the dirty flag so the worker fetches once more before going quiet.
fn spawn_refresh(open_editor: bool) {
    let Some(control) = CONTROL.get().cloned() else { return };
    if REFRESHING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).is_err() {
        REFRESH_DIRTY.store(true, Ordering::Release);
        return;
    }
    let spawned = plx_base::task::spawn("nuvio-collections", move || {
        let mut open = open_editor;
        loop {
            REFRESH_DIRTY.store(false, Ordering::Release);
            if open {
                control.edit_open();
                open = false;
            }
            let snapshot = control.snapshot();
            publish(snapshot);
            if !REFRESH_DIRTY.load(Ordering::Acquire) {
                break;
            }
        }
        REFRESHING.store(false, Ordering::Release);
        if REFRESH_DIRTY.swap(false, Ordering::AcqRel) {
            spawn_refresh(false);
        }
    })
    .is_some();
    if !spawned {
        REFRESHING.store(false, Ordering::Release);
        REFRESH_DIRTY.store(false, Ordering::Release);
    }
}

/// Refresh the manager snapshot on a worker (never from a screen's `step`).
pub fn refresh() {
    spawn_refresh(false);
}

/// Opening the editor asks the control to replay the outbox and take a fresh pull if stale, then
/// publishes the resulting snapshot. The draft is a separate store and is never replaced.
pub fn refresh_for_edit() {
    spawn_refresh(true);
}

// ---- writes -----------------------------------------------------------------------------------

#[derive(Default)]
struct WriteSlot {
    next_seq: u64,
    last: Option<WriteOutcome>,
    /// Completed write outcomes a screen has not consumed yet, keyed by request sequence. A save
    /// from the editor waits for its own outcome so a validation refusal can keep the draft open
    /// with the error text instead of closing the editor as if the write landed.
    pending: Vec<WriteOutcome>,
}

static WRITE_STATE: Mutex<Option<WriteSlot>> = Mutex::new(None);

fn allocate_write_seq() -> u64 {
    let mut guard = WRITE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    let slot = guard.get_or_insert_with(WriteSlot::default);
    slot.next_seq += 1;
    slot.next_seq
}

fn note_write(outcome: WriteOutcome) {
    let mut guard = WRITE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    let slot = guard.get_or_insert_with(WriteSlot::default);
    if slot.last.as_ref().is_none_or(|last| last.seq <= outcome.seq) {
        slot.last = Some(outcome.clone());
    }
    slot.pending.push(outcome);
    if slot.pending.len() > 64 {
        slot.pending.remove(0);
    }
}

/// The last completed write outcome (peek; the screen compares its sequence so each is consumed
/// once). `None` before any write.
pub fn write_outcome() -> Option<WriteOutcome> {
    let guard = WRITE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().and_then(|slot| slot.last.clone())
}

/// Take one specific write's outcome once its request sequence has completed. Returns `None`
/// while the worker is still running; each outcome is taken exactly once.
pub fn take_write_outcome_for(seq: u64) -> Option<WriteOutcome> {
    let mut guard = WRITE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    let slot = guard.as_mut()?;
    let index = slot.pending.iter().position(|outcome| outcome.seq == seq)?;
    Some(slot.pending.remove(index))
}

fn run_write<F>(kind: WriteKind, job: F) -> Option<u64>
where
    F: FnOnce(&Arc<dyn CollectionsControl>) -> Result<(), String> + Send + 'static,
{
    let control = CONTROL.get().cloned()?;
    let seq = allocate_write_seq();
    let spawned = plx_base::task::spawn("nuvio-collections-write", move || {
        let result = job(&control);
        note_write(WriteOutcome { seq, kind, error: result.err() });
        spawn_refresh(false);
    })
    .is_some();
    if !spawned {
        note_write(WriteOutcome { seq, kind, error: Some("Could not start write".into()) });
    }
    Some(seq)
}

pub fn save_document(index: Option<usize>, collection: Value) -> Option<u64> {
    run_write(WriteKind::Save, move |control| control.save(index, collection))
}

pub fn delete(index: usize) -> Option<u64> {
    run_write(WriteKind::Delete, move |control| control.delete(index))
}

pub fn reorder(from: usize, to: usize) -> Option<u64> {
    run_write(WriteKind::Reorder, move |control| control.reorder(from, to))
}

pub fn import_json(json: String) -> Option<u64> {
    run_write(WriteKind::Import, move |control| control.import_json(&json))
}

// ---- draft ------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Draft {
    index: Option<usize>,
    value: Value,
}

static DRAFT: Mutex<Option<Draft>> = Mutex::new(None);

fn generated_collection_id() -> String {
    let existing: Vec<String> = collections()
        .iter()
        .filter_map(|c| c.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    let mut n = existing.len() + 1;
    loop {
        let candidate = format!("collection-{n}");
        if !existing.iter().any(|id| id == &candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// Start a new collection draft (a fresh id and the schema defaults) and return its value.
pub fn begin_new() -> Value {
    let value = json!({
        "id": generated_collection_id(),
        "title": "",
        "backdropImageUrl": null,
        "pinToTop": false,
        "focusGlowEnabled": true,
        "viewMode": "TABBED_GRID",
        "showAllTab": true,
        "folders": [],
    });
    *DRAFT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Draft { index: None, value: value.clone() });
    value
}

/// Open an existing collection into the draft. Returns false when the index does not exist.
pub fn begin_edit(index: usize) -> bool {
    let Some(value) = collections().into_iter().nth(index) else { return false };
    *DRAFT.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(Draft { index: Some(index), value: value.clone() });
    true
}

pub fn draft() -> Option<Value> {
    DRAFT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|d| d.value.clone())
}

pub fn draft_index() -> Option<usize> {
    DRAFT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|d| d.index)
}

pub fn has_draft() -> bool {
    DRAFT.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// Mutate the draft in place and return its new value (if a draft exists).
pub fn update_draft<F: FnOnce(&mut Value)>(change: F) -> Option<Value> {
    let mut guard = DRAFT.lock().unwrap_or_else(|e| e.into_inner());
    let draft = guard.as_mut()?;
    change(&mut draft.value);
    Some(draft.value.clone())
}

/// Replace the whole draft value (used by the JSON import page and tests).
pub fn set_draft(value: Value) -> Option<Value> {
    let mut guard = DRAFT.lock().unwrap_or_else(|e| e.into_inner());
    let draft = guard.as_mut()?;
    draft.value = value;
    Some(draft.value.clone())
}

pub fn discard_draft() {
    *DRAFT.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

// ---- export projection -------------------------------------------------------------------------

fn addon_catalog_sources(folder: &Value) -> Value {
    let mut rows = Vec::new();
    let Some(sources) = folder.get("sources").and_then(Value::as_array) else {
        return Value::Array(rows);
    };
    for source in sources {
        let Some(object) = source.as_object() else { continue };
        let provider = object
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("addon")
            .trim()
            .to_ascii_lowercase();
        if !provider.is_empty() && provider != "addon" {
            continue;
        }
        let mut row = Map::new();
        for key in [
            "addonId",
            "addonBaseUrl",
            "addonName",
            "type",
            "catalogId",
            "catalogName",
        ] {
            if let Some(value) = object.get(key) {
                row.insert(key.to_string(), value.clone());
            }
        }
        let title = object
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_string)
            .or_else(|| {
                object
                    .get("catalogName")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                    .map(str::to_string)
            });
        row.insert("title".into(), json!(title));
        row.insert("genre".into(), object.get("genre").cloned().unwrap_or(Value::Null));
        rows.push(Value::Object(row));
    }
    Value::Array(rows)
}

/// Export shape for the canonical collection array: `sources` plus the legacy `catalogSources`
/// projection in each folder, matching what `sync_push_collections` sends.
pub fn export_value(collections: &[Value]) -> Value {
    let mut out = Vec::with_capacity(collections.len());
    for collection in collections {
        let mut value = collection.clone();
        if let Some(folders) = value.get_mut("folders").and_then(Value::as_array_mut) {
            for folder in folders.iter_mut() {
                let projection = addon_catalog_sources(folder);
                if let Some(object) = folder.as_object_mut() {
                    object.insert("catalogSources".into(), projection);
                }
            }
        }
        out.push(value);
    }
    Value::Array(out)
}

pub fn export_json() -> String {
    serde_json::to_string_pretty(&export_value(&collections()))
        .unwrap_or_else(|_| "[]".to_string())
}

// ---- picker lookups ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LookupView {
    pub kind: String,
    pub query: String,
    pub loading: bool,
    pub rows: Vec<LookupRow>,
    pub error: Option<String>,
}

#[derive(Default)]
struct LookupSlot {
    seq: u64,
    view: LookupView,
}

static LOOKUP: Mutex<Option<LookupSlot>> = Mutex::new(None);
static LOOKUP_GEN: AtomicU64 = AtomicU64::new(0);

pub fn lookup_state() -> (u64, LookupView) {
    let guard = LOOKUP.lock().unwrap_or_else(|e| e.into_inner());
    (
        LOOKUP_GEN.load(Ordering::Acquire),
        guard.as_ref().map(|slot| slot.view.clone()).unwrap_or_default(),
    )
}

pub fn lookup_generation() -> u64 {
    LOOKUP_GEN.load(Ordering::Acquire)
}

/// Start a picker lookup on a worker. Latest request wins: a stale answer never overwrites a newer
/// one. Returns false when no control is registered or no worker could be spawned.
pub fn start_lookup(kind: &str, query: &str) -> bool {
    let Some(control) = CONTROL.get().cloned() else { return false };
    let (kind, query) = (kind.to_string(), query.to_string());
    let seq = {
        let mut guard = LOOKUP.lock().unwrap_or_else(|e| e.into_inner());
        let slot = guard.get_or_insert_with(LookupSlot::default);
        slot.seq += 1;
        slot.view = LookupView {
            kind: kind.clone(),
            query: query.clone(),
            loading: true,
            rows: Vec::new(),
            error: None,
        };
        LOOKUP_GEN.fetch_add(1, Ordering::Release);
        slot.seq
    };
    let spawned = plx_base::task::spawn("nuvio-collections-lookup", move || {
        let answer = control.lookup(kind, query);
        let mut guard = LOOKUP.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = guard.as_mut() else { return };
        if slot.seq != seq {
            return;
        }
        match answer {
            Ok(rows) => {
                slot.view.loading = false;
                slot.view.rows = rows;
                slot.view.error = None;
            }
            Err(error) => {
                slot.view.loading = false;
                slot.view.rows.clear();
                slot.view.error = Some(error);
            }
        }
        LOOKUP_GEN.fetch_add(1, Ordering::Release);
    })
    .is_some();
    if !spawned {
        let mut guard = LOOKUP.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.as_mut() {
            slot.view.loading = false;
            slot.view.error = Some("Could not start lookup".into());
        }
        LOOKUP_GEN.fetch_add(1, Ordering::Release);
    }
    spawned
}

pub fn clear_lookup() {
    let mut guard = LOOKUP.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = guard.as_mut() {
        slot.seq += 1;
        slot.view = LookupView::default();
    }
    LOOKUP_GEN.fetch_add(1, Ordering::Release);
}

#[cfg(any(test, feature = "test-support"))]
pub fn publish_for_test(snapshot: CollectionsSnapshot) {
    plx_base::testlock::assert_held("nuvio collections snapshot fixture");
    publish(snapshot);
}

#[cfg(any(test, feature = "test-support"))]
pub fn publish_lookup_for_test(view: LookupView) {
    plx_base::testlock::assert_held("nuvio collections lookup fixture");
    let mut guard = LOOKUP.lock().unwrap_or_else(|e| e.into_inner());
    let slot = guard.get_or_insert_with(LookupSlot::default);
    slot.seq += 1;
    slot.view = view;
    LOOKUP_GEN.fetch_add(1, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn collection(id: &str, title: &str) -> Value {
        json!({
            "id": id,
            "title": title,
            "folders": [],
            "unknown": true
        })
    }

    #[test]
    fn an_open_draft_is_isolated_from_published_pulls_until_discarded() {
        let _serial = plx_base::testlock::serial();
        let saved = snapshot();
        discard_draft();
        publish_for_test(CollectionsSnapshot {
            profile: 1,
            collections: vec![collection("c1", "Original")],
            ..Default::default()
        });

        let fresh = begin_new();
        assert_eq!(fresh["title"], "");
        assert_eq!(fresh["viewMode"], "TABBED_GRID");
        assert_eq!(fresh["focusGlowEnabled"], true);
        assert_eq!(fresh["showAllTab"], true);
        assert_eq!(fresh["pinToTop"], false);
        assert_eq!(fresh["folders"], json!([]));
        let new_id = fresh["id"].as_str().unwrap();
        assert_ne!(new_id, "c1");
        assert_eq!(draft_index(), None);
        assert!(has_draft());
        update_draft(|draft| draft["title"] = json!("My draft"));
        assert_eq!(draft().unwrap()["title"], "My draft");

        // A pull landing while the draft is open updates the manager snapshot, not the draft.
        publish_for_test(CollectionsSnapshot {
            profile: 1,
            collections: vec![collection("c1", "Remote edit")],
            ..Default::default()
        });
        assert_eq!(collections()[0]["title"], "Remote edit");
        assert_eq!(draft().unwrap()["title"], "My draft");

        discard_draft();
        assert!(!has_draft());
        assert!(begin_edit(0));
        assert_eq!(draft_index(), Some(0));
        assert_eq!(draft().unwrap()["title"], "Remote edit");
        update_draft(|draft| draft["title"] = json!("Edited"));
        publish_for_test(CollectionsSnapshot {
            profile: 1,
            collections: vec![collection("c1", "Another device")],
            ..Default::default()
        });
        assert_eq!(draft().unwrap()["title"], "Edited");
        assert_eq!(collections()[0]["title"], "Another device");
        assert!(!begin_edit(9));
        discard_draft();
        publish_for_test(saved);
        discard_draft();
    }

    #[test]
    fn export_projects_addon_catalog_sources_alongside_the_primary_sources() {
        let _serial = plx_base::testlock::serial();
        let saved = snapshot();
        let docs = vec![json!({
            "id": "c1",
            "title": "Collection",
            "folders": [{
                "id": "f1",
                "title": "Folder",
                "sources": [
                    {
                        "provider": "addon", "addonId": "a", "addonBaseUrl": "https://a.example/manifest.json",
                        "addonName": "Addon", "type": "movie", "catalogId": "top",
                        "catalogName": "Top", "title": "Top", "genre": "Action"
                    },
                    {"provider": "tmdb", "tmdbSourceType": "DISCOVER", "title": "Discover"},
                    {"provider": "trakt", "traktListId": 1, "title": "List 1"}
                ]
            }, {
                "id": "f2",
                "title": "Empty",
                "sources": []
            }]
        })];
        publish_for_test(CollectionsSnapshot {
            profile: 1,
            collections: docs.clone(),
            ..Default::default()
        });
        let exported = export_value(&docs);
        let first = &exported[0]["folders"][0];
        assert_eq!(first["sources"].as_array().unwrap().len(), 3);
        let projected = first["catalogSources"].as_array().unwrap();
        assert_eq!(projected.len(), 1);
        let addon = &projected[0];
        assert!(addon.get("provider").is_none(), "legacy rows never carry provider");
        assert_eq!(addon["addonId"], "a");
        assert_eq!(addon["addonBaseUrl"], "https://a.example/manifest.json");
        assert_eq!(addon["addonName"], "Addon");
        assert_eq!(addon["type"], "movie");
        assert_eq!(addon["catalogId"], "top");
        assert_eq!(addon["catalogName"], "Top");
        assert_eq!(addon["title"], "Top");
        assert_eq!(addon["genre"], "Action");
        assert_eq!(exported[0]["folders"][1]["catalogSources"], json!([]));
        let parsed: Value = serde_json::from_str(&export_json()).unwrap();
        assert_eq!(parsed, exported);
        publish_for_test(saved);
        discard_draft();
    }

    #[test]
    fn writes_and_lookups_are_inert_until_a_control_is_registered() {
        let _serial = plx_base::testlock::serial();
        assert!(save_document(None, json!({})).is_none());
        assert!(delete(0).is_none());
        assert!(reorder(0, 1).is_none());
        assert!(!start_lookup("tmdb:search:keyword", "x"));
        clear_lookup();
        let saved = snapshot();
        publish_lookup_for_test(LookupView {
            kind: "tmdb:search:keyword".into(),
            query: "space".into(),
            loading: false,
            rows: vec![LookupRow {
                id: "99".into(),
                title: "space".into(),
                subtitle: "TMDB keyword".into(),
                image_url: String::new(),
            }],
            error: None,
        });
        let (_, view) = lookup_state();
        assert_eq!(view.rows[0].id, "99");
        clear_lookup();
        assert!(lookup_state().1.rows.is_empty());
        publish_for_test(saved);
        discard_draft();
    }
}
